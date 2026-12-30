use super::{
    AnalysisKindUi, AnalysisMessage, AnalysisOutcome, AuthoredInputsReply, ConnectivityDisplay,
    FailureOutcome, RouteEndpoints, RouteOutcome, SweepDisplay,
};
use crate::analysis::assumptions::CandidateWeights;
use crate::analysis::builder::build_snapshot_cancellable;
use crate::analysis::connectivity::analyze_backbone_connectivity;
use crate::analysis::disjoint::{DisjointMode, IndependentRouteRequest, independent_routes};
use crate::analysis::facilities::FacilityIndex;
use crate::analysis::jobs::{AnalysisError, CancellationToken};
use crate::analysis::readiness;
use crate::analysis::resilience::analyze_articulation_points;
use crate::analysis::routing::{
    RouteObjective, RouteRequest, analyze_weakest_link, find_best_route,
    find_best_routes_cancellable,
};
use crate::analysis::snapshot::{LinkPolicy, NetworkSnapshot, NodeIx};
use crate::analysis::sweep::{
    FailureOptions, ServiceDirection, SweepScope, backbone_service_state,
    component_sizes_excluding, mutual_neighbors, n_minus_one_sweep, resolve_backbone,
};
use crate::analysis::throughput::{
    PacketProfile, ThroughputModel, ThroughputRequest, estimate_route_throughput,
};
use crate::analysis::warnings::AnalysisWarning;
use crate::app::RidgeCastApp;
use eframe::egui;
use std::sync::mpsc::Sender;
use std::time::Instant;

/// Pins the accepted cells and the current settings independently of row selection.
struct ServiceRun {
    repaired: bool,
    cells: std::sync::Arc<Vec<crate::jobs::HexCell>>,
    metadata: crate::app::coverage_report::CoverageRunMetadata,
    receiver: crate::graph::models::ResolvedNodeProfile,
    method: crate::jobs::CoverageAlgorithm,
    requested_radius_m: f64,
    range_m: f64,
    angular_resolution_deg: f64,
}

