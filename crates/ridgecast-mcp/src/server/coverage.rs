use super::{RidgeCastServer, coverage_id, invalid_request, session_id};
use crate::params::{
    CoverageIdParams, LoadCoverageArtifactParams, SaveCoverageArtifactParams,
    SolveAntennaHeightParams, StartCoverageParams,
};
use ridgecast_engine::headless::{
    CoverageId, Engine, Session, artifacts::PreparedCoverage, coverage_archive::ArchiveSources,
};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ErrorData;
use rmcp::{tool, tool_router};
use std::sync::Arc;

/// Freeze COW graph identities, effective policy inputs and the engine revisions
/// before validation. At commit only bounded comparisons and atomic reads run.
pub(super) struct ArchiveCommit {
    snapshot: Session,
    model: u64,
    sources: ArchiveSources,
}

impl ArchiveCommit {
    pub(super) fn capture(session: &Session, engine: &Engine) -> Result<Self, String> {
        if session
            .mesh
            .config
            .coverage_workspace
            .as_ref()
            .is_some_and(|w| w.selected_nodes.len() > 4096 || w.selection_order.len() > 4096)
        {
            return Err("Coverage selection exceeds the portable archive limit.".into());
        }
        Ok(Self {
            snapshot: Session {
                id: session.id.clone(),
                origin: session.origin.clone(),
                migrated_on_load: session.migrated_on_load,
                dirty: session.dirty,
                solve_generation: session.solve_generation,
                mesh: session.mesh.clone(),
            },
            model: engine.model_revision(),
            sources: ArchiveSources::capture(engine.terrain(), engine.land_cover()),
        })
    }

    fn current(&self, session: &Session, engine: &Engine) -> bool {
        let frozen = &self.snapshot.mesh;
        let live = &session.mesh;
        let a = &frozen.config;
        let b = &live.config;
        self.snapshot.id == session.id
            && self.snapshot.solve_generation == session.solve_generation
            && frozen.node_list_identity() == live.node_list_identity()
            && Arc::ptr_eq(&frozen.systems, &live.systems)
            && frozen.frequency_mhz == live.frequency_mhz
            && a.ambient_noise == b.ambient_noise
            && a.snr_color_marginal == b.snr_color_marginal
            && a.best_unit_threshold == b.best_unit_threshold
            && a.coverage_hex_resolution_m == b.coverage_hex_resolution_m
            && a.coverage_range_m == b.coverage_range_m
            && match (&a.coverage_workspace, &b.coverage_workspace) {
                (Some(x), Some(y)) => x.same_calculation(y),
                (None, None) => true,
                _ => false,
            }
            && self.model == engine.model_revision()
            && self.sources.matches(engine.terrain(), engine.land_cover())
    }
}

pub(super) fn publish_archive(
    state: &super::ServerState,
    artifact: &mut PreparedCoverage,
    guard: Option<&ArchiveCommit>,
) -> Result<CoverageId, String> {
    state
        .coverage
        .store_checked(artifact, guard.map(|_| &state.sessions), |session| {
            guard.is_some_and(|g| g.current(session, &state.engine))
        })
}

