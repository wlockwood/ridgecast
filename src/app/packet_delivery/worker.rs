//! Background Packet Delivery evaluation and progress events.

use super::reports::build_json_report;
use super::routes::PacketRoutes;
use super::{
    PacketDeliveryRunConfig, PacketDeliveryScope, PacketDeliveryUiResult, build_csv_report,
};
use crate::analysis::builder::{SnapshotOptions, build_snapshot_cancellable};
use crate::analysis::jobs::{AnalysisError, CancellationToken};
use crate::analysis::packet_delivery::routes::{
    PacketRouteGraph, RouteEndpoint, RouteFilter, circle_route_exits, point_route_exits,
};
use crate::analysis::packet_delivery::{
    DirectLinkObservation, HexelDeliveryOptions, IngressObservation, PacketOriginInput,
    PointRepeaterCandidate, RelayReachabilityResult, combine_point_direct,
    compute_node_reachability_with_terminal, evaluate_hexel_delivery, evaluate_point_repeaters,
    hop_probability,
};
use crate::analysis::snapshot::{LinkPolicy, ScenarioRevision};
use crate::coverage_run::{CoverageRun, CoverageRunPolicy};
use crate::engine::ambient_noise::AmbientNoiseConfig;
use crate::engine::landcover::{LandCoverConfig, LandCoverManager};
use crate::engine::link_budget::node_types_can_link;
use crate::engine::path_budget::{BudgetContext, ReferenceLevel, build_directional_budgets};
use crate::engine::population::PopulationManager;
use crate::engine::terrain::{TerrainManager, haversine_distance_m};
use crate::graph::models::{NodeId, NodeType, ResolvedNodeProfile};
use crate::graph::routing::MeshNetwork;
use crate::jobs::{CoverageAlgorithm, CoverageMergeMode, CoverageMode, CoverageUpdate, HexCell};
use crate::link_eval::evaluate_link_profile_with_settings_cancellable;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

pub(crate) enum PacketWorkerMessage {
    Progress {
        stage: String,
        completed: usize,
        total: usize,
    },
    Finished(Box<PacketDeliveryUiResult>),
    Failed(String),
    Canceled,
}

pub(super) struct WorkerInputs {
    pub(super) config: PacketDeliveryRunConfig,
    pub(super) mesh: MeshNetwork,
    pub(super) origin_resolved: ResolvedNodeProfile,
    pub(super) target_point_resolved: Option<ResolvedNodeProfile>,
    pub(super) coverage_test_receiver: ResolvedNodeProfile,
    pub(super) hex_resolution_m: f64,
    pub(super) coverage_range_m: f64,
    pub(super) snr_good: f64,
    pub(super) snr_fair: f64,
    pub(super) snr_marginal: f64,
    pub(super) smooth_coverage_colors: bool,
    pub(super) best_unit_palette: Vec<crate::coverage_run::Rgba>,
    pub(super) land_cover_config: LandCoverConfig,
    pub(super) ambient_noise: AmbientNoiseConfig,
    pub(super) terrain_manager: Arc<TerrainManager>,
    pub(super) land_cover_manager: Arc<LandCoverManager>,
    pub(super) population_manager: Arc<PopulationManager>,
    pub(super) cache_mgr: Arc<Mutex<crate::engine::coverage_cache::CoverageCache>>,
    pub(super) cancel: CancellationToken,
    pub(super) cov_cancel_flag: Arc<AtomicU64>,
    pub(super) generation: u64,
    pub(super) sender: mpsc::Sender<PacketWorkerMessage>,
    pub(super) wake: crate::jobs::Wake,
}