impl RidgeCastApp {
    /// Starts an analysis on a worker thread, cancelling any run already in flight.
    ///
    /// Existing analyses persist the current parameters as an undoable profile change.
    /// A shared outage uses a read-only baseline. Failed checks leave the last report intact.
    /// The worker sees only an immutable snapshot plus cloned settings, and every result field it
    /// will publish is staged as `pending_*` until `poll_analysis` receives `Done`.
    pub(crate) fn start_analysis(&mut self, ctx: &egui::Context, kind: AnalysisKindUi) {
        self.sync_analysis_profile();
        // A refresh can start after the button was drawn. Keep this wait
        // transient and leave any previous worker or report untouched.
        let Some(live) = self.ready_service_data() else {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
            return;
        };
        if let Some(reason) = self.analysis_blocker_at(kind, live) {
            self.analysis.error = Some(reason);
            self.analysis.show_window = true;
            return;
        }
        let mut profile = self.analysis.profile();
        let route = kind == AnalysisKindUi::RouteCoverage;
        let area = kind == AnalysisKindUi::ServiceArea || route;
        if area {
            profile.direction = ServiceDirection::TwoWay;
        }
        let builds =
            (kind == AnalysisKindUi::CompareBuilds).then_some(self.analysis.builds.settings);
        let placement = if builds.is_some() {
            match self.capture_build_placement() {
                Ok(value) => value,
                Err(error) => {
                    self.analysis.error = Some(error);
                    self.analysis.show_window = true;
                    return;
                }
            }
        } else {
            None
        };
        if !area
            && builds.is_none()
            && kind != AnalysisKindUi::GroupOutage
            && self.mesh.config.analysis_profile.as_ref() != Some(&profile)
        {
            let before = crate::app::NetworkSettings::capture(&self.mesh);
            self.mesh.config.analysis_profile = Some(profile.clone());
            self.analysis.restored_profile = Some(profile.clone());
            self.push_command(crate::app::NetworkCommand::SettingsChanged {
                before,
                after: crate::app::NetworkSettings::capture(&self.mesh),
            });
            self.save_network();
        }
        self.cancel_analysis();

        let fingerprint = self.analysis_fingerprint(live);
        let options = self.analysis.snapshot_options(fingerprint);
        // Pair/failure selections contain at most two IDs; candidate requests
        // have a domain limit of 512. No unbounded selection copy runs here.
        let screen = crate::app::ui::radio::screen(ctx);
        let selected = if kind == AnalysisKindUi::RadioCheck {
            if self.selection.selected_nodes.len() == 1
                && self.analysis_link_graph_blocker().is_none()
            {
                self.selection.selected_nodes.iter().copied().collect()
            } else {
                Vec::new()
            }
        } else if kind.needs_pair() {
            self.analysis_route_selection()
                .map(|pair| self.analysis_route_pair(pair))
                .map_or_else(Vec::new, |(source, destination)| vec![source, destination])
        } else if kind.needs_single_node()
            || kind == AnalysisKindUi::RankCandidates
            || builds.is_some()
        {
            let mut selected = self
                .selection
                .selected_nodes
                .iter()
                .copied()
                .collect::<Vec<_>>();
            selected.sort_unstable();
            selected
        } else {
            Vec::new()
        };

        self.analysis.builds.pending_placement = placement.clone();
        self.analysis.builds.pending = builds.map(|settings| (settings, selected.clone()));
        let policy = self.analysis.policy();
        let direction = profile.direction;
        let objective = self.analysis.objective;
        let disjoint_mode = self.analysis.disjoint_mode;
        let exact_contention = self.analysis.exact_contention;
        let articulation_only = self.analysis.sweep_articulation_only;
        let outage =
            (kind == AnalysisKindUi::GroupOutage).then(|| self.analysis.outage.selection());
        let mut route_index = None;
        let area_layer = if route {
            self.study_route().map(|(layer, index)| {
                route_index = Some(index);
                layer.clone()
            })
        } else if area {
            self.area_layer().cloned()
        } else {
            None
        };
        self.analysis.pending_area = area_layer.as_ref().map(|layer| {
            Box::new(AreaKey {
                route_index,
                layer: layer.clone(),
                coverage: RepairKey::capture(self),
                mode: self.coverage_settings.mode,
                population: self.population_manager.data_revision(),
                margin: policy.minimum_margin_db_tenths,
                facilities: self.mesh.config.facilities.clone(),
            })
        });
        let height = self
            .coverage_settings
            .test_node
            .resolve(None)
            .antenna_height_agl;
        let policy_text = if area {
            format!(
                "Local two-way RF · requested {:.2} dB · effective {:.1} dB · receiver {:.2} m AGL",
                profile.minimum_margin_db,
                f64::from(policy.minimum_margin_db_tenths) / 10.,
                height
            )
        } else if let Some(settings) = builds {
            format!(
                "{} · {:?} · requested {:.2} dB · effective {:.1} dB · receiver {:.2} m AGL",
                settings.service.label(),
                direction,
                profile.minimum_margin_db,
                f64::from(policy.minimum_margin_db_tenths) / 10.,
                height
            )
        } else {
            self.analysis.describe_policy()
        };
        let candidate_weights = self.analysis.candidate_weights;
        let candidate_project_pair = (
            self.analysis.candidate_route_source,
            self.analysis.candidate_route_destination,
        );
        let cache_root = self.active_cache_root.clone();
        let source_mesh = self.mesh.analysis_source_snapshot();
        let terrain = self.terrain_manager.clone();
        let propagation = self.radio_settings.propagation_settings.clone();
        let land_cover = self.land_cover_manager.clone();
        let land_cover_config = self.land_cover_config.clone();
        let facility_population = self.population_manager.clone();

        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = CancellationToken::default();
        self.analysis.rx = Some(rx);
        self.analysis.cancel = Some(cancel.clone());
        self.analysis.running = Some(kind);
        self.analysis.progress = None;
        self.analysis.started_at = Some(Instant::now());
        self.analysis.error = None;
        self.analysis.pending_direction = direction;
        self.analysis.pending_fingerprint = fingerprint;
        self.analysis.pending_policy = policy_text.clone();
        self.analysis.pending_profile = Some(profile.clone());
        self.analysis.pending_propagation = Some(propagation.clone());
        self.analysis.pending_land_cover = Some(land_cover_config.clone());
        self.analysis.show_window = true;

        let ctx = ctx.clone();

        // Only the demand-weighted analyses read coverage. Sharing the cells is
        // an `Arc` clone; the pass over them — millions of cells on a large
        // coverage — happens on the worker, not here.
        // Not shared while coverage is still streaming. Holding the `Arc` would
        // make every remaining chunk append deep-copy the whole raster, since
        // that append goes through `Arc::make_mut` — and a half-built coverage
        // would give a misleading population figure anyway.
        let coverage_ready =
            !self.coverage_run.is_calculating_coverage && !self.coverage_display.cache.is_empty();
        let conflict_cells = (kind == AnalysisKindUi::RepeaterConflicts && coverage_ready)
            .then(|| self.coverage_display.cache.clone());
        let fallback_km = self.analysis.repeater_fallback_km;
        let service_run = self
            .service_input_at(live)
            .filter(|_| kind.needs_coverage())
            .map(|input| ServiceRun {
                repaired: input.repaired,
                cells: input.cells.clone(),
                metadata: input.source.run_metadata(),
                receiver: self.coverage_settings.test_node.resolve(None),
                method: self.coverage_settings.algorithm,
                requested_radius_m: self.coverage_settings.hex_resolution_m,
                range_m: self.coverage_settings.range_m,
                angular_resolution_deg: self.coverage_settings.angular_resolution_deg,
            });
        self.analysis.pending_coverage_version = service_run
            .as_ref()
            .map(|run| (run.repaired, run.metadata.version));
        std::thread::spawn(move || {
            let report_propagation = propagation.clone();
            let _settings = crate::engine::propagation::enter_settings_snapshot(propagation);
            let started = Instant::now();
            let capture_sources = || {
                crate::analysis::comparison::ComparisonSources::capture(
                    &terrain,
                    &land_cover,
                    &facility_population,
                )
            };
            let sources = (outage.is_some() || builds.is_some()).then(capture_sources);
            if outage.is_some()
                && let Err(error) =
                    crate::analysis::group_outage::validate_assignments(&source_mesh, &cancel)
            {
                let _ = tx.send(AnalysisMessage::Failed(error.to_string()));
                ctx.request_repaint();
                return;
            }
            let (snapshot, mut warnings) =
                match build_snapshot_cancellable(&source_mesh, &options, &cancel) {
                    Ok(snapshot) => snapshot,
                    Err(_) => return,
                };
            let need = kind.need(
                &selected,
                candidate_project_pair,
                source_mesh.config.facilities.is_some(),
            );
            let inputs = match readiness::validate_request(&snapshot, &need, None) {
                Ok(inputs) => inputs,
                Err(issues) => {
                    let _ = tx.send(AnalysisMessage::Failed(readiness::describe(&issues)));
                    ctx.request_repaint();
                    return;
                }
            };
            let route_endpoints =
                inputs
                    .route
                    .filter(|_| kind.needs_pair())
                    .map(|(source, destination)| {
                        let source = &snapshot.nodes[usize::from(source)];
                        let destination = &snapshot.nodes[usize::from(destination)];
                        RouteEndpoints {
                            source_id: source.project_id,
                            source_name: source.display_name.clone(),
                            destination_id: destination.project_id,
                            destination_name: destination.display_name.clone(),
                        }
                    });
            let needs_facilities = matches!(
                kind,
                AnalysisKindUi::FacilityService
                    | AnalysisKindUi::GroupOutage
                    | AnalysisKindUi::CompareBuilds
                    | AnalysisKindUi::PopulationService
                    | AnalysisKindUi::RankCandidates
            );
            let facility_mesh = if needs_facilities {
                let mut mesh = crate::graph::routing::MeshNetwork::new();
                mesh.systems = source_mesh.systems.clone();
                mesh.config = source_mesh.config.clone();
                mesh.frequency_mhz = source_mesh.frequency_mhz;
                for node in source_mesh.nodes() {
                    if cancel.is_canceled() {
                        return;
                    }
                    mesh.add_node(node.clone());
                }
                Some(mesh)
            } else {
                None
            };
            // Only these checks need coordination or transmitter metadata.
            // Release the graph before terrain work to limit copy-on-write.
            let prepared_check = match kind {
                AnalysisKindUi::RadioCheck => Some(
                    crate::analysis::radio_check::analyze(
                        &source_mesh,
                        &snapshot,
                        &policy,
                        selected
                            .first()
                            .and_then(|id| snapshot.nodes.iter().find(|n| n.project_id == *id))
                            .map(|n| n.ix),
                        screen,
                        &cancel,
                    )
                    .map(|r| AnalysisOutcome::Radio(Box::new(r))),
                ),
                AnalysisKindUi::RepeaterConflicts => Some(
                    crate::analysis::repeater_conflicts::analyze(
                        &source_mesh,
                        &snapshot,
                        conflict_cells.as_deref().map_or(&[], Vec::as_slice),
                        f32::from(policy.minimum_margin_db_tenths) / 10.,
                        fallback_km,
                        &cancel,
                    )
                    .map(|r| AnalysisOutcome::Repeaters(Box::new(r))),
                ),
                _ => None,
            };
            drop(conflict_cells);
            let noise = source_mesh.config.ambient_noise.clone();
            let mut recheck = None;
            let service_run = service_run.and_then(|run| {
                use crate::analysis::evidence::{CoverageNeed, ServiceSettings};
                let source = run.metadata.service_source();
                let settings = ServiceSettings {
                    receiver: &run.receiver,
                    method: run.method,
                    requested_radius_m: run.requested_radius_m,
                    range_m: run.range_m,
                    angular_resolution_deg: run.angular_resolution_deg,
                    frequency_mhz: source_mesh.frequency_mhz,
                    propagation: &report_propagation,
                    land_cover: &land_cover_config,
                    noise: &noise,
                };
                let resolved = source
                    .contributors
                    .iter()
                    .map(|id| {
                        if cancel.is_canceled() {
                            return None;
                        }
                        source_mesh.resolve_node(*id)
                    })
                    .collect::<Option<Vec<_>>>()?;
                let input_digest =
                    settings.digest(resolved.iter().map(Some), || !cancel.is_canceled())?;
                let data = crate::coverage_run::ServiceData {
                    terrain: &terrain,
                    land_cover: &land_cover,
                    settings: &report_propagation,
                    noise: &noise,
                    range_m: run.range_m,
                };
                let expected = source.outcome.service?.data_digest;
                if sources.is_some() || route {
                    data.recheck_analysis_sources(&resolved, expected, &cancel)
                        .ok()?;
                    recheck = Some((data, resolved, expected));
                } else if data.digest(&resolved, || !cancel.is_canceled())? != expected {
                    return None;
                }
                let need = CoverageNeed {
                    version: run.metadata.version,
                    input_digest,
                    contributors: snapshot.node_project_ids.clone(),
                };
                Some((run.cells, source, need))
            });
            let comparison_links = (outage.is_some() || builds.is_some()).then(|| {
                use crate::analysis::comparison::{ComparisonLinks, LinkResources};
                if service_run.is_none() {
                    return Err(AnalysisError::MissingData(
                        "Calculate current two-way coverage for all enabled radios together."
                            .into(),
                    ));
                }
                let hubs = snapshot
                    .nodes
                    .iter()
                    .filter(|n| n.is_backbone)
                    .map(|n| n.project_id)
                    .collect();
                let mut service = crate::analysis::service_policy::ServicePolicy::mesh(
                    hubs,
                    direction,
                    policy.clone(),
                );
                if let Some(settings) = builds {
                    service.objective = settings.service;
                }
                ComparisonLinks::sample(
                    &source_mesh,
                    &snapshot,
                    service,
                    LinkResources {
                        root: &cache_root,
                        terrain: &terrain,
                        propagation: &report_propagation,
                        config: &land_cover_config,
                        land_cover: &land_cover,
                        population: &facility_population,
                    },
                    &cancel,
                )
            });
            if let Some(Err(error)) = &comparison_links {
                let _ = tx.send(AnalysisMessage::Failed(error.to_string()));
                ctx.request_repaint();
                return;
            }
            let area_inventory = source_mesh.config.facilities.clone();
            drop(source_mesh);
            if cancel.is_canceled() {
                return;
            }
            let facility_index = if let Some(facility_mesh) = &facility_mesh {
                crate::analysis::facilities::resolve_inventory_for_policy(
                    facility_mesh,
                    &snapshot,
                    &policy,
                    &cancel,
                    |site, receiver| {
                        let evaluation = if sources.is_some() {
                            crate::link_eval::evaluate_link_profile_with_settings_cancellable(
                                site,
                                receiver,
                                facility_mesh.frequency_mhz,
                                &terrain,
                                &land_cover,
                                &land_cover_config,
                                &report_propagation,
                                &|| cancel.is_canceled(),
                            )
                        } else {
                            crate::link_eval::evaluate_link_profile(
                                site,
                                receiver,
                                facility_mesh.frequency_mhz,
                                &terrain,
                                &land_cover,
                                &land_cover_config,
                            )
                        }
                        .ok_or_else(|| "terrain unavailable for facility RF path".to_string())?;
                        if evaluation.terrain_source_summary.contains("Fallback")
                            || evaluation.terrain_source_summary == "Unknown"
                        {
                            return Err("terrain is unavailable for the facility path".into());
                        }
                        let margin = |tx: &crate::graph::models::ResolvedNodeProfile,
                                      rx: &crate::graph::models::ResolvedNodeProfile,
                                      elevation: f64| {
                            let noise = crate::engine::ambient_noise::calculate_for_node(
                                rx,
                                facility_mesh.frequency_mhz,
                                &land_cover,
                                Some(&facility_population),
                                &facility_mesh.config.ambient_noise,
                                None,
                                0,
                            )
                            .complete_noise_floor_dbm()
                            .unwrap_or(f64::NAN);
                            let bearing =
                                crate::graph::models::bearing_deg(tx.lat, tx.lon, rx.lat, rx.lon);
                            let reverse =
                                crate::graph::models::bearing_deg(rx.lat, rx.lon, tx.lat, tx.lon);
                            tx.prediction_for_ray_dbm(bearing, elevation) - evaluation.path_loss_db
                                + rx.gain_for_ray_dbi(reverse, -elevation)
                                - rx.system_loss_db
                                - noise
                        };
                        let elevation = evaluation.geometric_ray_elevation_deg();
                        Ok((
                            margin(site, receiver, elevation),
                            margin(receiver, site, -elevation),
                        ))
                    },
                )
            } else {
                Ok(None)
            };
            let facility_index = match facility_index {
                Ok(index) => index,
                Err(error) => {
                    let _ = tx.send(AnalysisMessage::Failed(error.to_string()));
                    ctx.request_repaint();
                    return;
                }
            };

            let mut prepared = match readiness::prepare_service(
                &snapshot,
                need,
                service_run
                    .as_ref()
                    .map(|(cells, source, expected)| (source.clone(), expected, cells.as_slice())),
                &policy,
                (!route).then_some(&facility_population),
                &cancel,
            ) {
                Ok(prepared) => prepared,
                Err(AnalysisError::Canceled) => return,
                Err(error) => {
                    let _ = tx.send(AnalysisMessage::Failed(error.to_string()));
                    ctx.request_repaint();
                    return;
                }
            };
            let study = kind
                .needs_coverage()
                .then(|| prepared.study(direction, &policy));
            let mut facility_index = facility_index;
            let prepared_check = if let (Some(layer), Some(index)) = (&area_layer, route_index) {
                Some(
                    crate::analysis::routes::summarize_route(
                        layer, index, &prepared, height, &policy, &cancel,
                    )
                    .map(|report| AnalysisOutcome::RouteCoverage(Box::new(report))),
                )
            } else if let Some(layer) = area_layer {
                Some(
                    crate::analysis::areas::summarize_layer(
                        &layer,
                        area_inventory.as_deref().map(Vec::as_slice),
                        &prepared,
                        height,
                        &policy,
                        &cancel,
                    )
                    .map(|report| AnalysisOutcome::Area(Box::new(report))),
                )
            } else if let Some(links) = comparison_links {
                prepared.report_grid(&mut warnings);
                Some((|| {
                    let inputs = links?.inputs(
                        prepared.evidence.take(),
                        service_run.as_ref().map(|(_, _, need)| need),
                        facility_index.take(),
                    )?;
                    if let Some(settings) = builds {
                        let placement = if let Some(input) = placement.as_ref() {
                            Some(crate::analysis::build_options::PlacementStudy {
                                mesh: facility_mesh.as_ref().ok_or_else(|| {
                                    AnalysisError::InvalidInput("Missing placement sites.".into())
                                })?,
                                input,
                                terrain: &terrain,
                            })
                        } else {
                            None
                        };
                        let table =
                            settings.run_with_placement(inputs, &selected, placement, &cancel)?;
                        let display = super::comparison::Display::new(table, &cancel)?;
                        return Ok(AnalysisOutcome::Builds(Box::new(display)));
                    }
                    let (groups, joint) = outage.ok_or_else(|| {
                        AnalysisError::InvalidInput("Missing outage selection.".into())
                    })?;
                    let report = crate::analysis::group_outage::run_outages(
                        inputs,
                        &profile.name,
                        &groups,
                        joint,
                        &cancel,
                    )?;
                    Ok(AnalysisOutcome::Outages(Box::new(report)))
                })())
            } else {
                prepared_check
            };
            let grid = if kind == AnalysisKindUi::GroupOutage || builds.is_some() || route {
                None
            } else {
                prepared.report_grid(&mut warnings)
            };

            let outcome = run_analysis(
                kind,
                &snapshot,
                &policy,
                RunParameters {
                    prepared_check,
                    direction,
                    failed: inputs.failed,
                    route: inputs.route,
                    objective,
                    disjoint_mode,
                    exact_contention,
                    articulation_only,
                    candidate_ids: selected,
                    candidate_weights,
                },
                grid,
                facility_index,
                &cancel,
                &tx,
                &ctx,
            );

            let message = match outcome {
                Ok((outcome, extra)) => {
                    for warning in extra {
                        crate::analysis::warnings::push_unique(&mut warnings, warning);
                    }
                    let names = snapshot
                        .nodes
                        .iter()
                        .map(|node| node.display_name.clone())
                        .collect::<Vec<_>>();
                    let csv = Self::analysis_csv_cancellable(
                        &outcome,
                        &names,
                        &snapshot.node_project_ids,
                        study.as_ref(),
                        &cancel,
                    );
                    if cancel.is_canceled() {
                        return;
                    }
                    let report_warnings =
                        warnings.iter().map(ToString::to_string).collect::<Vec<_>>();
                    let mut report = serde_json::json!({"analysis":kind.title(),"profile":profile,
                        "assumptions":policy_text,"propagation":report_propagation,
                        "land_cover":land_cover_config,"route_endpoints":&route_endpoints,
                        "warnings":report_warnings});
                    if let Some(study) = study {
                        report["service_study"] = serde_json::json!(study);
                        match &outcome {
                            AnalysisOutcome::Area(result) => {
                                report["area"] = serde_json::json!(result)
                            }
                            AnalysisOutcome::Builds(result) => {
                                report["builds"] = serde_json::json!(result.table)
                            }
                            AnalysisOutcome::Outages(result) => {
                                report["outage"] = serde_json::json!(result)
                            }
                            AnalysisOutcome::Service(impact) => {
                                report["failed_node_id"] = serde_json::json!(
                                    snapshot.node_project_ids[usize::from(impact.failed_node)]
                                );
                                report["service"] = serde_json::json!(impact.service);
                            }
                            AnalysisOutcome::Candidates(rows) => {
                                report["candidates"] = serde_json::json!(rows)
                            }
                            AnalysisOutcome::Sweep(result) => {
                                let mut rows = Vec::with_capacity(result.rows.len());
                                for row in &result.rows {
                                    if cancel.is_canceled() {
                                        return;
                                    }
                                    rows.push(serde_json::json!({"node_id":snapshot.node_project_ids[usize::from(row.failed_node)], "service":row.service}));
                                }
                                report["rows"] = serde_json::Value::Array(rows);
                            }
                            _ => {}
                        }
                    }
                    let json = if let AnalysisOutcome::RouteCoverage(result) = &outcome {
                        match super::routes::json(&report, result, || cancel.is_canceled()) {
                            Ok(json) => json,
                            Err(error) => {
                                if !cancel.is_canceled() {
                                    let _ = tx.send(AnalysisMessage::Failed(error));
                                    ctx.request_repaint();
                                }
                                return;
                            }
                        }
                    } else {
                        report["result_csv"] = serde_json::json!(csv);
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    };
                    if cancel.is_canceled() {
                        return;
                    }
                    AnalysisMessage::Done {
                        outcome: Box::new(outcome),
                        names,
                        route_endpoints,
                        warnings,
                        duration_ms: started.elapsed().as_millis(),
                        csv: std::sync::Arc::new(csv),
                        json: std::sync::Arc::new(json),
                    }
                }
                Err(error) => AnalysisMessage::Failed(route_endpoints.as_ref().map_or_else(
                    || error.to_string(),
                    |endpoints| format!("{}. {error}", endpoints.label()),
                )),
            };
            let message = if (sources.is_some() || route)
                && matches!(&message, AnalysisMessage::Done { .. })
                && let Err(e) = recheck
                    .ok_or_else(|| {
                        AnalysisError::MissingData("Recalculate service coverage.".into())
                    })
                    .and_then(|(data, resolved, expected)| {
                        data.recheck_analysis_sources(&resolved, expected, &cancel)
                    })
                    .and_then(|_| sources.map_or(Ok(()), |start| start.check(capture_sources())))
            {
                AnalysisMessage::Failed(e.to_string())
            } else {
                message
            };
            let _ = tx.send(message);
            ctx.request_repaint();
        });
    }

