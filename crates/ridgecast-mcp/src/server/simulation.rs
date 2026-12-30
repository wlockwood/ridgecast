//! Bounded traffic jobs. Only redacted trace rows can enter the artifact store.
use super::{RidgeCastServer, ServerState, job_id, session_id};
use ridgecast_engine::{
    analysis::jobs::CancellationToken,
    headless::{
        JobState,
        simulation::{
            BatchSummary, MAX_ARTIFACT_BYTES, MAX_RUNS, ScenarioArtifact, SimulationRequest,
        },
    },
    simulation::{RunStatus, SimError, scenario::bounded},
};
use rmcp::{
    handler::server::wrapper::{Json, Parameters},
    model::ErrorData,
    tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::VecDeque, fs::File, io::Read, sync::Mutex};

#[cfg(test)]
mod wire_tests;

#[derive(Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
enum Source {
    Example { scenario_id: String },
    File { path: String, sha256: String },
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Mapping {
    EnabledRadioIds,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Association {
    authored_digest: [u8; 32],
    artifact_sha256: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BuildPair {
    #[serde(skip_serializing)]
    session_id: String,
    alternative_id: u32,
    mapping: Mapping,
    baseline: Association,
    alternative: Association,
}

impl BuildPair {
    fn check_sources(&self, sources: &[Source]) -> Result<(), String> {
        if sources.len() != 2 || sources.iter().zip([&self.baseline, &self.alternative]).any(|(source, binding)| {
            !matches!(source, Source::File {sha256, ..} if sha256.eq_ignore_ascii_case(&binding.artifact_sha256))
        }) {
            return Err("Saved builds require two local scenario files matching their respective artifact SHA-256 values".into());
        }
        Ok(())
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TrafficParams {
    /// One scenario or a baseline and alternative with identical traffic.
    #[serde(deserialize_with = "bounded::<_, _, 2>")]
    scenarios: Vec<Source>,
    /// Distinct seeds, up to 32 total runs across both variants.
    #[serde(deserialize_with = "bounded::<_, _, MAX_RUNS>")]
    seeds: Vec<u64>,
    /// Per run. Defaults to summaries only. At most 16384 rows per job.
    #[serde(default)]
    detail_cap: u32,
    /// Optional local project association. Supply both independent artifacts.
    build_pair: Option<BuildPair>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ResultParams {
    job_id: String,
    /// Optional zero-based page selection. Request 1 to 100 rows.
    trace: Option<Page>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Page {
    trial: usize,
    variant: usize,
    offset: usize,
    limit: usize,
}

// Keep large artifacts out of job_status and list_jobs. A job summary can
// outlive a trace, so a stale handle must never address a different trace.
#[derive(Default)]
pub(super) struct TraceStore(Mutex<VecDeque<(u64, BatchSummary)>>);

impl TraceStore {
    fn insert(&self, summary: BatchSummary) -> Result<u64, String> {
        let mut entries = self.0.lock().map_err(|_| "Trace store unavailable")?;
        let id = entries.back().map_or(1, |(id, _)| id + 1);
        if entries.len() == 8 {
            entries.pop_front();
        }
        entries.push_back((id, summary));
        Ok(id)
    }

    fn page(&self, id: u64, page: Page) -> Result<Value, String> {
        if !(1..=100).contains(&page.limit) {
            return Err("Trace pages require 1 to 100 rows".into());
        }
        let entries = self.0.lock().map_err(|_| "Trace store unavailable")?;
        let (_, batch) = entries
            .iter()
            .find(|(key, _)| *key == id)
            .ok_or("Trace artifact expired")?;
        let run = batch
            .trials
            .get(page.trial)
            .and_then(|trial| trial.runs.get(page.variant))
            .ok_or("Invalid trace trial or variant")?;
        let rows = run.trace.get(page.offset..).ok_or("Invalid trace offset")?;
        let count = rows.len().min(page.limit);
        Ok(
            json!({"trial":page.trial,"variant":page.variant,"offset":page.offset,
            "rows":&rows[..count],"truncated":run.trace_truncated,
            "next_offset":(count < rows.len()).then_some(page.offset+count)}),
        )
    }
}

fn input_error(error: SimError) -> String {
    // Local stable IDs must not escape in validation or worker errors.
    match error {
        SimError::InvalidEndpoint(_, reason) | SimError::InvalidMessage(_, reason) => reason.into(),
        other => other.to_string(),
    }
}

fn load(state: &ServerState, source: Source) -> Result<ScenarioArtifact, String> {
    match source {
        Source::Example { scenario_id } => {
            ScenarioArtifact::example(&scenario_id).map_err(input_error)
        }
        Source::File { path, sha256 } => {
            let resolved = state.allowed_dirs.check_read_path(&path, &["json"])?;
            // Reject non-regular paths before opening (e.g. named pipes),
            // then check the actual handle and repeat containment before I/O.
            if !resolved.is_file() {
                return Err("Expected a regular scenario file".into());
            }
            let file = File::open(&resolved).map_err(|_| "Cannot open scenario file")?;
            let opened = file
                .metadata()
                .map_err(|_| "Cannot inspect scenario file")?;
            if !opened.is_file() || opened.len() > MAX_ARTIFACT_BYTES {
                return Err("Expected a regular scenario file of at most 4 MiB".into());
            }
            if state.allowed_dirs.check_read_path(&path, &["json"])? != resolved {
                return Err("Scenario path changed during open".into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let current = resolved
                    .metadata()
                    .map_err(|_| "Cannot inspect scenario path")?;
                if (current.dev(), current.ino()) != (opened.dev(), opened.ino()) {
                    return Err("Scenario file changed during open".into());
                }
            }
            let mut bytes = Vec::new();
            file.take(MAX_ARTIFACT_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| "Cannot read scenario file")?;
            ScenarioArtifact::verified(&bytes, &sha256).map_err(input_error)
        }
    }
}

#[tool_router(router = simulation_router, vis = "pub(super)")]
impl RidgeCastServer {
    #[tool(
        description = "Experimental. Start an offline traffic simulation job. Supply relay-v1 or relay-off-v1 by scenario_id, or local JSON artifacts by path and SHA-256. Two scenarios compare on-time delivery across paired seeds. Optional build_pair checks a saved alternative against two local artifacts by enabled radio ID. Synthetic powers only. Poll get_simulation_result or use cancel_job."
    )]
    pub(super) async fn simulate_traffic(
        &self,
        Parameters(params): Parameters<TrafficParams>,
    ) -> Result<Json<Value>, ErrorData> {
        self.blocking_json(move |state| {
            if let Some(pair) = &params.build_pair {
                pair.check_sources(&params.scenarios)?;
            }
            let inputs = params
                .scenarios
                .into_iter()
                .map(|source| load(&state, source))
                .collect::<Result<_, _>>()?;
            let cancel = CancellationToken::new();
            let mut request = SimulationRequest::new(
                inputs,
                params.seeds,
                params.detail_cap,
                &cancel,
            )
            .map_err(input_error)?;
            if let Some(pair) = &params.build_pair {
                request = state.sessions.with(&session_id(&pair.session_id), |session| {
                    request.with_enabled_radio_builds(
                        &session.mesh,
                        pair.alternative_id,
                        [pair.baseline.authored_digest, pair.alternative.authored_digest],
                        &cancel,
                    )
                }).map_err(|_| "Unavailable build session")?.map_err(input_error)?;
            }
            let worker = state.clone();
            let id = state.jobs.spawn_with_commit(
                "simulate_traffic",
                "Traffic simulation",
                move |context| {
                    context.set_phase("Simulating traffic");
                    let batch = request.run(&context.token()).map_err(input_error)?;
                    context.check()?;
                    let complete = batch
                        .trials
                        .iter()
                        .flat_map(|t| &t.runs)
                        .all(|r| r.status == RunStatus::Reached);
                    let summary = serde_json::to_value(&batch).map_err(|e| e.to_string())?;
                    let trace = (complete && params.detail_cap > 0).then_some(batch);
                    let mut result = json!({"summary":summary,"complete":complete,"trace_id":null});
                    if let Some(pair) = params.build_pair {
                        result["build_pair"] = json!(pair);
                        result["build_pair"]["evidence"] = json!("Verified authored identity and enabled radio IDs only. Profiles and synthetic directional paths supplied independently in each artifact.");
                    }
                    Ok((result, trace))
                },
                move |(mut result, trace)| {
                    if let Some(batch) = trace {
                        result["trace_id"] = worker.simulations.insert(batch)?.into();
                    }
                    Ok(result)
                },
            )?;
            Ok(json!({"job_id":id,"next_step":"Poll get_simulation_result or call cancel_job."}))
        })
        .await
    }

    #[tool(
        description = "Experimental. Poll a traffic simulation job by job_id. Returns summaries by default. To page a retained trace specify zero-based trial, variant, offset and limit 1 to 100 in trace."
    )]
    pub(super) async fn get_simulation_result(
        &self,
        Parameters(params): Parameters<ResultParams>,
    ) -> Result<Json<Value>, ErrorData> {
        self.blocking_json(move |state| {
            let report = state.jobs.report(&job_id(&params.job_id))?;
            if report.kind != "simulate_traffic" {
                return Err("Expected a traffic simulation job".into());
            }
            if let (Some(page), JobState::Succeeded { result }) = (params.trace, &report.state) {
                let trace_id = result["trace_id"]
                    .as_u64()
                    .ok_or("No trace retained for this job")?;
                return Ok(
                    json!({"schema":1,"job_id":report.job_id,"state":"succeeded",
                    "trace":state.simulations.page(trace_id,page)?}),
                );
            }
            serde_json::to_value(report).map_err(|e| e.to_string())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ridgecast_engine::headless::JobStore;
    use std::sync::{Arc, Barrier};

    fn batch() -> BatchSummary {
        BatchSummary {
            schema: 1,
            trials: vec![],
            paired_delta: None,
            interval_95: None,
            evidence: "synthetic",
        }
    }

    #[test]
    fn simulation_trace_commit_and_cancellation_are_exclusive() {
        let traces = Arc::new(TraceStore::default());
        for _ in 0..8 {
            traces.insert(batch()).unwrap();
        }
        let jobs = JobStore::new();
        let ids = || {
            traces
                .0
                .lock()
                .unwrap()
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>()
        };
        let before = ids();
        let barrier = Arc::new(Barrier::new(2));
        let pending = barrier.clone();
        let store = traces.clone();
        let id = jobs
            .spawn_with_commit(
                "simulate_traffic",
                "cancel before publication",
                move |_| {
                    let batch = batch();
                    pending.wait();
                    pending.wait();
                    Ok(batch)
                },
                move |batch| store.insert(batch).map(Value::from),
            )
            .unwrap();
        barrier.wait();
        assert!(jobs.cancel(&id).unwrap());
        barrier.wait();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match jobs.report(&id).unwrap().state {
                JobState::Running { .. } => {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::yield_now();
                }
                JobState::Cancelled { partial: None } => break,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(ids(), before);

        let publishing = barrier.clone();
        let store = traces.clone();
        let id = jobs
            .spawn_with_commit(
                "simulate_traffic",
                "publish before cancellation",
                |_| Ok(batch()),
                move |batch| {
                    // Caller tries to cancel after insertion, while commit still owns
                    // the state lock. Success and the trace ID become visible together.
                    let id = store.insert(batch)?;
                    publishing.wait();
                    Ok(id.into())
                },
            )
            .unwrap();
        barrier.wait();
        assert!(!jobs.cancel(&id).unwrap());
        let JobState::Succeeded { result } = jobs.report(&id).unwrap().state else {
            panic!()
        };
        assert_eq!(result, 9);
        assert_eq!(ids(), (2..=9).collect::<Vec<_>>());
    }
}
