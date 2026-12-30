//! Frozen synthetic propagation inputs. Optional saved builds validate project
//! membership only. Nothing here reopens a path or a live session.
mod build;
#[cfg(test)]
mod input_tests;
use crate::{
    analysis::jobs::CancellationToken,
    simulation::{
        PowerEvidence, PreparedScenario, RunStatus, ScenarioV1, SimError, build_medium,
        medium::ReferencePath,
        prepare,
        profiles::{Firmware, RADIO, Role},
        report::{Summary, run_with_snapshot},
        scenario::{Endpoint, Limits, Message, Observation, RadioSettings, bounded},
        trace::TraceRow,
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MAX_RUNS: usize = 32;
pub const MAX_ARTIFACT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DETAIL: u64 = 16_384;
const MAX_WORK: u64 = 512_000_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioArtifact {
    pub schema: u16,
    pub scenario: ScenarioV1,
    #[serde(deserialize_with = "bounded::<_, _, 4032>")]
    pub paths: Vec<ReferencePath>,
}

impl ScenarioArtifact {
    pub fn sha256(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    pub fn verified(bytes: &[u8], sha256: &str) -> Result<Self, SimError> {
        if bytes.len() as u64 > MAX_ARTIFACT_BYTES {
            return Err(SimError::InvalidInput("Oversized scenario artifact"));
        }
        if !Self::sha256(bytes).eq_ignore_ascii_case(sha256) {
            return Err(SimError::InvalidInput("Stale scenario artifact SHA-256"));
        }
        serde_json::from_slice(bytes)
            .map_err(|_| SimError::InvalidInput("Invalid scenario artifact"))
    }

    /// Four radios in a line. Only adjacent radios hear each other.
    pub fn example(id: &str) -> Result<Self, SimError> {
        let second = match id {
            "relay-v1" => Role::SimpleRepeater,
            "relay-off-v1" => Role::Companion,
            _ => return Err(SimError::InvalidInput("Unknown simulation scenario ID")),
        };
        let firmware = Firmware::MeshCore118;
        let endpoints = [
            Role::Companion,
            Role::SimpleRepeater,
            second,
            Role::Companion,
        ]
        .into_iter()
        .enumerate()
        .map(|(i, role)| Endpoint {
            id: 101 + i as u64,
            firmware,
            firmware_digest: firmware.digest(),
            role,
            rebroadcast: None,
            initial_seen: vec![],
            radio: Some(RadioSettings {
                profile_digest: RADIO.digest(),
                channel: 1,
                tx_power_dbm: None,
            }),
        })
        .collect();
        let mut paths = Vec::new();
        for tx in 101_u64..=104 {
            for rx in 101..=104 {
                let distance = tx.abs_diff(rx);
                if distance != 0 {
                    paths.push(ReferencePath::new(
                        tx,
                        rx,
                        distance as f64 * 300.,
                        PowerEvidence::Known(if distance == 1 { -100. } else { -145. }),
                    ));
                }
            }
        }
        Ok(Self {
            schema: 1,
            paths,
            scenario: ScenarioV1 {
                schema: 1,
                ruleset: 1,
                seed: 0,
                endpoints,
                traffic: vec![Message {
                    id: 901,
                    source: 101,
                    recipients: vec![104],
                    background: false,
                    packet: firmware.packet(),
                    direct: None,
                    payload_bytes: 8,
                    at_us: 0,
                    deadline_us: 1_000_000,
                }],
                observation: Observation {
                    start_us: 0,
                    end_us: 2_000_000,
                    drain_us: 0,
                },
                limits: Limits {
                    work_units: 1_000_000,
                    ..Default::default()
                },
            },
        })
    }
}

pub struct SimulationRequest {
    variants: Vec<PreparedScenario>,
    seeds: Vec<u64>,
    detail_cap: u32,
    build: Option<Box<build::FrozenBuild>>,
}

pub struct SimulationComparison(SimulationRequest);

impl TryFrom<SimulationRequest> for SimulationComparison {
    type Error = SimError;
    fn try_from(request: SimulationRequest) -> Result<Self, SimError> {
        if request.variants.len() != 2 {
            return Err(SimError::InvalidInput("Comparison requires two scenarios"));
        }
        Ok(Self(request))
    }
}

#[derive(Debug, PartialEq, Serialize)]
pub struct RunSummary {
    pub scenario_digest: [u8; 32],
    pub traffic_digest: [u8; 32],
    pub propagation_digest: Option<[u8; 32]>,
    pub ruleset: u16,
    pub observation: Observation,
    pub status: RunStatus,
    pub processed_events: u32,
    pub observed_until_us: u64,
    pub has_unknown: bool,
    pub first_unknown_us: Option<u64>,
    pub summary: Summary,
    pub trace_rows: usize,
    pub trace_truncated: bool,
    #[serde(skip)]
    pub trace: Vec<TraceRow>,
}

#[derive(Debug, Serialize)]
pub struct Trial {
    pub seed: u64,
    pub runs: Vec<RunSummary>,
    pub delta: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct BatchSummary {
    pub schema: u16,
    pub trials: Vec<Trial>,
    pub paired_delta: Option<f64>,
    pub interval_95: Option<[f64; 2]>,
    pub evidence: &'static str,
}

#[derive(Debug, Serialize)]
pub struct PairedSummary {
    pub schema: u16,
    pub trials: Vec<Trial>,
    pub paired_delta: f64,
    pub interval_95: Option<[f64; 2]>,
    pub evidence: &'static str,
}

fn check(cancel: &CancellationToken) -> Result<(), SimError> {
    cancel.check().map_err(|_| SimError::Canceled)
}

impl SimulationRequest {
    /// Preflight on a worker before reserving a job. No simulation is run here.
    pub fn new(
        scenarios: Vec<ScenarioArtifact>,
        seeds: Vec<u64>,
        detail_cap: u32,
        cancel: &CancellationToken,
    ) -> Result<Self, SimError> {
        check(cancel)?;
        if !(1..=2).contains(&scenarios.len())
            || seeds.is_empty()
            || seeds.len() > MAX_RUNS / scenarios.len()
            || seeds
                .iter()
                .enumerate()
                .any(|(i, seed)| seeds[..i].contains(seed))
        {
            return Err(SimError::InvalidInput(
                "Expected one or two variants, distinct seeds and at most 32 runs",
            ));
        }
        let runs = (seeds.len() * scenarios.len()) as u64;
        if runs * u64::from(detail_cap) > MAX_DETAIL {
            return Err(SimError::InvalidInput("Batch exceeds 16384 trace rows"));
        }
        let mut variants = Vec::new();
        let mut work = 0;
        for artifact in scenarios {
            check(cancel)?;
            if artifact.schema != 1 || detail_cap > artifact.scenario.limits.trace_rows {
                return Err(SimError::InvalidInput(
                    "Unsupported artifact schema or detail cap",
                ));
            }
            let prepared = prepare(artifact.scenario)?.with_reference_paths(artifact.paths)?;
            let input = prepared.scenario();
            work += input.limits.work_units * seeds.len() as u64;
            if work > MAX_WORK {
                return Err(SimError::InvalidInput("Batch exceeds 512000000 work units"));
            }
            if input.endpoints.iter().any(|e| {
                e.selectable_profile().is_none()
                    || (input.ruleset == 2 && !e.direct_capabilities().fixture_verified)
            }) {
                return Err(SimError::InvalidInput("Unverified simulation profile"));
            }
            build_medium(&prepared.radios(), cancel)?;
            variants.push(prepared);
        }
        if let [a, b] = variants.as_slice() {
            let (a, b) = (a.scenario(), b.scenario());
            if a.traffic != b.traffic || a.observation != b.observation {
                return Err(SimError::InvalidInput(
                    "Paired scenarios require identical traffic and observation windows",
                ));
            }
        }
        Ok(Self {
            variants,
            seeds,
            detail_cap,
            build: None,
        })
    }

    /// Detailed local inspection for a single paired or standalone desktop trial.
    /// Contains stable project IDs. Only export through SimulationReport::redacted.
    pub fn run_study(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<crate::simulation::SimulationReport>, SimError> {
        self.validate_build(cancel)?;
        let [seed] = self.seeds.as_slice() else {
            return Err(SimError::InvalidInput("Local inspection requires one seed"));
        };
        self.variants
            .iter()
            .map(|variant| self.run_variant(variant, *seed, cancel))
            .collect()
    }

    fn run_variant(
        &self,
        variant: &PreparedScenario,
        seed: u64,
        cancel: &CancellationToken,
    ) -> Result<crate::simulation::SimulationReport, SimError> {
        check(cancel)?;
        let mut input = variant.scenario().clone();
        input.seed = seed;
        input.limits.trace_rows = self.detail_cap;
        let scenario = prepare(input)?;
        let report = run_with_snapshot(&scenario, variant.radios(), None, cancel)?;
        check(cancel)?;
        if report.status == RunStatus::Canceled {
            return Err(SimError::Canceled);
        }
        Ok(report)
    }

    fn trial(&self, seed: u64, cancel: &CancellationToken) -> Result<Trial, SimError> {
        let mut runs = Vec::new();
        for variant in &self.variants {
            let mut report = self.run_variant(variant, seed, cancel)?;
            let trace = report.take_redacted_trace(cancel)?;
            runs.push(RunSummary {
                scenario_digest: report.scenario_digest,
                traffic_digest: report.traffic_digest,
                propagation_digest: report.propagation_digest,
                ruleset: report.ruleset,
                observation: report.observation,
                status: report.status,
                processed_events: report.processed_events,
                observed_until_us: report.observed_until_us,
                has_unknown: report.has_unknown,
                first_unknown_us: report.first_unknown_us,
                summary: report.summary,
                trace_rows: trace.len(),
                trace_truncated: report.trace_truncated,
                trace,
            });
        }
        let delta = match runs.as_slice() {
            [a, b]
                if a.traffic_digest == b.traffic_digest
                    && runs.iter().all(|r| {
                        r.status == RunStatus::Reached
                            && !r.has_unknown
                            && r.summary.eligible == r.summary.opportunities
                    }) =>
            {
                a.summary
                    .delivery_rate()
                    .zip(b.summary.delivery_rate())
                    .map(|(a, b)| b - a)
            }
            _ => None,
        };
        Ok(Trial { seed, runs, delta })
    }

    pub fn run(&self, cancel: &CancellationToken) -> Result<BatchSummary, SimError> {
        self.validate_build(cancel)?;
        // Keep the aggregate working allowance within one development ceiling.
        // Never split a single trial or reorder paired variants or reductions.
        let parallel = self.seeds.len() > 1
            && self
                .variants
                .iter()
                .all(|v| v.scenario().limits.memory_bytes <= Limits::default().memory_bytes / 2)
            && rayon::current_num_threads() > 1;
        let mut trials = Vec::with_capacity(self.seeds.len());
        for chunk in self.seeds.chunks(if parallel { 2 } else { 1 }) {
            if let [a, b] = chunk {
                let (left, right) =
                    rayon::join(|| self.trial(*a, cancel), || self.trial(*b, cancel));
                trials.push(left?);
                trials.push(right?);
            } else {
                trials.push(self.trial(chunk[0], cancel)?);
            }
        }
        let deltas: Option<Vec<_>> = trials.iter().map(|t| t.delta).collect();
        let paired_delta = deltas
            .as_ref()
            .map(|d| d.iter().sum::<f64>() / d.len() as f64);
        let interval_95 = match deltas {
            Some(d) if d.len() >= 2 => Some(bootstrap(&d, cancel)?),
            _ => None,
        };
        check(cancel)?;
        Ok(BatchSummary {
            schema: 1,
            trials,
            paired_delta,
            interval_95,
            evidence: "Experimental. Independent protocol models checked against source fixtures. Synthetic paths and receiver, no field evaluation. The paired bootstrap covers trial variation only and excludes model uncertainty.",
        })
    }
}

/// Strict comparison API. Use SimulationRequest::run for diagnostic summaries
/// of incomplete studies, for which there is no defensible paired difference.
pub fn compare_runs(
    request: &SimulationComparison,
    cancel: &CancellationToken,
) -> Result<PairedSummary, SimError> {
    let summary = request.0.run(cancel)?;
    Ok(PairedSummary {
        schema: summary.schema,
        trials: summary.trials,
        paired_delta: summary.paired_delta.ok_or(SimError::InvalidInput(
            "Paired outcomes unavailable or incomplete",
        ))?,
        interval_95: summary.interval_95,
        evidence: summary.evidence,
    })
}

/// Percentile bootstrap of whole paired trials. The fixed stream is independent
/// of all simulation draws. Each digest supplies up to 16 uniform 16-bit words.
fn bootstrap(deltas: &[f64], cancel: &CancellationToken) -> Result<[f64; 2], SimError> {
    let mut estimates = Vec::with_capacity(2000);
    for sample in 0u32..2000 {
        check(cancel)?;
        let digest = Sha256::new()
            .chain_update(b"ridgecast/paired/bootstrap/v1")
            .chain_update(sample.to_be_bytes())
            .finalize();
        let sum: f64 = digest
            .as_chunks::<2>()
            .0
            .iter()
            .take(deltas.len())
            .map(|pair| {
                let n = usize::from(u16::from_be_bytes(*pair));
                deltas[(n * deltas.len()) >> 16]
            })
            .sum();
        estimates.push(sum / deltas.len() as f64);
    }
    estimates.sort_unstable_by(f64::total_cmp);
    Ok([estimates[49], estimates[1949]])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::jobs::CancellationToken;

    #[test]
    fn simulation_paired_runs_unavailable() {
        let token = CancellationToken::new();
        let base = ScenarioArtifact::example("relay-v1").unwrap();
        let request = |a, b| SimulationRequest::new(vec![a, b], vec![1, 2], 0, &token);
        let mut changed = base.clone();
        changed.scenario.traffic[0].at_us += 1;
        assert!(request(base.clone(), changed).is_err());
        let mut capped = base.clone();
        capped.scenario.limits.events = 1;
        let mut missing = base.clone();
        missing.paths[0] = ReferencePath::new(101, 102, 300., PowerEvidence::Unknown);
        let mut short = base.clone();
        short.scenario.observation.end_us = 10;
        for variant in [capped, missing, short] {
            let study = request(variant.clone(), variant).unwrap();
            let batch = study.run(&token).unwrap();
            assert!(batch.trials.iter().all(|t| t.delta.is_none()));
            assert!(batch.paired_delta.is_none() && batch.interval_95.is_none());
            assert!(compare_runs(&SimulationComparison::try_from(study).unwrap(), &token).is_err());
        }
        let study = request(base.clone(), base).unwrap();
        token.cancel();
        assert_eq!(study.run(&token).unwrap_err(), SimError::Canceled);
    }

    #[test]
    fn simulation_paired_runs_resample_whole_trials() {
        let token = CancellationToken::new();
        let mut baseline = ScenarioArtifact::example("relay-v1").unwrap();
        // Choose three distinct delays, then move only the final hop one
        // microsecond later. The middle trial alone crosses the deadline.
        let original = SimulationRequest::new(vec![baseline.clone()], (1..=8).collect(), 0, &token)
            .unwrap()
            .run(&token)
            .unwrap();
        let mut arrivals: Vec<_> = original
            .trials
            .iter()
            .map(|trial| (trial.runs[0].summary.latency.p50_us.unwrap(), trial.seed))
            .collect();
        arrivals.sort_unstable();
        arrivals.dedup_by_key(|t| t.0);
        let seeds = arrivals[..3].iter().map(|t| t.1).collect();
        baseline.scenario.traffic[0].deadline_us = arrivals[1].0;
        let mut later = baseline.clone();
        later.paths[8] = ReferencePath::new(103, 104, 600., PowerEvidence::Known(-100.));
        let batch = SimulationRequest::new(vec![baseline, later], seeds, 0, &token)
            .unwrap()
            .run(&token)
            .unwrap();
        let deltas: Vec<_> = batch.trials.iter().map(|t| t.delta.unwrap()).collect();
        assert_eq!(deltas, [0., -1., 0.]);
        assert_eq!(batch.paired_delta, Some(-1. / 3.));
        // Unpaired resampling could incorrectly give a positive upper bound.
        assert_eq!(batch.interval_95, Some([-1., 0.]));
    }

    #[test]
    fn simulation_paired_runs() {
        let token = CancellationToken::new();
        let baseline = ScenarioArtifact::example("relay-v1").unwrap();
        let compare = |alternative| {
            let request = SimulationRequest::new(
                vec![baseline.clone(), alternative],
                vec![11, 22, 33],
                200,
                &token,
            )
            .unwrap();
            compare_runs(&SimulationComparison::try_from(request).unwrap(), &token).unwrap()
        };
        let identical = compare(baseline.clone());
        assert_eq!(identical.paired_delta, 0.0);
        assert_eq!(identical.interval_95, Some([0.0, 0.0]));
        assert_eq!(identical.trials.len(), 3);
        for trial in &identical.trials {
            assert_eq!(trial.runs[0], trial.runs[1]);
        }
        let changed = compare(ScenarioArtifact::example("relay-off-v1").unwrap());
        assert_eq!(changed.paired_delta, -1.0);
        assert_eq!(changed.interval_95, Some([-1.0, -1.0]));
        let mut timers = Vec::new();
        for trial in &changed.trials {
            let [a, b] = trial.runs.as_slice() else {
                panic!()
            };
            assert_eq!(a.traffic_digest, b.traffic_digest);
            assert_ne!(a.scenario_digest, b.scenario_digest);
            assert_eq!(a.propagation_digest, b.propagation_digest);
            assert!(a.propagation_digest.is_some());
            assert_eq!(trial.delta, Some(-1.0));
            let timer = |run: &RunSummary| {
                run.trace
                    .iter()
                    .find(|r| r.rule == "mc.forward" && r.actor == 2)
                    .unwrap()
                    .decision
            };
            assert_eq!(timer(a), timer(b));
            timers.push(timer(a));
        }
        assert!(timers.windows(2).any(|pair| pair[0] != pair[1]));
    }
}