    /// Signals the running worker to stop and detaches from it. The previous result stays on
    /// screen; any late message from the worker is dropped with the receiver.
    pub(crate) fn cancel_analysis(&mut self) {
        if let Some(cancel) = self.analysis.cancel.take() {
            cancel.cancel();
        }
        self.analysis.builds.pending_placement = None;
        self.analysis.rx = None;
        self.analysis.running = None;
        self.analysis.progress = None;
    }

    /// Drains worker messages. Called once per frame from the update loop.
    ///
    /// Also cancels a running analysis whose network, propagation or land-cover inputs changed
    /// since it started, and applies or rejects finished authored-input imports.
    pub(crate) fn poll_analysis(&mut self, ctx: &egui::Context) {
        self.poll_route_plan(ctx);
        self.poll_alternatives();
        // Undo may have restored a different direction or reserve while a
        // completed sensitivity result was waiting for this frame.
        self.sync_analysis_profile();
        // Use one verified revision for both approval paths. While pending,
        // leave completions in their channels and the previous grid in place.
        let live = self.ready_service_data();
        if let Some(live) = live {
            self.poll_service_repair(live);
            self.poll_sensitivity();
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
        if let Some(rx) = &self.analysis.clipboard_rx
            && let Ok(result) = rx.try_recv()
        {
            self.analysis.clipboard_rx = None;
            if let Err(error) = result {
                self.analysis.error = Some(error);
            }
        }
        if let (Some(kind), Some(live)) = (self.analysis.running, live)
            && ((!(matches!(
                kind,
                AnalysisKindUi::RadioCheck
                    | AnalysisKindUi::RepeaterConflicts
                    | AnalysisKindUi::ServiceArea
                    | AnalysisKindUi::RouteCoverage
            ) || (kind == AnalysisKindUi::CompareBuilds
                && self.analysis.builds.settings.service
                    == crate::analysis::assumptions::ServiceObjective::Local))
                && self.analysis_link_graph_blocker().is_some())
                || (kind == AnalysisKindUi::CompareBuilds && self.build_request_changed())
                || self.study_changed(
                    kind,
                    self.analysis.pending_fingerprint,
                    self.analysis.pending_area.as_deref(),
                    self.analysis.pending_coverage_version,
                    live,
                )
                || self.analysis.pending_propagation.as_ref()
                    != Some(&self.radio_settings.propagation_settings)
                || self.analysis.pending_land_cover.as_ref() != Some(&self.land_cover_config))
        {
            self.cancel_analysis();
            self.analysis.error = Some("Network inputs changed; run the analysis again.".into());
        }
        if let Some(rx) = &self.analysis.input_import_rx
            && let Ok((epoch, revision, result)) = rx.try_recv()
        {
            let canceled = self
                .analysis
                .input_import_cancel
                .as_ref()
                .is_some_and(CancellationToken::is_canceled);
            self.analysis.input_import_rx = None;
            self.analysis.input_import_cancel = None;
            if canceled {
                self.analysis.error = Some("Authored input operation canceled.".into());
            } else if epoch != self.network_document.epoch
                || revision != self.network_document.revision
            {
                self.analysis.error =
                    Some("The network changed during input import; apply the inputs again.".into());
            } else {
                match result {
                    Err(error) => self.analysis.error = Some(error),
                    Ok(AuthoredInputsReply::Editor { links, facilities }) => {
                        self.analysis.link_inputs_json = links;
                        self.analysis.facility_inputs_json = facilities;
                        self.analysis.editing_inputs = true;
                    }
                    Ok(AuthoredInputsReply::Applied { links, facilities }) => {
                        let before = crate::app::NetworkSettings::capture(&self.mesh);
                        self.mesh.config.directed_link_assumptions = links;
                        self.mesh.config.facilities = facilities;
                        let after = crate::app::NetworkSettings::capture(&self.mesh);
                        self.push_command(crate::app::NetworkCommand::SettingsChanged {
                            before,
                            after,
                        });
                        self.cancel_analysis();
                        self.save_network();
                        self.analysis.editing_inputs = false;
                    }
                }
            }
        }
        let (Some(rx), Some(_)) = (self.analysis.rx.as_ref(), live) else {
            return;
        };
        let mut finished = false;
        while let Ok(message) = rx.try_recv() {
            match message {
                AnalysisMessage::Progress {
                    phase,
                    completed,
                    total,
                } => {
                    self.analysis.progress = Some((phase, completed, total));
                }
                AnalysisMessage::Done {
                    outcome,
                    names,
                    route_endpoints,
                    warnings,
                    duration_ms,
                    csv,
                    json,
                } => {
                    if let AnalysisOutcome::Builds(report) = outcome.as_ref()
                        && self.build_placement_stale(report)
                    {
                        self.analysis.error = Some(
                            "Placement rules, layers or terrain changed. Run Compare Builds again."
                                .into(),
                        );
                        finished = true;
                        break;
                    }
                    self.analysis.builds.selected = None;
                    self.analysis.route_focus = None;
                    self.analysis.outcome = Some(*outcome);
                    self.analysis.outcome_kind = self.analysis.running;
                    self.analysis.outcome_names = names;
                    self.analysis.outcome_route_endpoints = route_endpoints;
                    self.analysis.outcome_direction = self.analysis.pending_direction;
                    self.analysis.outcome_profile = self.analysis.pending_profile.take();
                    self.analysis.outcome_propagation = self.analysis.pending_propagation.take();
                    self.analysis.outcome_land_cover = self.analysis.pending_land_cover.take();
                    self.analysis.outcome_fingerprint = self.analysis.pending_fingerprint;
                    self.analysis.outcome_coverage_version = self.analysis.pending_coverage_version;
                    self.analysis.outcome_area = self.analysis.pending_area.take();
                    self.analysis.outcome_policy =
                        std::mem::take(&mut self.analysis.pending_policy);
                    self.analysis.outcome_duration_ms = duration_ms;
                    self.analysis.outcome_csv = csv;
                    self.analysis.outcome_json = json;
                    self.analysis.warnings = warnings;
                    self.analysis.error = None;
                    finished = true;
                }
                AnalysisMessage::Failed(error) => {
                    self.analysis.error = Some(error);
                    finished = true;
                }
            }
        }
        if finished {
            self.analysis.builds.pending_placement = None;
            self.analysis.rx = None;
            self.analysis.cancel = None;
            self.analysis.running = None;
            self.analysis.progress = None;
        }
    }
}

/// Per-run inputs for `run_analysis`, already translated from project node IDs to snapshot
/// indices where the analysis needs them.
struct RunParameters {
    prepared_check: Option<Result<AnalysisOutcome, AnalysisError>>,
    candidate_weights: CandidateWeights,
    route: Option<(NodeIx, NodeIx)>,
    direction: ServiceDirection,
    failed: Option<NodeIx>,
    objective: RouteObjective,
    disjoint_mode: DisjointMode,
    exact_contention: bool,
    articulation_only: bool,
    /// Project IDs the user selected to evaluate as candidate sites.
    candidate_ids: Vec<crate::graph::models::NodeId>,
}

type RunResult = Result<(AnalysisOutcome, Vec<AnalysisWarning>), AnalysisError>;

/// Backbone service before and after one node fails, plus the nodes stranded
/// purely by that failure.
fn failure_scenario(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    backbone: &[NodeIx],
    direction: ServiceDirection,
    failed: NodeIx,
) -> (
    crate::analysis::sweep::ServiceState,
    crate::analysis::sweep::ServiceState,
    Vec<NodeIx>,
) {
    let node_count = snapshot.nodes.len();
    let disabled: Vec<bool> = (0..node_count)
        .map(|i| !snapshot.nodes[i].enabled)
        .collect();
    let baseline = backbone_service_state(snapshot, policy, &disabled, backbone, direction);

    let mut excluded = disabled;
    excluded[usize::from(failed)] = true;
    let after = backbone_service_state(snapshot, policy, &excluded, backbone, direction);

    let stranded: Vec<NodeIx> = (0..node_count)
        .filter(|&i| i != usize::from(failed) && baseline.connected[i] && !after.connected[i])
        .map(|i| i as NodeIx)
        .collect();
    (baseline, after, stranded)
}

/// Runs one analysis to completion on the worker thread, passing `cancel` to the long-running
/// routines and sending `Progress` over `tx` where a sweep reports it. Returns the outcome plus
/// any warnings it raised itself; a failure to find a route is an `InvalidInput` error.
#[expect(
    clippy::too_many_arguments,
    reason = "Pass only the captured analysis inputs and worker channels across the UI boundary"
)]
fn run_analysis(
    kind: AnalysisKindUi,
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    parameters: RunParameters,
    grid: Option<&crate::analysis::population_weights::ServiceGrid>,
    facility_index: Option<FacilityIndex>,
    cancel: &CancellationToken,
    tx: &Sender<AnalysisMessage>,
    ctx: &egui::Context,
) -> RunResult {
    let coverage_index = grid.map(|grid| &grid.index);
    let population = grid.and_then(|grid| grid.population.as_ref());
    let failure_options = FailureOptions {
        backbone: Vec::new(),
        direction: parameters.direction,
    };

    let endpoints = || {
        parameters
            .route
            .ok_or_else(|| AnalysisError::InvalidInput("Missing route endpoints".into()))
    };
    let failed_node = || {
        parameters
            .failed
            .ok_or_else(|| AnalysisError::InvalidInput("Missing failure target".into()))
    };
    match kind {
        AnalysisKindUi::RadioCheck
        | AnalysisKindUi::ServiceArea
        | AnalysisKindUi::RouteCoverage
        | AnalysisKindUi::RepeaterConflicts
        | AnalysisKindUi::GroupOutage
        | AnalysisKindUi::CompareBuilds => {
            let outcome = parameters
                .prepared_check
                .ok_or_else(|| AnalysisError::InvalidInput("Missing analysis report".into()))??;
            Ok((outcome, Vec::new()))
        }
        AnalysisKindUi::BackboneConnectivity => {
            resolve_backbone(snapshot, &failure_options)?;
            let result = analyze_backbone_connectivity(snapshot, policy, None);
            Ok((
                AnalysisOutcome::Connectivity(Box::new(ConnectivityDisplay::prepare(result))),
                Vec::new(),
            ))
        }
        AnalysisKindUi::CriticalNodes => {
            resolve_backbone(snapshot, &failure_options)?;
            let result = analyze_articulation_points(snapshot, policy, false);
            Ok((AnalysisOutcome::Critical(Box::new(result)), Vec::new()))
        }
        AnalysisKindUi::NMinusOneSweep => {
            let scope = if parameters.articulation_only {
                SweepScope::ArticulationPointsOnly
            } else {
                SweepScope::AllNodes
            };
            // Repainting on every scenario would cost more than the scenario
            // does, so progress is throttled to roughly ten updates a second.
            let last_sent = std::sync::Mutex::new(Instant::now());
            let total = snapshot.nodes.len() as u64;
            let report = |completed: u64| {
                // This timestamp only throttles optional updates.
                let Ok(mut last) = last_sent.lock() else {
                    return;
                };
                if last.elapsed().as_millis() >= 100 {
                    *last = Instant::now();
                    let _ = tx.send(AnalysisMessage::Progress {
                        phase: "Failing nodes",
                        completed,
                        total: Some(total),
                    });
                    ctx.request_repaint();
                }
            };
            let result = n_minus_one_sweep(
                snapshot,
                policy,
                &failure_options,
                &scope,
                coverage_index,
                population,
                cancel,
                &report,
            )?;
            let warnings = result.warnings.clone();
            // Immutable view metadata is prepared on this existing worker;
            // rendering only indexes the requested, bounded page.
            let display = SweepDisplay::prepare(result);
            Ok((AnalysisOutcome::Sweep(Box::new(display)), warnings))
        }
        AnalysisKindUi::BestRoute | AnalysisKindUi::Throughput => {
            let (source, destination) = endpoints()?;
            let request = RouteRequest {
                source,
                destination,
                policy: policy.clone(),
                objective: parameters.objective,
                minimum_margin_db_tenths: None,
                avoid_nodes: Vec::new(),
                avoid_risk_groups: Vec::new(),
            };
            let route = find_best_route(snapshot, &request).ok_or_else(|| {
                AnalysisError::InvalidInput(
                    "No route exists between those nodes under the current link policy."
                        .to_string(),
                )
            })?;
            let weakest = analyze_weakest_link(snapshot, &route.edges);
            let throughput = estimate_route_throughput(
                snapshot,
                &route.edges,
                &ThroughputRequest {
                    model: ThroughputModel::InterferenceAware,
                    packet: PacketProfile::default(),
                    exact_contention: parameters.exact_contention,
                    ..ThroughputRequest::default()
                },
                cancel,
            );
            let warnings = throughput.warnings.clone();
            Ok((
                AnalysisOutcome::Route(Box::new(RouteOutcome {
                    route,
                    weakest,
                    throughput,
                })),
                warnings,
            ))
        }
        AnalysisKindUi::BestPaths => {
            let (source, destination) = endpoints()?;
            let request = RouteRequest {
                source,
                destination,
                policy: policy.clone(),
                objective: parameters.objective,
                minimum_margin_db_tenths: None,
                avoid_nodes: Vec::new(),
                avoid_risk_groups: Vec::new(),
            };
            let routes = find_best_routes_cancellable(snapshot, &request, 5, cancel);
            if routes.is_empty() {
                return Err(AnalysisError::InvalidInput(
                    "No route exists between those nodes under the current link policy."
                        .to_string(),
                ));
            }
            Ok((AnalysisOutcome::Routes(routes), Vec::new()))
        }
        AnalysisKindUi::IndependentRoutes => {
            let (source, destination) = endpoints()?;
            let request =
                IndependentRouteRequest::new(source, destination, parameters.disjoint_mode);
            let result = independent_routes(snapshot, policy, &request, cancel)?;
            let warnings = result.warnings.clone();
            Ok((AnalysisOutcome::Independent(Box::new(result)), warnings))
        }
        AnalysisKindUi::NodeFailure => {
            let failed = failed_node()?;
            let backbone = resolve_backbone(snapshot, &failure_options)?;
            let node_count = snapshot.nodes.len();
            let disabled: Vec<bool> = (0..node_count)
                .map(|i| !snapshot.nodes[i].enabled)
                .collect();
            let adjacency = mutual_neighbors(snapshot, policy);

            let baseline = backbone_service_state(
                snapshot,
                policy,
                &disabled,
                &backbone,
                parameters.direction,
            );
            let mut excluded = disabled.clone();
            excluded[usize::from(failed)] = true;
            let after = backbone_service_state(
                snapshot,
                policy,
                &excluded,
                &backbone,
                parameters.direction,
            );

            let newly_disconnected: Vec<NodeIx> = (0..node_count)
                .filter(|&i| {
                    i != usize::from(failed) && baseline.connected[i] && !after.connected[i]
                })
                .map(|i| i as NodeIx)
                .collect();
            let (components_before, _) = component_sizes_excluding(&adjacency, &disabled);
            let (components_after, largest_after) =
                component_sizes_excluding(&adjacency, &excluded);

            Ok((
                AnalysisOutcome::Failure(Box::new(FailureOutcome {
                    failed_node: failed,
                    newly_disconnected,
                    baseline_connected: baseline.connected_count,
                    surviving_connected: after.connected_count,
                    components_before,
                    components_after,
                    largest_component_after: largest_after,
                    backbone_remaining: backbone.iter().filter(|&&ix| ix != failed).count(),
                })),
                Vec::new(),
            ))
        }
        AnalysisKindUi::PopulationService | AnalysisKindUi::FacilityService => {
            let failed = failed_node()?;
            let backbone = resolve_backbone(snapshot, &failure_options)?;
            let (baseline, after, stranded) =
                failure_scenario(snapshot, policy, &backbone, parameters.direction, failed);

            let impact = crate::analysis::service::calculate_failure_impact(
                failed,
                stranded,
                &crate::analysis::service::ServiceInputs {
                    facilities: facility_index.as_ref(),
                    scenario: crate::analysis::service::ServiceScenario {
                        baseline_connected: &baseline.connected,
                        surviving_connected: &after.connected,
                    },
                    coverage_index,
                    population,
                    // One scenario, so the per-cell serving count is affordable.
                    include_redundancy: true,
                },
                cancel,
            )?;
            let warnings = impact.warnings.clone();
            Ok((AnalysisOutcome::Service(Box::new(impact)), warnings))
        }
        AnalysisKindUi::RankCandidates => {
            // Fails early, with the same message as the other analyses, when there is no backbone hub.
            resolve_backbone(snapshot, &failure_options)?;
            let result = crate::analysis::candidates::rank_candidates_with_options(
                snapshot,
                &parameters.candidate_ids,
                crate::analysis::candidates::CandidateInputs {
                    coverage: coverage_index,
                    population,
                    facilities: facility_index.as_ref(),
                },
                &crate::analysis::candidates::CandidateOptions {
                    policy: policy.clone(),
                    direction: parameters.direction,
                    route_pair: parameters.route,
                    weights: parameters.candidate_weights,
                },
                cancel,
            )?;
            let warnings = result
                .first()
                .map(|first| first.warnings.clone())
                .unwrap_or_default();
            Ok((AnalysisOutcome::Candidates(result), warnings))
        }
    }
}