pub(super) fn run_packet_delivery_worker(mut inputs: WorkerInputs) {
    let started = std::time::Instant::now();
    let send_msg = |msg: PacketWorkerMessage| {
        let _ = inputs.sender.send(msg);
        inputs.wake.notify();
    };
    let terrain_revision = inputs.config.terrain_revision;
    let live_terrain = &inputs.terrain_manager;
    let frozen_terrain = live_terrain.fork_for_site_scan();
    if !terrain_revision.is_multiple_of(2)
        || live_terrain.configuration_revision() != terrain_revision
    {
        send_msg(PacketWorkerMessage::Failed(
            "Terrain settings changed before the run could start. Run Packet Delivery again."
                .into(),
        ));
        return;
    }
    inputs.terrain_manager = Arc::new(frozen_terrain);
    let land_cover = inputs.land_cover_manager.fork_for_site_scan().filter(|_| {
        inputs
            .land_cover_manager
            .worldcover_configuration_revision()
            == inputs.config.worldcover_revision
    });
    let Some(land_cover) = land_cover else {
        send_msg(PacketWorkerMessage::Failed(
            "Land cover settings changed before the run could start. Run Packet Delivery again."
                .into(),
        ));
        return;
    };
    inputs.land_cover_manager = Arc::new(land_cover);
    inputs.population_manager = Arc::new(inputs.population_manager.fork_for_site_scan());
    if inputs.population_manager.source_identity() != inputs.config.population_identity {
        send_msg(PacketWorkerMessage::Failed(
            "Population data sources changed before the run could start. Run Packet Delivery again."
                .into(),
        ));
        return;
    }

    let options = SnapshotOptions {
        revision: ScenarioRevision(inputs.config.topology_revision),
        include_disabled: false,
        include_hidden: true,
        include_markers: false,
        success_model: inputs.config.prob_model,
        ..SnapshotOptions::default()
    };

    let (snapshot, snap_warnings) =
        match build_snapshot_cancellable(&inputs.mesh, &options, &inputs.cancel) {
            Ok(snap) => snap,
            Err(AnalysisError::Canceled) => {
                send_msg(PacketWorkerMessage::Canceled);
                return;
            }
            Err(err) => {
                send_msg(PacketWorkerMessage::Failed(err.to_string()));
                return;
            }
        };

    if inputs.cancel.is_canceled() {
        send_msg(PacketWorkerMessage::Canceled);
        return;
    }

    let policy = LinkPolicy {
        minimum_margin_db_tenths: (inputs.config.minimum_margin_db * 10.0)
            .round()
            .clamp(i16::MIN as f32, i16::MAX as f32) as i16,
        minimum_success_ppm: (inputs.config.minimum_success_prob * 1_000_000.0).round() as u32,
        minimum_phy_rate_bps: 0,
        require_enabled_radios: true,
    };

    let mut warnings = Vec::new();
    for w in snap_warnings {
        match w {
            crate::analysis::warnings::AnalysisWarning::NodesTruncated { dropped, limit } => {
                warnings.push(format!(
                    "Network truncated for snapshot: dropped {dropped} nodes beyond the {limit}-node limit."
                ));
            }
            crate::analysis::warnings::AnalysisWarning::DanglingLinksDropped { count } => {
                warnings.push(format!("Dropped {count} dangling link(s) from snapshot."));
            }
            crate::analysis::warnings::AnalysisWarning::DuplicateLinksCollapsed { count } => {
                warnings.push(format!(
                    "Collapsed {count} duplicate link(s) to their strongest margin."
                ));
            }
            _ => {}
        }
    }

    let mut node_types: HashMap<NodeId, NodeType> = HashMap::new();
    let mut node_names: HashMap<NodeId, String> = HashMap::new();
    for node in snapshot.nodes.iter() {
        if let Some(raw) = inputs.mesh.get_node(node.project_id) {
            node_types.insert(node.project_id, raw.node_type.clone());
        } else {
            node_types.insert(
                node.project_id,
                if node.is_backbone {
                    NodeType::Repeater
                } else {
                    NodeType::User
                },
            );
        }
        node_names.insert(node.project_id, node.display_name.clone());
    }

    let origin_resolved = inputs.origin_resolved.clone();
    let origin_node_id = match &inputs.config.origin {
        PacketOriginInput::ExistingNode { node_id, .. } => Some(*node_id),
        PacketOriginInput::VirtualMapPoint { .. } => None,
    };

    // Stage 1: Evaluate ingress from origin to candidate nodes.
    let total_stage1 = snapshot.nodes.len();
    let mut ingress = Vec::with_capacity(total_stage1);
    let cancel_cb = || inputs.cancel.is_canceled();

    if let Some(origin_id) = origin_node_id {
        let origin_ix = snapshot
            .nodes
            .iter()
            .position(|n| n.project_id == origin_id)
            .map(|i| i as u16);
        for node in snapshot.nodes.iter() {
            let n_type = node_types
                .get(&node.project_id)
                .cloned()
                .unwrap_or(NodeType::User);
            if Some(node.ix) == origin_ix {
                ingress.push(IngressObservation {
                    node_ix: node.ix,
                    node_id: node.project_id,
                    display_name: node.display_name.clone(),
                    node_type: n_type,
                    can_relay: true,
                    is_origin_node: true,
                    margin_db: None,
                    distance_m: 0.0,
                    policy_accepted: true,
                    rejection_reason: None,
                    ingress_prob: 1.0,
                });
                continue;
            }
            let raw_target = inputs.mesh.get_node(node.project_id);
            let dist_m = raw_target.map_or(0.0, |n| {
                haversine_distance_m(origin_resolved.lat, origin_resolved.lon, n.lat, n.lon)
            });
            let edge_opt = origin_ix
                .and_then(|o_ix| snapshot.find_edge(o_ix, node.ix))
                .map(|e_ix| &snapshot.edges[e_ix as usize]);
            match edge_opt {
                Some(edge) if policy.accepts(edge) => {
                    ingress.push(IngressObservation {
                        node_ix: node.ix,
                        node_id: node.project_id,
                        display_name: node.display_name.clone(),
                        node_type: n_type.clone(),
                        can_relay: n_type == NodeType::Repeater,
                        is_origin_node: false,
                        margin_db: Some(edge.rx_margin_db),
                        distance_m: dist_m,
                        policy_accepted: true,
                        rejection_reason: None,
                        ingress_prob: edge.success_probability.clamp(0.0, 1.0),
                    });
                }
                Some(edge) => {
                    ingress.push(IngressObservation {
                        node_ix: node.ix,
                        node_id: node.project_id,
                        display_name: node.display_name.clone(),
                        node_type: n_type.clone(),
                        can_relay: n_type == NodeType::Repeater,
                        is_origin_node: false,
                        margin_db: Some(edge.rx_margin_db),
                        distance_m: dist_m,
                        policy_accepted: false,
                        rejection_reason: Some("Below link policy threshold".to_string()),
                        ingress_prob: 0.0,
                    });
                }
                None => {}
            }
        }
    } else {
        for (idx, node) in snapshot.nodes.iter().enumerate() {
            if inputs.cancel.is_canceled() {
                send_msg(PacketWorkerMessage::Canceled);
                return;
            }
            send_msg(PacketWorkerMessage::Progress {
                stage: format!(
                    "Stage 1/3: Origin ingress link {}/{}...",
                    idx + 1,
                    total_stage1
                ),
                completed: idx + 1,
                total: total_stage1.max(1),
            });
            let Some(rx_resolved) = inputs.mesh.resolve_node(node.project_id) else {
                continue;
            };
            let dist_m = haversine_distance_m(
                origin_resolved.lat,
                origin_resolved.lon,
                rx_resolved.lat,
                rx_resolved.lon,
            );
            let can_link = node_types_can_link(&origin_resolved, &rx_resolved);
            let n_type = rx_resolved.node_type.clone();
            if !can_link {
                continue;
            }
            let (margin_opt, reason_opt) =
                evaluate_directional_margin(&origin_resolved, &rx_resolved, &inputs, &cancel_cb);
            if inputs.cancel.is_canceled() {
                send_msg(PacketWorkerMessage::Canceled);
                return;
            }
            let mut prob = margin_opt
                .map(|m| {
                    hop_probability(
                        inputs.config.prob_model,
                        m as f32,
                        inputs.config.minimum_margin_db,
                    )
                })
                .unwrap_or(0.0);
            let accepted = prob >= inputs.config.minimum_success_prob && prob > 0.0;
            if !accepted {
                prob = 0.0;
            }
            ingress.push(IngressObservation {
                node_ix: node.ix,
                node_id: node.project_id,
                display_name: node.display_name.clone(),
                node_type: n_type.clone(),
                can_relay: n_type == NodeType::Repeater,
                is_origin_node: false,
                margin_db: margin_opt.map(|m| m as f32),
                distance_m: dist_m,
                policy_accepted: accepted,
                rejection_reason: reason_opt.or_else(|| {
                    (!accepted).then(|| "Below margin/probability threshold".to_string())
                }),
                ingress_prob: prob,
            });
        }
    }

    // Stage 2: Exact relay graph reachability
    send_msg(PacketWorkerMessage::Progress {
        stage: "Stage 2/3: Solving relay graph reachability...".to_string(),
        completed: 1,
        total: 3,
    });
    let reachability = match compute_node_reachability_with_terminal(
        &snapshot,
        &policy,
        &node_types,
        origin_node_id,
        inputs.config.target_node_id,
        &ingress,
        &inputs.cancel,
    ) {
        Ok(res) => res,
        Err(AnalysisError::Canceled) => {
            send_msg(PacketWorkerMessage::Canceled);
            return;
        }
        Err(err) => {
            send_msg(PacketWorkerMessage::Failed(err.to_string()));
            return;
        }
    };
    if !reachability.exact_graph {
        warnings.push(
            "One or more dense subgraphs exceeded the exact factoring budget, so their delivery chances were estimated by simulating 100,000 deliveries. Rows marked * are typically within 0.3 percentage points of the true value."
                .to_string(),
        );
    }

    // Stage 3: Evaluate scope target
    let mut point_outcome = None;
    let mut hex_summary = None;
    let hex_options = HexelDeliveryOptions {
        prob_model: inputs.config.prob_model,
        minimum_margin_db: inputs.config.minimum_margin_db,
        minimum_success_prob: inputs.config.minimum_success_prob,
        circle: inputs.config.circle,
    };

    match inputs.config.scope {
        PacketDeliveryScope::SingleTargetPoint => {
            let Some(target_rx) = inputs.target_point_resolved.clone() else {
                send_msg(PacketWorkerMessage::Failed(
                    "The target point is no longer available. Choose it again and rerun Packet Delivery.".into(),
                ));
                return;
            };

            let relay_list =
                point_repeaters(&reachability, origin_node_id, inputs.config.target_node_id);

            let total = relay_list.len().max(1);
            let mut repeater_links = Vec::with_capacity(relay_list.len());
            for (idx, (rep_id, rep_prob)) in relay_list.into_iter().enumerate() {
                if inputs.cancel.is_canceled() {
                    send_msg(PacketWorkerMessage::Canceled);
                    return;
                }
                send_msg(PacketWorkerMessage::Progress {
                    stage: format!(
                        "Stage 3/3: Evaluating repeater link {}/{} to target...",
                        idx + 1,
                        total
                    ),
                    completed: idx + 1,
                    total,
                });
                let Some(rep_resolved) = inputs.mesh.resolve_node(rep_id) else {
                    continue;
                };
                let dist_m = haversine_distance_m(
                    rep_resolved.lat,
                    rep_resolved.lon,
                    target_rx.lat,
                    target_rx.lon,
                );
                let (margin_opt, reason_opt) =
                    evaluate_directional_margin(&rep_resolved, &target_rx, &inputs, &cancel_cb);
                let accepted = margin_opt
                    .map(|m| (m as f32) >= inputs.config.minimum_margin_db)
                    .unwrap_or(false);
                repeater_links.push(PointRepeaterCandidate {
                    node_id: rep_id,
                    display_name: rep_resolved.name.clone(),
                    repeater_rx_prob: rep_prob,
                    tx_margin_db: margin_opt.map(|m| m as f32),
                    distance_m: dist_m,
                    accepted,
                    rejection_reason: reason_opt,
                });
            }

            let direct_link = if inputs.config.include_direct_path {
                if inputs.cancel.is_canceled() {
                    send_msg(PacketWorkerMessage::Canceled);
                    return;
                }
                let dist_m = haversine_distance_m(
                    origin_resolved.lat,
                    origin_resolved.lon,
                    target_rx.lat,
                    target_rx.lon,
                );
                let (margin_opt, reason_opt) =
                    evaluate_directional_margin(&origin_resolved, &target_rx, &inputs, &cancel_cb);
                let accepted = margin_opt
                    .map(|m| (m as f32) >= inputs.config.minimum_margin_db)
                    .unwrap_or(false);
                Some(DirectLinkObservation {
                    margin_db: margin_opt,
                    distance_m: dist_m,
                    accepted,
                    rejection_reason: reason_opt,
                })
            } else {
                None
            };

            point_outcome = Some(evaluate_point_repeaters(
                &repeater_links,
                inputs.config.prob_model,
                inputs.config.minimum_margin_db,
                inputs.config.minimum_success_prob,
                origin_node_id,
                direct_link,
            ));
        }
        PacketDeliveryScope::NetworkWide | PacketDeliveryScope::TargetCircle => {
            // Collect enabled Repeaters that have positive reachability probability.
            let active_nodes: Vec<ResolvedNodeProfile> = reachability
                .repeater_probs
                .keys()
                .filter_map(|id| inputs.mesh.resolve_node(*id))
                .filter(|n| n.node_type == NodeType::Repeater || Some(n.id) == origin_node_id)
                .filter(|n| {
                    inputs.config.circle.is_none_or(|(lat, lon, radius)| {
                        haversine_distance_m(n.lat, n.lon, lat, lon)
                            <= radius + n.coverage_range_m.unwrap_or(inputs.coverage_range_m)
                    })
                })
                .collect();

            if active_nodes.is_empty() {
                warnings.push(
                    "No reachable transmitters can cover the requested area under the current settings."
                        .to_string(),
                );
            }

            let (raw_hexes, actual_res_m) = if active_nodes.is_empty() {
                (Vec::new(), inputs.hex_resolution_m)
            } else {
                let (cov_tx, cov_rx) = mpsc::sync_channel::<CoverageUpdate>(32);
                let run = CoverageRun {
                    shared_surface_context: Default::default(),
                    nodes: active_nodes,
                    is_preview: false,
                    target_nodes: None,
                    // Skips the decoded-terrain budget stop: with no `on_budget_exceeded` callback
                    // a stopped run would end as an unexplained disconnect, and this window has
                    // no confirmation prompt. Revisit if large networks exhaust the cache budget.
                    policy: CoverageRunPolicy::BudgetConfirmed,
                    test_node: inputs.coverage_test_receiver.clone(),
                    mode: CoverageMode::TxCoverage,
                    merge_mode: CoverageMergeMode::BestUnit,
                    algorithm: CoverageAlgorithm::VertexGrid,
                    frequency_mhz: inputs.config.frequency_mhz,
                    snr_threshold: f64::from(inputs.config.minimum_margin_db),
                    best_unit_threshold: f64::from(inputs.config.minimum_margin_db),
                    snr_good: inputs.snr_good,
                    snr_fair: inputs.snr_fair,
                    snr_marginal: inputs.snr_marginal,
                    smooth_coverage_colors: inputs.smooth_coverage_colors,
                    hex_resolution_m: inputs.hex_resolution_m,
                    range_m: inputs.coverage_range_m,
                    angular_resolution_deg: 1.0,
                    visible_bounds: None,
                    best_unit_palette: inputs.best_unit_palette.clone(),
                    land_cover_config: inputs.land_cover_config.clone(),
                    propagation: inputs.config.propagation.clone(),
                    ambient_noise: inputs.ambient_noise.clone(),
                    terrain: inputs.terrain_manager.clone(),
                    land_cover: inputs.land_cover_manager.clone(),
                    cache: inputs.cache_mgr.clone(),
                    gpu: None,
                    use_gpu_acceleration: false,
                    lidar_storage: Arc::new(Mutex::new(None)),
                    cancel_flag: inputs.cov_cancel_flag.clone(),
                    version: inputs.generation,
                    is_height_study: true,
                    study_budget: None,
                    on_budget_exceeded: None,
                    on_missing_terrain: None,
                };

                std::thread::spawn(move || {
                    run.run_packet_delivery(cov_tx);
                });

                let mut final_hexes = Vec::new();
                let mut final_res_m = inputs.hex_resolution_m;
                loop {
                    if inputs.cancel.is_canceled() {
                        inputs.cov_cancel_flag.store(0, Ordering::Relaxed);
                        send_msg(PacketWorkerMessage::Canceled);
                        return;
                    }
                    match cov_rx.recv_timeout(std::time::Duration::from_millis(80)) {
                        Ok(update) => {
                            if update.total_units > 0 {
                                send_msg(PacketWorkerMessage::Progress {
                                    stage: format!(
                                        "Stage 3/3: Preparing repeater coverage ({}/{})...",
                                        update.processed_units, update.total_units
                                    ),
                                    completed: update.processed_units,
                                    total: update.total_units,
                                });
                            }
                            if let Some(res) = update.grid_resolution_m {
                                final_res_m = res;
                            }
                            accumulate_coverage_hexes(&mut final_hexes, update.hexes);
                            if update.is_finished {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            send_msg(PacketWorkerMessage::Failed(
                                "Repeater coverage stopped before returning results.".into(),
                            ));
                            return;
                        }
                    }
                }
                (final_hexes, final_res_m)
            };

            if inputs.cancel.is_canceled() {
                send_msg(PacketWorkerMessage::Canceled);
                return;
            }

            let summary = match evaluate_hexel_delivery(
                &raw_hexes,
                actual_res_m,
                &reachability,
                &node_names,
                &hex_options,
                &inputs.cancel,
            ) {
                Ok(s) => s,
                Err(AnalysisError::Canceled) => {
                    send_msg(PacketWorkerMessage::Canceled);
                    return;
                }
                Err(err) => {
                    send_msg(PacketWorkerMessage::Failed(err.to_string()));
                    return;
                }
            };
            if summary.bands.unavailable_offline > 0 {
                warnings.push(format!(
                    "{} hexel(s) had unavailable RF estimates and were excluded from probability averages.",
                    summary.bands.unavailable_offline
                ));
            }
            hex_summary = Some(summary);
        }
    }

    let routes = if inputs.config.scope == PacketDeliveryScope::NetworkWide {
        None
    } else {
        send_msg(PacketWorkerMessage::Progress {
            stage: "Ranking end-to-end delivery routes…".to_string(),
            completed: 3,
            total: 3,
        });
        let mut build_routes = || {
            let exits = if let (Some(point), Some((lat, lon, _))) =
                (&point_outcome, &inputs.config.target_point)
            {
                point_route_exits(point, (*lat, *lon), origin_node_id)
            } else if let Some(summary) = &hex_summary {
                circle_route_exits(summary, &hex_options, origin_node_id, &inputs.cancel)?
            } else {
                Vec::new()
            };
            let graph = Arc::new(PacketRouteGraph::new(
                &snapshot,
                &policy,
                &reachability,
                inputs.config.target_node_id,
                &ingress,
                &exits,
                &inputs.cancel,
            )?);
            if let Some(point) = &mut point_outcome {
                let (via_repeaters, exact) = graph.point_repeater_probability(&inputs.cancel)?;
                point.prob_via_repeaters = via_repeaters;
                point.combined_prob = combine_point_direct(via_repeaters, point.direct_prob);
                point.exact_point_reachability = exact;
                if !exact {
                    warnings.push(
                        "Target delivery exceeded the exact solver budget, so the combined and repeater-only chances were estimated by simulation (typically within 0.3 percentage points)."
                            .into(),
                    );
                }
            }
            let all = graph.routes(RouteFilter::default(), &inputs.cancel)?;
            let (mut entries, mut exits) = graph.rank_endpoints(&inputs.cancel)?;
            // Break equal-probability ties in both panes with the same displayed route.
            if let Some(path) = all.paths.first() {
                prefer_route_endpoint(&mut entries, path.repeaters.first());
                prefer_route_endpoint(&mut exits, path.repeaters.last());
            }
            Ok(PacketRoutes {
                graph,
                entries,
                exits,
                all,
            })
        };
        match build_routes() {
            Ok(routes) => Some(routes),
            Err(AnalysisError::Canceled) => {
                send_msg(PacketWorkerMessage::Canceled);
                return;
            }
            Err(err) => {
                send_msg(PacketWorkerMessage::Failed(err.to_string()));
                return;
            }
        }
    };

    let duration_ms = started.elapsed().as_millis() as u64;
    let csv_report = Arc::new(build_csv_report(
        &reachability,
        point_outcome.as_ref(),
        hex_summary.as_ref(),
    ));
    let json_report = Arc::new(build_json_report(
        &inputs,
        &reachability,
        point_outcome.as_ref(),
        hex_summary.as_ref(),
        &warnings,
        duration_ms,
    ));

    send_msg(PacketWorkerMessage::Finished(Box::new(
        PacketDeliveryUiResult {
            config: inputs.config,
            ingress,
            reachability,
            point_outcome,
            hex_summary,
            routes,
            warnings,
            duration_ms,
            csv_report,
            json_report,
        },
    )));
}

/// Coverage runs stream their cells in chunks and then send an empty finishing
/// update, so every update's cells must be appended. Replacing the buffer would
/// keep only the last chunk, or nothing at all after the finishing update.
pub(super) fn accumulate_coverage_hexes(collected: &mut Vec<HexCell>, mut chunk: Vec<HexCell>) {
    collected.append(&mut chunk);
}

fn prefer_route_endpoint(rows: &mut [RouteEndpoint], id: Option<&NodeId>) {
    if let Some(index) = rows.iter().position(|row| Some(&row.node_id) == id)
        && (rows[0].delivery_probability - rows[index].delivery_probability).abs()
            <= rows[0].delivery_probability * 32.0 * f64::EPSILON
    {
        rows[..=index].rotate_right(1);
    }
}

pub(super) fn point_repeaters(
    reachability: &RelayReachabilityResult,
    origin: Option<NodeId>,
    target: Option<NodeId>,
) -> Vec<(NodeId, f32)> {
    // The origin's single hop is evaluated exclusively by Include direct path.
    let mut repeaters: Vec<_> = reachability
        .node_rows
        .iter()
        .filter_map(|row| {
            let id = row.node_id;
            (row.can_relay
                && row.best_hop_count.is_some()
                && Some(id) != origin
                && Some(id) != target)
                .then_some((id, row.total_rx_prob))
        })
        .collect();
    repeaters.sort_unstable_by_key(|&(id, _)| id);
    repeaters
}

fn evaluate_directional_margin(
    tx: &ResolvedNodeProfile,
    rx: &ResolvedNodeProfile,
    inputs: &WorkerInputs,
    cancel_cb: &dyn Fn() -> bool,
) -> (Option<f64>, Option<String>) {
    let Some(eval) = evaluate_link_profile_with_settings_cancellable(
        tx,
        rx,
        inputs.config.frequency_mhz,
        &inputs.terrain_manager,
        &inputs.land_cover_manager,
        &inputs.land_cover_config,
        &inputs.config.propagation,
        cancel_cb,
    ) else {
        return (None, Some("RF profile unavailable".to_string()));
    };

    let endpoints = [tx.clone(), rx.clone()];
    let context = BudgetContext {
        land_cover: &inputs.land_cover_manager,
        population: Some(&inputs.population_manager),
        ambient_noise: &inputs.ambient_noise,
        reference: ReferenceLevel::NoiseFloor,
        canceled: cancel_cb,
    };
    let budgets = build_directional_budgets(&eval, &endpoints, context);
    match &budgets[0] {
        Ok(dir) => (Some(dir.budget.fade_margin_db), None),
        Err(err) => (None, Some(err.clone())),
    }
}

use super::reports::Study;
use super::simulation::{
    FileJob, MAX_TRIALS, ProjectRun, ReplayJob, SimulationState, TrialView, run_prepared,
    run_prepared_trials,
};

pub(super) fn save_study(
    path: &std::path::Path,
    cancel: &CancellationToken,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<(), String> {
    use ridgecast_engine::shared_config::{publish_atomic_write, stage_atomic_write};
    cancel.check().map_err(|_| "Export canceled.")?;
    let staged = stage_atomic_write(path, write).map_err(|e| e.to_string())?;
    cancel.check().map_err(|_| "Export canceled.")?;
    publish_atomic_write(path, staged).map_err(|e| e.to_string())
}

impl SimulationState {
    pub fn launch(&mut self, ctx: &egui::Context, input: ProjectRun) {
        let total = input.draft.trials.clamp(1, MAX_TRIALS);
        let progress = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let worker_progress = progress.clone();
        self.spawn_study(ctx, false, move |token| {
            crate::engine::download_tracker::with_cached_downloads_only(|| {
                input.run_trials_with_progress(token, &mut |trial| {
                    worker_progress.store(trial, Ordering::Relaxed)
                })
            })
        });
        self.trial_progress = Some((total, progress));
    }

    pub fn launch_live(&mut self, ctx: &egui::Context, input: ProjectRun) {
        let seed = input.draft.seed;
        let trace_rows = input.draft.limits.trace_rows;
        self.spawn_live(ctx, seed, trace_rows, move |token| {
            crate::engine::download_tracker::with_cached_downloads_only(|| input.prepare(token))?
                .pop()
                .ok_or_else(|| "No prepared network to watch.".to_owned())
        });
    }

    pub fn watch_trial(&mut self, ctx: &egui::Context, study: &Study, seed: u64) {
        let Some(local) = &study.local else { return };
        let Some(case) = local.cases.get(self.cursor.variant).cloned() else {
            return;
        };
        let trace_rows = local.trace_rows;
        if case.project.draft.alternative.is_some() {
            self.spawn_study(ctx, false, move |token| {
                run_prepared(vec![case], seed, trace_rows, token)
            });
        } else {
            self.spawn_live(ctx, seed, trace_rows, move |_| Ok(case));
        }
        self.remember_trial_view();
    }

    pub fn inspect_trial(&mut self, ctx: &egui::Context, study: &Study, seed: u64, receiver: u64) {
        let Some(case) = study
            .local
            .as_ref()
            .and_then(|local| local.cases.get(self.cursor.variant))
            .cloned()
        else {
            return;
        };
        self.spawn_study(ctx, false, move |token| {
            let report = case.inspect(seed, receiver, token)?;
            let mut study = Study::capture(vec![case], seed, 8192, vec![report], token)?;
            study.runs[0].collision_receiver = Some(receiver);
            Ok(study)
        });
        self.status = "Finding collision events for this receiver…".into();
        self.remember_trial_view();
    }

    fn remember_trial_view(&mut self) {
        if self.cancel.is_some() {
            self.pending_trial_view = self.visible.clone().map(|study| TrialView {
                study,
                variant: self.cursor.variant,
                receiver: self.trial_receiver,
            });
        }
    }

    fn spawn_live(
        &mut self,
        ctx: &egui::Context,
        seed: u64,
        trace_rows: u32,
        prepare: impl FnOnce(&CancellationToken) -> Result<Arc<super::simulation::PreparedCase>, String>
        + Send
        + 'static,
    ) {
        let (tx, rx) = mpsc::sync_channel(1);
        let repaint = ctx.clone();
        self.spawn_study(ctx, true, move |token| {
            let case = prepare(token)?;
            let report = case.watch(seed, trace_rows, token, &mut |batch| {
                tx.send((case.clone(), batch))
                    .map_err(|_| ridgecast_engine::simulation::SimError::Canceled)?;
                repaint.request_repaint();
                Ok(())
            })?;
            drop(tx);
            Study::capture(vec![case], seed, trace_rows, vec![report], token)
        });
        if self.cancel.is_some() {
            self.live = Some(super::simulation::live::Watch::new(rx));
        }
    }

    pub fn rerun(&mut self, ctx: &egui::Context, study: &Study) {
        let Some(local) = &study.local else { return };
        let cases = local.cases.clone();
        let seed = study.seed;
        let trace_rows = local.trace_rows;
        let count = study.trials.len() as u8;
        self.spawn_study(ctx, false, move |token| {
            if count == 0 {
                run_prepared(cases, seed, trace_rows, token)
            } else {
                run_prepared_trials(cases, seed, trace_rows, count, token)
            }
        });
    }

    fn spawn_study(
        &mut self,
        ctx: &egui::Context,
        live: bool,
        work: impl FnOnce(&CancellationToken) -> Result<Study, String> + Send + 'static,
    ) {
        let (generation, token) = self.begin();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let ctx = ctx.clone();
        let job = move || {
            let result = work(&token);
            if !token.is_canceled() && tx.send((generation, result)).is_ok() {
                ctx.request_repaint();
            }
        };
        if live {
            // Pausing can block the producer's bounded channel indefinitely.
            // Leave the shared analysis pool available for other jobs.
            if let Err(error) = std::thread::Builder::new()
                .name("traffic-live".into())
                .spawn(job)
            {
                self.finish(
                    generation,
                    Err(format!("Could not start live simulation. {error}")),
                );
            }
        } else {
            rayon::spawn(job);
        }
    }

    pub fn replay_message(&mut self, ctx: &egui::Context, study: &Study) {
        let variant = self.cursor.variant;
        let message = self.cursor.packet;
        let Some(case) = study
            .local
            .as_ref()
            .and_then(|local| local.cases.get(variant))
            .cloned()
        else {
            return;
        };
        self.stop_replay();
        let cancel = CancellationToken::new();
        let (tx, rx) = mpsc::channel();
        self.replay_job = Some(ReplayJob {
            cancel: cancel.clone(),
            rx,
        });
        let seed = study.seed;
        let ctx = ctx.clone();
        rayon::spawn(move || {
            let result = case
                .run(seed, 8192, Some(message as u64 + 1), &cancel)
                .map(|report| super::reports::Replay::capture(variant, message, report));
            if !cancel.is_canceled() && tx.send(result).is_ok() {
                ctx.request_repaint();
            }
        });
    }

    pub fn file_dialog(&mut self, ctx: &egui::Context, export: Option<Arc<Study>>) {
        let (tx, rx) = mpsc::channel();
        let cancel = CancellationToken::new();
        self.file = Some(FileJob {
            rx,
            cancel: cancel.clone(),
        });
        self.status = if export.is_some() {
            "Exporting traffic study…"
        } else {
            "Opening traffic study…"
        }
        .into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = (|| {
                let dialog = rfd::FileDialog::new().add_filter("Traffic study", &["json"]);
                if let Some(study) = export {
                    let path = dialog
                        .set_file_name("traffic-study-experimental.json")
                        .save_file()
                        .ok_or("Export canceled.")?;
                    cancel.check().map_err(|_| "Export canceled.")?;
                    let bytes = serde_json::to_vec(&*study).map_err(|e| e.to_string())?;
                    save_study(&path, &cancel, |file| {
                        use std::io::Write;
                        for chunk in bytes.chunks(16384) {
                            if cancel.is_canceled() {
                                return Err(std::io::Error::other("Export canceled."));
                            }
                            file.write_all(chunk)?;
                        }
                        Ok(())
                    })?;
                    Ok(None)
                } else {
                    let path = dialog.pick_file().ok_or("Open canceled.")?;
                    cancel.check().map_err(|_| "Open canceled.")?;
                    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
                    Study::read(file, &cancel).map(Some)
                }
            })();
            if !cancel.is_canceled() && tx.send(result).is_ok() {
                ctx.request_repaint();
            }
        });
    }
}