#[tool_router(router = coverage_router, vis = "pub(super)")]
impl RidgeCastServer {
    #[tool(
        description = "Generate a coverage map for one or more transmitters and return a job \
                       handle. Reports area and population reached per signal band, and the \
                       extent covered. This is the expensive operation: every cell needs a \
                       terrain profile, so expect minutes. For a single place, signal_at_point is \
                       seconds instead. Poll job_status."
    )]
    pub(super) async fn start_coverage(
        &self,
        Parameters(params): Parameters<StartCoverageParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let state = self.state.clone();
        let id = session_id(&params.session_id);
        let replay = params.use_saved_workspace.unwrap_or(false);
        if replay
            && (params.nodes.is_some()
                || params.points.is_some()
                || params.resolution_m.is_some()
                || params.range_m.is_some()
                || params.angular_resolution_deg.is_some()
                || params.direction.is_some()
                || params.merge_mode.is_some()
                || params.merge_modes.is_some()
                || params.unique_target.is_some()
                || params.algorithm.is_some()
                || params.receiver_antenna_height_m.is_some()
                || params.receiver_antenna_gain_dbi.is_some()
                || params.receiver_tx_power_dbm.is_some())
        {
            return Err(invalid_request(
                "use_saved_workspace cannot be combined with explicit coverage inputs.".into(),
            ));
        }

        let mut receiver = ridgecast_engine::headless::link::default_receiver();
        if let Some(height) = params.receiver_antenna_height_m {
            if !(0.0..=1000.0).contains(&height) {
                return Err(invalid_request(format!(
                    "receiver_antenna_height_m must lie within 0..1000; got {height}"
                )));
            }
            receiver.antenna_height_agl = height;
        }
        if let Some(gain) = params.receiver_antenna_gain_dbi {
            receiver.antenna_gain_dbi = gain;
        }
        if let Some(power) = params.receiver_tx_power_dbm {
            receiver.tx_power_dbm = power;
        }

        let mut request = ridgecast_engine::headless::CoverageRequest::new(receiver);
        if let Some(resolution) = params.resolution_m {
            request.resolution_m = resolution;
        }
        if let Some(range) = params.range_m {
            request.range_m = range;
        }
        if let Some(sweep) = params.angular_resolution_deg {
            request.angular_resolution_deg = sweep;
        }
        request.mode = match params.direction.as_deref().unwrap_or("tx") {
            "tx" => ridgecast_engine::jobs::CoverageMode::TxCoverage,
            "rx" => ridgecast_engine::jobs::CoverageMode::RxCoverage,
            "two_way" => ridgecast_engine::jobs::CoverageMode::TwoWayCoverage,
            other => {
                return Err(invalid_request(format!(
                    "unknown direction {other:?}; expected tx, rx or two_way"
                )));
            }
        };
        use ridgecast_engine::jobs::{CoverageAlgorithm, CoverageMergeMode};
        const MODES: [(&str, CoverageMergeMode); 4] = [
            ("max_margin", CoverageMergeMode::MaxFadeMargin),
            ("best_unit", CoverageMergeMode::BestUnit),
            ("redundancy", CoverageMergeMode::Redundancy),
            ("unique", CoverageMergeMode::UniqueCoverage),
        ];
        let parse_mode = |name: &str| {
            MODES.iter().copied().find(|&(slug, _)| slug == name).ok_or_else(|| {
                invalid_request(format!("Unknown coverage merge mode {name:?}; use max_margin, best_unit, redundancy or unique."))
            })
        };
        let grouped = params.merge_modes.is_some();
        let mut modes = match params.merge_modes.as_deref() {
            Some(_) if params.merge_mode.is_some() => {
                return Err(invalid_request(
                    "Choose either merge_mode or merge_modes.".into(),
                ));
            }
            Some([all]) if all == "all" => MODES.to_vec(),
            Some(names) if (1..=MODES.len()).contains(&names.len()) => names
                .iter()
                .map(|name| parse_mode(name))
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => {
                return Err(invalid_request(
                    "merge_modes must contain one to four distinct modes, or ['all'].".into(),
                ));
            }
            None => vec![parse_mode(
                params.merge_mode.as_deref().unwrap_or("max_margin"),
            )?],
        };
        let mut seen_modes = std::collections::HashSet::new();
        if modes.iter().any(|(name, _)| !seen_modes.insert(*name)) {
            return Err(invalid_request(
                "merge_modes contains duplicate modes.".into(),
            ));
        }
        request.algorithm = match params.algorithm.as_deref().unwrap_or("radial_sweep") {
            "radial_sweep" => CoverageAlgorithm::RadialSweep,
            "vertex_grid" => CoverageAlgorithm::VertexGrid,
            other => {
                return Err(invalid_request(format!(
                    "Unknown coverage algorithm {other:?}; use radial_sweep or vertex_grid."
                )));
            }
        };
        let unique_target = params
            .unique_target
            .as_deref()
            .map(|node| state.sessions.resolve_node(&id, node))
            .transpose()
            .map_err(invalid_request)?;
        if unique_target.is_some()
            && !modes
                .iter()
                .any(|(_, mode)| *mode == CoverageMergeMode::UniqueCoverage)
        {
            return Err(invalid_request(
                "unique_target requires the unique merge mode.".into(),
            ));
        }

        // Node references resolve now, so a typo fails immediately rather than
        // becoming a job that fails later.
        let mut transmitters: Vec<ridgecast_engine::headless::CoverageTransmitter> = Vec::new();
        if let Some(references) = &params.nodes {
            for reference in references {
                transmitters.push(ridgecast_engine::headless::CoverageTransmitter::Node(
                    state
                        .sessions
                        .resolve_node(&id, reference)
                        .map_err(invalid_request)?,
                ));
            }
        }
        for point in params.points.iter().flatten() {
            transmitters.push(ridgecast_engine::headless::CoverageTransmitter::Place(
                ridgecast_engine::headless::PlaceTransmitter {
                    name: point.name.clone(),
                    lat: point.lat,
                    lon: point.lon,
                    antenna_height_m: point.antenna_height_m,
                    tx_power_dbm: point.tx_power_dbm,
                    antenna_gain_dbi: point.antenna_gain_dbi,
                },
            ));
        }
        request.transmitters = transmitters;
        let snapshot = self
            .blocking(move |state| {
                state
                    .sessions
                    .with(&id, |session| ridgecast_engine::headless::Session {
                        id: session.id.clone(),
                        origin: session.origin.clone(),
                        migrated_on_load: session.migrated_on_load,
                        dirty: session.dirty,
                        solve_generation: session.solve_generation,
                        mesh: session.mesh.clone(),
                    })
            })
            .await?;
        if replay {
            request = ridgecast_engine::headless::CoverageRequest::from_project(&snapshot)
                .map_err(invalid_request)?;
            modes[0] = MODES
                .into_iter()
                .find(|&(_, mode)| mode == request.merge_mode)
                .ok_or_else(|| {
                    invalid_request("Saved workspace has an unsupported merge mode.".into())
                })?;
        }
        request.accept_terrain_budget = params.accept_terrain_budget.unwrap_or(false);
        request.include_cells = params.include_cells.unwrap_or(false);
        request.cell_budget = params.cell_budget;
        if grouped && request.include_cells {
            return Err(invalid_request(
                "Use export_coverage to retrieve cells from a merge_modes job.".into(),
            ));
        }

        let mut planned = Vec::with_capacity(modes.len());
        let mut node_count = 0;
        let mut estimated_cells = 0.0;
        for (slug, mode) in modes {
            let mut view = request.clone();
            view.merge_mode = mode;
            view.unique_target =
                unique_target.filter(|_| mode == CoverageMergeMode::UniqueCoverage);
            let workload = view.plan(&snapshot).map_err(invalid_request)?;
            node_count = workload.node_count;
            estimated_cells += workload.estimated_cells;
            planned.push((slug, view));
        }
        if request
            .cell_budget
            .is_some_and(|budget| estimated_cells > budget as f64)
        {
            return Err(invalid_request(format!(
                "The selected modes request about {estimated_cells:.0} node-cells in total, exceeding cell_budget."
            )));
        }

        let worker_state = state.clone();
        let publish_state = state.clone();
        // The caller's own references, which is what it will recognise in a
        // job listing; the resolved IDs mean nothing to it.
        let mut named: Vec<String> = params.nodes.clone().unwrap_or_default();
        named.extend(params.points.iter().flatten().map(|p| p.name.clone()));
        // Naming the transmitters, not just counting them: several coverage
        // jobs often run at once while comparing candidate sites, and a list of
        // identical "1 node(s) at 250 m" labels leaves the caller matching
        // results back to places by job id alone, which is easy to get wrong.
        let label = match named.len() {
            0 => format!("{node_count} node(s) at {:.0} m", request.resolution_m),
            1..=3 => format!("{} at {:.0} m", named.join(", "), request.resolution_m),
            _ => format!(
                "{} and {} more at {:.0} m",
                named[..2].join(", "),
                named.len() - 2,
                request.resolution_m
            ),
        };
        let job = state.jobs.spawn_with_borrowed_commit(
            "coverage", label,
            move |context| {
                static EXACT_RUN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
                let _exact_run = request.cell_budget.map(|_| EXACT_RUN.try_acquire()
                    .map_err(|_| "An exact-resolution coverage job is already running. Wait for it to finish or cancel it.")).transpose()?;
                let mut results = Vec::with_capacity(planned.len());
                let mut prepared = Vec::with_capacity(planned.len());
                for (slug, view) in planned {
                    context.check()?;
                    context.set_phase(format!("Calculating {slug} coverage"));
                    let (outcome, artifact) = ridgecast_engine::headless::coverage::run_artifact(
                        &worker_state.engine, &snapshot, &view, &context,
                    )?;
                    let mut value = serde_json::to_value(outcome).map_err(|error| error.to_string())?;
                    value["mode"] = serde_json::json!(slug);
                    results.push(value);
                    prepared.push(worker_state.coverage.prepare(artifact));
                }
                Ok((results, prepared))
            },
            move |(results, prepared)| {
                let mut results = std::mem::take(results);
                for (value, id) in results.iter_mut().zip(publish_state.coverage.store_group(prepared)?) {
                    value["coverage_id"] = serde_json::json!(id);
                    value["coverage_id_note"] = serde_json::json!("Pass this ID to export_coverage to export the retained cells.");
                }
                Ok(if grouped { serde_json::json!({ "results": results }) } else { results.remove(0) })
            },
        )
            .map_err(invalid_request)?;

        Ok(Json(serde_json::json!({
            "job_id": job,
            "estimated_cells": estimated_cells.round(),
            "cell_budget": params.cell_budget,
            "next_step": "Poll job_status. Terrain downloads happen first and are reported as a \
                          phase.",
        })))
    }

    #[tool(
        description = "Work out how high the antennas have to be for a path to work: the inverse \
                       of evaluate_link. Aim for a fade margin or for 60% Fresnel clearance. \
                       Answers in seconds, because it reuses one terrain profile across every \
                       height it tries. The heights are what the radio needs; whether a structure \
                       that tall can be built there is a separate question."
    )]
    async fn solve_antenna_height(
        &self,
        Parameters(params): Parameters<SolveAntennaHeightParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let goal = match (params.target_margin_db, params.aim_for_fresnel) {
                (Some(_), Some(true)) => {
                    return Err(
                        "give either target_margin_db or aim_for_fresnel, not both".to_string()
                    );
                }
                (Some(margin), _) => ridgecast_engine::headless::HeightGoal::FadeMargin(margin),
                (None, Some(true)) => ridgecast_engine::headless::HeightGoal::Fresnel60,
                (None, _) => {
                    return Err(
                        "give target_margin_db, or aim_for_fresnel: true, so the solve has a target"
                            .to_string(),
                    );
                }
            };
            let mut request = ridgecast_engine::headless::HeightSolveRequest::new(goal);
            if let Some(raise) = params.raise.as_deref() {
                request.raise = ridgecast_engine::headless::RaiseWhich::from_slug(raise)
                    .ok_or_else(|| {
                        format!(
                            "unknown raise {raise:?}; expected one of: {}",
                            ridgecast_engine::headless::RaiseWhich::ALL
                                .iter()
                                .map(|which| which.slug())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })?;
            }
            if let Some(ceiling) = params.max_height_m {
                request.max_height_m = ceiling;
            }
            request.reference = match params.reference.as_deref().unwrap_or("noise_floor") {
                "noise_floor" => ridgecast_engine::headless::ReferenceLevel::NoiseFloor,
                "sensitivity" => ridgecast_engine::headless::ReferenceLevel::Sensitivity,
                other => {
                    return Err(format!(
                        "unknown reference {other:?}; expected noise_floor or sensitivity"
                    ));
                }
            };

            let template = ridgecast_engine::headless::link::default_receiver();
            let session = params
                .session_id
                .as_deref()
                .map(|raw| state.sessions.handle(&session_id(raw)))
                .transpose()?;
            let held = session
                .as_ref()
                .map(|handle| {
                    handle
                        .lock()
                        .map_err(|_| "the session is poisoned; close and reopen it".to_string())
                })
                .transpose()?;
            let mesh = held.as_ref().map(|session| &session.mesh);

            let from = ridgecast_engine::headless::link::resolved_or_coordinate(
                mesh,
                params.from.node.as_deref(),
                params.from.coordinate(),
                "origin",
                &template,
            )?;
            let to = ridgecast_engine::headless::link::resolved_or_coordinate(
                mesh,
                params.to.node.as_deref(),
                params.to.coordinate(),
                "destination",
                &template,
            )?;
            let frequency_mhz = params
                .frequency_mhz
                .or_else(|| mesh.map(|mesh| mesh.frequency_mhz))
                .unwrap_or(910.525);
            let ambient_noise = mesh
                .map(|mesh| mesh.config.ambient_noise.clone())
                .unwrap_or_default();

            // Everything needed is now owned, so the session lock goes back
            // before the propagation work starts. That work builds a terrain
            // profile and can block on a tile download; holding the lock across
            // it would stall every other call on this network for the duration,
            // for no benefit, exactly as the coverage path avoids doing.
            drop(held);

            ridgecast_engine::headless::heights::solve(
                &state.engine,
                &from,
                &to,
                frequency_mhz,
                &request,
                &ambient_noise,
            )
        })
        .await
    }

    #[tool(
        description = "List the coverage results this server is holding. A finished coverage run \
                       keeps its cells so they can be exported or reused without recomputing, \
                       within a memory budget that evicts the oldest first. Reports whether each \
                       result carries the per-node margins the coverage-index analyses need."
    )]
    async fn list_coverage(&self) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(|state| {
            Ok(serde_json::json!({
                "retained": state.coverage.list()?,
                "retained_cells": state.coverage.retained_cells(),
                "cell_budget": ridgecast_engine::headless::artifacts::MAX_RETAINED_CELLS,
            }))
        })
        .await
    }

    #[tool(
        description = "Release a retained coverage result and free its memory. Worth doing after \
                       exporting a large run, so a later one is not evicted to make room."
    )]
    async fn drop_coverage(
        &self,
        Parameters(params): Parameters<CoverageIdParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let existed = state.coverage.drop_one(&coverage_id(&params.coverage_id))?;
            Ok(serde_json::json!({
                "coverage_id": params.coverage_id,
                "was_retained": existed,
                "retained_cells": state.coverage.retained_cells(),
            }))
        })
        .await
    }

    #[tool(
        description = "Persist retained numeric coverage, per-node/directional margins, unknown cells and immutable RF/network/source provenance to a versioned .rccov artifact. Explicit destination; atomic, bounded and cancelable worker job. Poll job_status."
    )]
    pub(super) async fn save_coverage_artifact(
        &self,
        Parameters(params): Parameters<SaveCoverageArtifactParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_write_path(&params.path, &[".rccov"])
            .map_err(invalid_request)?;
        let state = self.state.clone();
        let artifact = state
            .coverage
            .get(&coverage_id(&params.coverage_id))
            .map_err(invalid_request)?;
        let display_path = params.path.clone();
        let job = state.jobs.spawn("save_coverage_artifact", display_path.clone(), move |context| {
            let control = ridgecast_engine::export_job::ExportControl { flag: context.cancel_flag() };
            ridgecast_engine::headless::coverage_archive::save(&path, &artifact, params.overwrite.unwrap_or(false), &control)?;
            Ok(serde_json::json!({"path": display_path, "coverage_id": artifact.id, "saved": true}))
        }).map_err(invalid_request)?;
        Ok(Json(
            serde_json::json!({"job_id":job,"next_step":"Poll job_status; cancel_job cancels publication."}),
        ))
    }

    #[tool(
        description = "Open a portable .rccov result under a fresh handle. Supply session_id to verify two-way service against its saved coverage workspace, or also supply expected_coverage_id from a fresh calculation in the same session for ad hoc settings. Missing evidence or different inputs give a historical export-only handle. Invalid archives fail the job. Poll job_status."
    )]
    pub(super) async fn load_coverage_artifact(
        &self,
        Parameters(params): Parameters<LoadCoverageArtifactParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_read_path(&params.path, &[".rccov"])
            .map_err(invalid_request)?;
        let state = self.state.clone();
        let worker = state.clone();
        let publish = state.clone();
        let job = state.jobs.spawn_with_borrowed_commit("load_coverage_artifact", params.path.clone(), move |context| {
            use ridgecast_engine::headless::coverage_archive::AttachmentStatus;
            let control = ridgecast_engine::export_job::ExportControl { flag: context.cancel_flag() };
            let mut artifact = ridgecast_engine::headless::coverage_archive::load(&path, &control)
                .map_err(|e| format!("Coverage archive rejected. {e}"))?;
            let mut guard = None;
            let reason = if let Some(raw) = &params.session_id {
                let handle = worker.sessions.handle(&session_id(raw))?;
                let frozen = {
                    let session = handle.try_lock().map_err(|_| "Session busy. Retry the archive load.")?;
                    ArchiveCommit::capture(&session,&worker.engine)?
                };
                let reference=params.expected_coverage_id.as_deref()
                    .map(|id|worker.coverage.get(&coverage_id(id))).transpose();
                let status=match reference {
                    Ok(reference)=>artifact.attach_to_session(&frozen.snapshot,&worker.engine,reference.as_deref(),&context.token()),
                    Err(reason)=>AttachmentStatus::Historical(reason),
                };
                match status {
                    AttachmentStatus::Current { .. } => {
                        guard=Some(frozen);
                        None
                    }
                    AttachmentStatus::Historical(reason) => Some(reason),
                    AttachmentStatus::Rejected(reason) => return Err(format!("Coverage archive rejected. {reason}")),
                }
            } else {
                Some("No session supplied.".to_owned())
            };
            context.check()?;
            if let Some(reason) = &reason {
                artifact.restrict_to_history(reason);
            }
            let outcome = artifact.provenance.as_ref().and_then(|p| p.outcome);
            let mut result = serde_json::json!({
                "historical": reason.is_some(),
                "attachment": if reason.is_some() {"historical"} else {"current"},
                "reason": reason,
                "radius_m": artifact.resolution_m,
                "requested_radius_m": outcome.and_then(|o|o.service).map(|r|r.requested_radius_m),
                "cells": artifact.cells.len(),
                "contributors": artifact.node_ids,
                "unavailable_paths": outcome.map(|o|o.unavailable_paths),
            });
            result["coverage_id"] = serde_json::Value::Null;
            Ok((worker.coverage.prepare(artifact), result, guard))
        }, move |(artifact, result, guard)| {
            let id = publish_archive(&publish,artifact,guard.as_ref())?;
            result["coverage_id"] = serde_json::json!(id);
            Ok(result.take())
        }).map_err(invalid_request)?;
        Ok(Json(
            serde_json::json!({"job_id":job,"next_step":"Poll job_status for the new coverage_id."}),
        ))
    }
}