/// Private channel and cache for analysis-only two-way coverage. A map
/// calculation (which streams partial chunks) never writes to this cache.
#[derive(Default)]
pub(super) struct ServiceRepair {
    generation: u64,
    pending: Option<RepairJob>,
    accepted: Option<RepairResult>,
    pub(super) status: String,
}

struct RepairJob {
    key: RepairKey,
    cancel: std::sync::Arc<std::sync::atomic::AtomicU64>,
    result: std::sync::mpsc::Receiver<Result<RepairResult, String>>,
}

impl Drop for RepairJob {
    fn drop(&mut self) {
        self.cancel
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }
}

struct RepairResult {
    key: RepairKey,
    source: crate::app::coverage_report::CoverageReportSource,
    cells: std::sync::Arc<Vec<crate::jobs::HexCell>>,
}

/// A boundary study ignores changes to vector styling and visibility recorded
/// in the document revision. Keep the same effective inputs for worker
/// acceptance and for the stale indicator after acceptance.
pub(super) struct AreaKey {
    route_index: Option<usize>,
    layer: crate::vector_layers::VectorOverlay,
    coverage: RepairKey,
    mode: crate::jobs::CoverageMode,
    population: usize,
    margin: i16,
    facilities: Option<std::sync::Arc<Vec<crate::analysis::facilities::Facility>>>,
}

impl RidgeCastApp {
    pub(super) fn study_changed(
        &self,
        kind: AnalysisKindUi,
        fingerprint: u64,
        area: Option<&AreaKey>,
        coverage: Option<(bool, u64)>,
        live: [u64; 4],
    ) -> bool {
        if self.service_source_changed(kind, coverage, live) {
            return true;
        }
        if !matches!(
            kind,
            AnalysisKindUi::ServiceArea | AnalysisKindUi::RouteCoverage
        ) {
            return fingerprint != self.analysis_fingerprint(live);
        }
        let Some(area) = area else {
            return true;
        };
        if area.margin != self.analysis.policy().minimum_margin_db_tenths
            || area.mode != self.coverage_settings.mode
            || !area.coverage.current(self)
        {
            return true;
        }
        if kind == AnalysisKindUi::RouteCoverage {
            return self.study_route().is_none_or(|(layer, index)| {
                area.layer.id != layer.id
                    || area.route_index != Some(index)
                    || area.layer.route_selection != layer.route_selection
                    || !area
                        .layer
                        .routes_v1
                        .as_ref()
                        .zip(layer.routes_v1.as_ref())
                        .is_some_and(|(old, now)| std::sync::Arc::ptr_eq(old, now))
            });
        }
        let same_inventory = match (&area.facilities, &self.mesh.config.facilities) {
            (None, None) => true,
            (Some(old), Some(now)) => std::sync::Arc::ptr_eq(old, now),
            _ => false,
        };
        !same_inventory
            || area.population != self.population_manager.data_revision()
            || self.selected_area_layer().is_none_or(|(_, layer)| {
                area.layer.id != layer.id
                    || !std::sync::Arc::ptr_eq(&area.layer.features, &layer.features)
            })
    }
}

/// Exclude selection, rendering and analysis profile changes. The worker
/// additionally binds all participant radios and cached rasters by digest.
#[derive(Clone)]
struct RepairKey {
    epoch: u64,
    map_version: u64,
    topology: u64,
    terrain_config: u64,
    frequency: f64,
    receiver: crate::graph::models::ResolvedNodeProfile,
    algorithm: crate::jobs::CoverageAlgorithm,
    radius: f64,
    range: f64,
    angle: f64,
    propagation: crate::engine::propagation::PropagationSettings,
    land: crate::engine::landcover::LandCoverConfig,
    noise: crate::engine::ambient_noise::AmbientNoiseConfig,
}

impl RepairKey {
    fn capture(app: &RidgeCastApp) -> Self {
        Self {
            epoch: app.network_document.epoch,
            map_version: app.coverage_run.active_coverage_version,
            topology: app.mesh.topology_revision(),
            terrain_config: app.terrain_manager.configuration_revision(),
            frequency: app.mesh.frequency_mhz,
            receiver: app.coverage_settings.test_node.resolve(None),
            algorithm: app.coverage_settings.algorithm,
            radius: app.coverage_settings.hex_resolution_m,
            range: app.coverage_settings.range_m,
            angle: app.coverage_settings.angular_resolution_deg,
            propagation: app.radio_settings.propagation_settings.clone(),
            land: app.land_cover_config.clone(),
            noise: app.mesh.config.ambient_noise.clone(),
        }
    }

    fn current(&self, app: &RidgeCastApp) -> bool {
        self.epoch == app.network_document.epoch
            && self.map_version == app.coverage_run.active_coverage_version
            && self.topology == app.mesh.topology_revision()
            && self.terrain_config == app.terrain_manager.configuration_revision()
            && self.frequency == app.mesh.frequency_mhz
            && self.algorithm == app.coverage_settings.algorithm
            && self.radius == app.coverage_settings.hex_resolution_m
            && self.range == app.coverage_settings.range_m
            && self.angle == app.coverage_settings.angular_resolution_deg
            && self.receiver == app.coverage_settings.test_node.resolve(None)
            && self.propagation == app.radio_settings.propagation_settings
            && self.land == app.land_cover_config
            && self.noise == app.mesh.config.ambient_noise
    }
}

impl RepairResult {
    fn current(&self, app: &RidgeCastApp, live: [u64; 4]) -> bool {
        self.key.current(app)
            && self
                .source
                .outcome
                .service
                .is_some_and(|receipt| receipt.live_data == Some(live))
    }
}

pub(crate) struct AnalysisSource<'a> {
    pub(crate) source: &'a crate::app::coverage_report::CoverageReportSource,
    pub(crate) cells: &'a std::sync::Arc<Vec<crate::jobs::HexCell>>,
    pub(crate) repaired: bool,
}

impl RidgeCastApp {
    #[cfg(test)]
    pub(super) fn queue_completed_repair(&mut self) {
        let job = self.analysis.repair.pending.as_mut().unwrap();
        let completed = job
            .result
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Ok(completed)).unwrap();
        job.result = rx;
    }

    pub(super) fn repairing_service(&self) -> bool {
        self.analysis.repair.pending.is_some()
    }

    // Absence is a source state too. The first repair supersedes a run
    // that could only report unavailable totals.
    pub(super) fn service_source_changed(
        &self,
        kind: AnalysisKindUi,
        captured: Option<(bool, u64)>,
        live: [u64; 4],
    ) -> bool {
        kind.needs_coverage()
            && self
                .service_input_at(live)
                .map(|input| (input.repaired, input.source.version))
                != captured
    }

    pub(super) fn repair_blocker(&self) -> Option<&'static str> {
        if self.repairing_service()
            || self.analysis.running.is_some()
            || self.coverage_run.is_calculating_coverage
            || self.link_run.is_calculating
            || self.performance.is_running()
            || self.local_data.workspace_restore_pending()
        {
            Some("Wait for the current calculation or project restore to finish.")
        } else if self.ready_service_data().is_none() {
            Some(super::readiness::CHECKING_CROPS)
        } else if !self.mesh.nodes().any(readiness::participant) {
            Some("Enable at least one radio to calculate two-way coverage.")
        } else {
            None
        }
    }

    pub(super) fn cancel_service_repair(&mut self) {
        let repair = &mut self.analysis.repair;
        if let Some(job) = repair.pending.take() {
            job.cancel
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            // The receiver can already hold a large completed grid.
            std::thread::spawn(move || drop(job));
            repair.status = "Canceled. Previous results kept.".into();
        }
    }

    pub(super) fn start_service_repair(&mut self, ctx: &egui::Context) {
        if self.repair_blocker().is_some() {
            return;
        }
        let key = RepairKey::capture(self);
        let mesh = self.mesh.analysis_source_snapshot();
        let repair = &mut self.analysis.repair;
        repair.generation = repair.generation.wrapping_add(1);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(repair.generation));
        let (tx, result) = std::sync::mpsc::channel();
        let config = &self.mesh.config;
        let run = crate::coverage_run::CoverageRun {
            shared_surface_context: Default::default(),
            nodes: Vec::new(),
            is_preview: false,
            target_nodes: None,
            policy: crate::coverage_run::CoverageRunPolicy::Recompute,
            test_node: key.receiver.clone(),
            mode: crate::jobs::CoverageMode::TwoWayCoverage,
            merge_mode: crate::jobs::CoverageMergeMode::MaxFadeMargin,
            algorithm: key.algorithm,
            frequency_mhz: key.frequency,
            snr_threshold: self.global_snr_threshold,
            best_unit_threshold: config.best_unit_threshold,
            snr_good: config.snr_color_good,
            snr_fair: config.snr_color_fair,
            snr_marginal: config.snr_color_marginal,
            smooth_coverage_colors: false,
            hex_resolution_m: key.radius,
            range_m: key.range,
            angular_resolution_deg: key.angle,
            visible_bounds: None,
            best_unit_palette: crate::coverage_run::BEST_UNIT_PALETTE.to_vec(),
            land_cover_config: key.land.clone(),
            propagation: key.propagation.clone(),
            ambient_noise: key.noise.clone(),
            terrain: self.terrain_manager.clone(),
            land_cover: self.land_cover_manager.clone(),
            cache: self.coverage_display.cache_mgr.clone(),
            gpu: None,
            use_gpu_acceleration: false,
            lidar_storage: Default::default(),
            cancel_flag: cancel.clone(),
            version: repair.generation,
            is_height_study: false,
            study_budget: None,
            on_budget_exceeded: None,
            on_missing_terrain: None,
        };
        repair.pending = Some(RepairJob {
            key: key.clone(),
            cancel,
            result,
        });
        repair.status = "Calculating two-way service coverage…".into();
        let context = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(solve_together(run, mesh, key));
            context.request_repaint();
        });
    }

    fn poll_service_repair(&mut self, live: [u64; 4]) {
        use std::sync::mpsc::TryRecvError;
        if self
            .analysis
            .repair
            .accepted
            .as_ref()
            .is_some_and(|held| !held.current(self, live))
        {
            let old = self.analysis.repair.accepted.take();
            std::thread::spawn(move || drop(old));
            self.analysis.repair.status =
                "Inputs changed. Solve together again for current service coverage.".into();
        }
        let Some(job) = self.analysis.repair.pending.as_ref() else {
            return;
        };
        if !job.key.current(self) {
            self.cancel_service_repair();
            self.analysis.repair.status = "Inputs changed. Obsolete coverage discarded.".into();
            return;
        }
        let reply = match job.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("Coverage worker stopped. Previous results kept.".into())
            }
        };
        self.analysis.repair.pending = None;
        match reply {
            Ok(result)
                if result.current(self, live)
                    && result.source.version == self.analysis.repair.generation =>
            {
                let missing = result.source.outcome.unavailable_paths;
                let mut status = format!(
                    "Solved {} radios together at {:.0} m cell radius. Re-run the analysis.",
                    result.source.nodes.len(),
                    result.source.grid_resolution_m
                );
                if missing > 0 {
                    status.push_str(&format!(" {missing} missing directions. Complete service totals unavailable. Check terrain for these sites."));
                }
                let old = self.analysis.repair.accepted.replace(result);
                std::thread::spawn(move || drop(old));
                self.analysis.repair.status = status;
            }
            Ok(stale) => {
                std::thread::spawn(move || drop(stale));
                self.analysis.repair.status =
                    "Coverage inputs changed. Solve together again.".into();
            }
            Err(reason) => self.analysis.repair.status = reason,
        }
    }

    /// Pair the cells with their own receipt, whether the source is the
    /// normal map or the analysis-only repair. Never mix generations.
    pub(super) fn service_input_at(&self, live: [u64; 4]) -> Option<AnalysisSource<'_>> {
        if let Some(held) = self
            .analysis
            .repair
            .accepted
            .as_ref()
            .filter(|r| r.current(self, live))
        {
            Some(AnalysisSource {
                source: &held.source,
                cells: &held.cells,
                repaired: true,
            })
        } else {
            self.service_coverage_at(live).map(|source| AnalysisSource {
                source,
                cells: &self.coverage_display.cache,
                repaired: false,
            })
        }
    }
}

fn solve_together(
    mut run: crate::coverage_run::CoverageRun,
    mesh: crate::graph::routing::MeshNetwork,
    key: RepairKey,
) -> Result<RepairResult, String> {
    let flag = run.cancel_flag.clone();
    let version = run.version;
    let current = || flag.load(std::sync::atomic::Ordering::Acquire) == version;
    for node in mesh.nodes().filter(|n| readiness::participant(n)) {
        if !current() {
            return Err("Canceled".into());
        }
        if run.nodes.len() == u16::MAX as usize {
            return Err("More than 65,535 radios. Reduce the active set before solving.".into());
        }
        let radio = mesh
            .resolve_node(node.id)
            .ok_or_else(|| format!("Cannot resolve radio {}.", node.id))?;
        run.nodes.push(radio);
    }
    drop(mesh);
    run.nodes.sort_by_key(|node| node.id);
    let mut source = crate::app::coverage_report::CoverageReportSource::from_run(&run, true, true);
    let (sender, receiver) = std::sync::mpsc::sync_channel(2);
    let worker = std::thread::spawn(move || run.run(sender, crate::jobs::Wake::noop()));
    let mut cells = Vec::new();
    let mut completed = None;
    for update in receiver {
        if !current() || update.version != version || update.is_preview {
            break;
        }
        if let Some(radius) = update.grid_resolution_m {
            source.grid_resolution_m = radius;
        }
        if let Err(error) = crate::analysis::evidence::check_storage(
            cells.len().saturating_add(update.hexes.len()),
            source.nodes.len(),
        ) {
            flag.fetch_add(1, std::sync::atomic::Ordering::Release);
            return Err(error.to_string());
        }
        cells.extend(update.hexes);
        if update.is_finished {
            completed = update.outcome;
            break;
        }
    }
    if worker.join().is_err() || !current() {
        return Err("Calculation interrupted. Previous results kept.".into());
    }
    source.outcome = completed
        .ok_or("Incomplete coverage. Check the terrain cache budget or reduce the range.")?;
    let receipt = source
        .outcome
        .service
        .ok_or("Could not verify all radio and terrain inputs. Check local data and retry.")?;
    if receipt.schema != 2
        || receipt.version != version
        || receipt.cells != cells.len()
        || cells.is_empty()
        || receipt.radius_m != source.grid_resolution_m
    {
        return Err("Coverage grid could not be verified. Previous results kept.".into());
    }
    Ok(RepairResult {
        key,
        source,
        cells: std::sync::Arc::new(cells),
    })
}
