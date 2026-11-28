//! Packet Delivery Probability workbench and asynchronous worker.
//!
//! Lets the user originate a packet at any map point (with configurable radio parameters) or an
//! existing node and estimate end-to-end delivery across three scopes:
//! - Network-Wide Map: combined RX probability at every covered hexel within existing repeater range
//! - Two-Point Single Target Point: combined RX probability at a point (plus optional direct path)
//! - Two-Point Target Circle: combined RX probability and statistics across all hexels inside a circle

use crate::analysis::builder::{
    SnapshotOptions, SuccessProbabilityModel, build_snapshot_cancellable,
};
use crate::analysis::jobs::{AnalysisError, CancellationToken};
use crate::analysis::packet_delivery::routes::{
    PacketRoute, PacketRouteGraph, PacketRouteList, ROUTE_LIMIT, RouteEndpoint, RouteFilter,
    circle_route_exits, point_route_exits,
};
use crate::analysis::packet_delivery::{
    DirectLinkObservation, HexelDeliveryOptions, HexelDeliverySummary, IngressObservation,
    PacketOriginInput, PointDeliveryOutcome, PointRepeaterCandidate, RelayReachabilityResult,
    combine_point_direct, compute_node_reachability_with_terminal,
    effective_circle_hex_resolution_at, evaluate_hexel_delivery, evaluate_point_repeaters,
    hop_probability,
};
use crate::analysis::snapshot::{LinkPolicy, ScenarioRevision};
use crate::app::RidgeCastApp;
use crate::app::coverage_mesh::CoverageMeshSlot;
use crate::app::coverage_workspace::default_test_node;
use crate::app::ui::analysis_panel::analysis_result_page;
use crate::app::ui::coordinates::parse_dialog_coordinates;
use crate::app::ui::tool_guides::{self, ToolGuide};
use crate::app::ui::{drag_value, slider, window_layout};
use crate::coverage_run::{CoverageRun, CoverageRunPolicy};
use crate::engine::ambient_noise::AmbientNoiseConfig;
use crate::engine::landcover::{LandCoverConfig, LandCoverManager};
use crate::engine::link_budget::node_types_can_link;
use crate::engine::path_budget::{BudgetContext, ReferenceLevel, build_directional_budgets};
use crate::engine::population::PopulationManager;
use crate::engine::propagation::PropagationSettings;
use crate::engine::terrain::{TerrainManager, haversine_distance_m};
use crate::graph::models::{
    NodeId, NodeProfile, NodeType, POCKET_NODE_SYSTEM_ID, ResolvedNodeProfile, ShortnameSettings,
    generate_shortname,
};
use crate::graph::routing::MeshNetwork;
use crate::jobs::{CoverageAlgorithm, CoverageMergeMode, CoverageMode, CoverageUpdate, HexCell};
use crate::link_eval::evaluate_link_profile_with_settings_cancellable;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};

/// Scope of stage-3 delivery evaluation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PacketDeliveryScope {
    #[default]
    NetworkWide,
    SingleTargetPoint,
    TargetCircle,
}

impl PacketDeliveryScope {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::NetworkWide => "Network-Wide Map",
            Self::SingleTargetPoint => "Two-Point: Single Point",
            Self::TargetCircle => "Two-Point: Target Circle",
        }
    }

    pub(crate) fn tooltip(self) -> &'static str {
        match self {
            Self::NetworkWide => {
                "Map the chance that packets from the origin arrive via reachable repeaters."
            }
            Self::SingleTargetPoint => {
                "Estimate the chance that packets reach one location or node. You can include a direct path."
            }
            Self::TargetCircle => {
                "Estimate delivery across a circle you choose. Includes areas the packet cannot reach."
            }
        }
    }
}

/// Whether an endpoint (Origin or Single Target Point) is an arbitrary map point or an existing node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum EndpointMode {
    #[default]
    VirtualMapPoint,
    ExistingNode,
}

/// Interactive map-picking or circle-drawing state driven from the map pane.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum PacketMapInteraction {
    #[default]
    None,
    PickOrigin,
    PickTargetPoint,
    DrawTargetCircle {
        center: Option<(f64, f64)>,
        dragging: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PacketResultTab {
    #[default]
    Summary,
    Routes,
    IngressAndNodes,
    Repeaters,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PasteTarget {
    Origin,
    TargetPoint,
    CircleCenter,
}

type ClipboardPasteMessage = (PasteTarget, Result<(f64, f64), String>);

/// Frozen configuration used by a run (and retained with results for staleness checks & JSON export).
#[derive(Clone, Debug)]
pub(crate) struct PacketDeliveryRunConfig {
    pub(crate) scope: PacketDeliveryScope,
    pub(crate) topology_revision: u64,
    terrain: Weak<TerrainManager>,
    terrain_revision: u64,
    worldcover_revision: u64,
    population_identity: [u8; 32],
    pub(crate) propagation: PropagationSettings,
    pub(crate) frequency_mhz: f64,
    pub(crate) minimum_margin_db: f32,
    pub(crate) minimum_success_prob: f32,
    pub(crate) prob_model: SuccessProbabilityModel,
    pub(crate) origin: PacketOriginInput,
    pub(crate) origin_coords: (f64, f64),
    pub(crate) origin_tx_power_dbm: f64,
    pub(crate) origin_gain_dbi: f64,
    pub(crate) origin_height_agl_m: f64,
    pub(crate) target_point: Option<(f64, f64, String)>,
    pub(crate) target_node_id: Option<NodeId>,
    pub(crate) circle: Option<(f64, f64, f64)>,
    pub(crate) include_direct_path: bool,
    pub(crate) coverage_range_m: f64,
    pub(crate) land_cover: LandCoverConfig,
    pub(crate) ambient_noise: AmbientNoiseConfig,
    pub(crate) used_coverage_test_radio: bool,
    captured_test_node: NodeProfile,
    virtual_origin_radio: Option<NodeProfile>,
    custom_target_radio: Option<NodeProfile>,
    requested_grid_radius_m: Option<f64>,
}

#[derive(Clone, Copy)]
pub(crate) struct PacketDeliveryContext<'a> {
    mesh: &'a MeshNetwork,
    terrain: &'a Arc<TerrainManager>,
    worldcover_revision: u64,
    population_identity: [u8; 32],
    propagation: &'a PropagationSettings,
    coverage_range_m: f64,
    land_cover: &'a LandCoverConfig,
    test_node: &'a NodeProfile,
}

/// Complete computed outcome stored for UI presentation and hover tooltip breakdown.
pub(crate) struct PacketDeliveryUiResult {
    pub(crate) config: PacketDeliveryRunConfig,
    pub(crate) ingress: Vec<IngressObservation>,
    pub(crate) reachability: RelayReachabilityResult,
    pub(crate) point_outcome: Option<PointDeliveryOutcome>,
    pub(crate) hex_summary: Option<HexelDeliverySummary>,
    routes: Option<PacketRoutes>,
    pub(crate) warnings: Vec<String>,
    pub(crate) duration_ms: u64,
    pub(crate) csv_report: Arc<String>,
    pub(crate) json_report: Arc<String>,
}

struct PacketRoutes {
    graph: Arc<PacketRouteGraph>,
    entries: Vec<RouteEndpoint>,
    exits: Vec<RouteEndpoint>,
    all: PacketRouteList,
}

#[derive(Default)]
struct RouteSelection {
    filter: RouteFilter,
    index: usize,
    filtered: Option<PacketRouteList>,
    search: Option<RouteSearch>,
    error: bool,
}

struct RouteSearch {
    cancel: CancellationToken,
    rx: mpsc::Receiver<Result<PacketRouteList, AnalysisError>>,
}

impl Drop for RouteSearch {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl RouteSelection {
    fn set_filter(&mut self, filter: RouteFilter, routes: &PacketRoutes, ctx: &egui::Context) {
        *self = Self {
            filter,
            ..Self::default()
        };
        if filter == RouteFilter::default() || !routes.all.limited {
            return;
        }
        let graph = Arc::clone(&routes.graph);
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let wake = crate::app::repaint_wake(ctx);
        match std::thread::Builder::new()
            .name("packet-route-filter".into())
            .spawn(move || {
                let _ = tx.send(graph.routes(filter, &worker_cancel));
                wake.notify();
            }) {
            Ok(_) => self.search = Some(RouteSearch { cancel, rx }),
            Err(_) => self.error = true,
        }
    }

    fn poll(&mut self, previous: &PacketRoutes) {
        let Some(search) = &self.search else { return };
        match search.rx.try_recv() {
            Ok(Ok(routes)) => {
                self.index = self
                    .selected(previous)
                    .and_then(|selected| {
                        routes
                            .paths
                            .iter()
                            .position(|path| path.repeaters == selected.repeaters)
                    })
                    .unwrap_or(0);
                self.filtered = Some(routes);
            }
            Err(mpsc::TryRecvError::Empty) => return,
            _ => self.error = true,
        }
        self.search = None;
    }

    fn list<'a>(&'a self, routes: &'a PacketRoutes) -> &'a PacketRouteList {
        self.filtered.as_ref().unwrap_or(&routes.all)
    }

    fn matching<'a>(
        &'a self,
        routes: &'a PacketRoutes,
    ) -> impl Iterator<Item = &'a Arc<PacketRoute>> {
        self.list(routes)
            .paths
            .iter()
            .filter(|path| path.matches(self.filter))
    }

    fn direct<'a>(&self, routes: &'a PacketRoutes) -> Option<&'a Arc<PacketRoute>> {
        (self.filter == RouteFilter::default())
            .then_some(routes.all.direct.as_ref())
            .flatten()
    }

    fn selected<'a>(&'a self, routes: &'a PacketRoutes) -> Option<&'a Arc<PacketRoute>> {
        self.matching(routes)
            .chain(self.direct(routes))
            .nth(self.index)
    }
}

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

struct WorkerInputs {
    config: PacketDeliveryRunConfig,
    mesh: MeshNetwork,
    origin_resolved: ResolvedNodeProfile,
    target_point_resolved: Option<ResolvedNodeProfile>,
    coverage_test_receiver: ResolvedNodeProfile,
    hex_resolution_m: f64,
    coverage_range_m: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marginal: f64,
    smooth_coverage_colors: bool,
    best_unit_palette: Vec<crate::coverage_run::Rgba>,
    land_cover_config: LandCoverConfig,
    ambient_noise: AmbientNoiseConfig,
    terrain_manager: Arc<TerrainManager>,
    land_cover_manager: Arc<LandCoverManager>,
    population_manager: Arc<PopulationManager>,
    cache_mgr: Arc<Mutex<crate::engine::coverage_cache::CoverageCache>>,
    cancel: CancellationToken,
    cov_cancel_flag: Arc<AtomicU64>,
    generation: u64,
    sender: mpsc::Sender<PacketWorkerMessage>,
    wake: crate::jobs::Wake,
}

pub(crate) struct PacketDeliveryState {
    pub(crate) open: bool,
    prefill_pending: bool,
    pub(crate) scope: PacketDeliveryScope,

    // Origin inputs
    pub(crate) origin_mode: EndpointMode,
    pub(crate) origin_node_id: Option<NodeId>,
    pub(crate) origin_lat_input: String,
    pub(crate) origin_lon_input: String,
    pub(crate) origin_radio: NodeProfile,

    // Single target inputs
    pub(crate) target_mode: EndpointMode,
    pub(crate) target_node_id: Option<NodeId>,
    pub(crate) target_lat_input: String,
    pub(crate) target_lon_input: String,
    pub(crate) include_direct_path: bool,

    // Target circle inputs
    pub(crate) circle_center_lat_input: String,
    pub(crate) circle_center_lon_input: String,
    pub(crate) circle_radius_m: f64,

    // Virtual target RX radio (used for Single Target Map Point and Target Circle)
    pub(crate) use_coverage_test_radio_for_target: bool,
    pub(crate) target_radio: NodeProfile,

    // Coverage grid & link reliability policy
    pub(crate) hex_resolution_m: f64,
    pub(crate) minimum_margin_db: f32,
    pub(crate) minimum_success_percent: f32,
    maximum_success_percent: f32,
    pub(crate) logistic_midpoint_db: f32,
    pub(crate) logistic_steepness: f32,

    // Map interaction & overlay
    pub(crate) map_interaction: PacketMapInteraction,
    show_overlay: bool,
    show_route: bool,
    pub(crate) overlay_mesh: CoverageMeshSlot,
    route_selection: RouteSelection,

    // Execution state
    pub(crate) running: bool,
    pub(crate) status: String,
    pub(crate) progress: Option<(usize, usize)>,
    pub(crate) generation: u64,
    pub(crate) cancel: Option<CancellationToken>,
    pub(crate) cov_cancel_flag: Arc<AtomicU64>,
    pub(crate) rx: Option<mpsc::Receiver<PacketWorkerMessage>>,
    pub(crate) last_result: Option<Arc<PacketDeliveryUiResult>>,

    // Asynchronous clipboard helpers
    pub(crate) clipboard_status: String,
    clipboard_copy_rx: Option<mpsc::Receiver<Result<(), String>>>,
    clipboard_paste_rx: Option<mpsc::Receiver<ClipboardPasteMessage>>,

    pub(crate) result_tab: PacketResultTab,
    pub(crate) error: Option<String>,
}

impl Default for PacketDeliveryState {
    fn default() -> Self {
        let mut origin_radio = default_test_node();
        origin_radio.id = 0;
        origin_radio.name = "Virtual Origin".to_string();
        origin_radio.node_type = NodeType::User;

        let mut target_radio = default_test_node();
        target_radio.id = 0;
        target_radio.name = "Virtual Target".to_string();
        target_radio.node_type = NodeType::User;

        Self {
            open: false,
            prefill_pending: true,
            scope: PacketDeliveryScope::NetworkWide,
            origin_mode: EndpointMode::VirtualMapPoint,
            origin_node_id: None,
            origin_lat_input: String::new(),
            origin_lon_input: String::new(),
            origin_radio,
            target_mode: EndpointMode::VirtualMapPoint,
            target_node_id: None,
            target_lat_input: String::new(),
            target_lon_input: String::new(),
            include_direct_path: true,
            circle_center_lat_input: String::new(),
            circle_center_lon_input: String::new(),
            circle_radius_m: 2000.0,
            use_coverage_test_radio_for_target: true,
            target_radio,
            hex_resolution_m: 50.0,
            minimum_margin_db: 0.0,
            minimum_success_percent: 0.0,
            maximum_success_percent: 99.0,
            logistic_midpoint_db: 3.0,
            logistic_steepness: 1.0,
            map_interaction: PacketMapInteraction::None,
            show_overlay: false,
            show_route: true,
            overlay_mesh: CoverageMeshSlot::default(),
            route_selection: RouteSelection::default(),
            running: false,
            status: "Choose an origin and run Packet Delivery to estimate reception probability."
                .to_string(),
            progress: None,
            generation: 0,
            cancel: None,
            cov_cancel_flag: Arc::new(AtomicU64::new(0)),
            rx: None,
            last_result: None,
            clipboard_status: String::new(),
            clipboard_copy_rx: None,
            clipboard_paste_rx: None,
            result_tab: PacketResultTab::Summary,
            error: None,
        }
    }
}

impl PacketDeliveryState {
    fn active_map_interaction(&self) -> PacketMapInteraction {
        let active = self.open
            && match self.map_interaction {
                PacketMapInteraction::None => false,
                PacketMapInteraction::PickOrigin => {
                    self.origin_mode == EndpointMode::VirtualMapPoint
                }
                PacketMapInteraction::PickTargetPoint => {
                    self.scope == PacketDeliveryScope::SingleTargetPoint
                        && self.target_mode == EndpointMode::VirtualMapPoint
                }
                PacketMapInteraction::DrawTargetCircle { .. } => {
                    self.scope == PacketDeliveryScope::TargetCircle
                }
            };
        if active {
            self.map_interaction
        } else {
            PacketMapInteraction::None
        }
    }

    fn accepts_paste(&self, target: PasteTarget) -> bool {
        self.open
            && match target {
                PasteTarget::Origin => self.origin_mode == EndpointMode::VirtualMapPoint,
                PasteTarget::TargetPoint => {
                    self.scope == PacketDeliveryScope::SingleTargetPoint
                        && self.target_mode == EndpointMode::VirtualMapPoint
                }
                PasteTarget::CircleCenter => self.scope == PacketDeliveryScope::TargetCircle,
            }
    }

    fn probability_model(&self) -> SuccessProbabilityModel {
        SuccessProbabilityModel::FadeMarginLogisticWithCeiling {
            midpoint_db: self.logistic_midpoint_db,
            steepness: self.logistic_steepness.max(0.05),
            ceiling: self.maximum_success_percent / 100.0,
        }
    }

    fn minimum_success_probability(&self) -> f32 {
        (self.minimum_success_percent / 100.0).clamp(0.0, 1.0)
    }

    fn virtual_origin_radio(&self) -> Option<&NodeProfile> {
        (self.origin_mode == EndpointMode::VirtualMapPoint).then_some(&self.origin_radio)
    }

    fn uses_virtual_target(&self) -> bool {
        self.scope != PacketDeliveryScope::SingleTargetPoint
            || self.target_mode == EndpointMode::VirtualMapPoint
    }

    fn uses_coverage_test_radio(&self) -> bool {
        self.uses_virtual_target() && self.use_coverage_test_radio_for_target
    }

    fn custom_target_radio(&self) -> Option<&NodeProfile> {
        (self.uses_virtual_target() && !self.use_coverage_test_radio_for_target)
            .then_some(&self.target_radio)
    }

    fn requested_grid_radius_m(&self) -> Option<f64> {
        (self.scope != PacketDeliveryScope::SingleTargetPoint).then_some(self.hex_resolution_m)
    }

    pub(crate) fn set_origin_point(&mut self, lat: f64, lon: f64) {
        self.origin_mode = EndpointMode::VirtualMapPoint;
        self.origin_lat_input = format!("{lat:.6}");
        self.origin_lon_input = format!("{lon:.6}");
        self.error = None;
    }

    pub(crate) fn set_origin_node(&mut self, node_id: NodeId) {
        self.origin_mode = EndpointMode::ExistingNode;
        self.origin_node_id = Some(node_id);
        self.error = None;
    }

    pub(crate) fn set_target_point(&mut self, lat: f64, lon: f64) {
        self.target_mode = EndpointMode::VirtualMapPoint;
        self.target_lat_input = format!("{lat:.6}");
        self.target_lon_input = format!("{lon:.6}");
        self.error = None;
    }

    pub(crate) fn set_circle_center(&mut self, lat: f64, lon: f64) {
        self.circle_center_lat_input = format!("{lat:.6}");
        self.circle_center_lon_input = format!("{lon:.6}");
        self.error = None;
    }

    pub(crate) fn set_circle(&mut self, lat: f64, lon: f64, radius_m: f64) {
        self.set_circle_center(lat, lon);
        self.circle_radius_m = radius_m.clamp(50.0, 200_000.0);
        self.error = None;
    }

    pub(crate) fn parsed_origin_point(&self) -> Result<(f64, f64), String> {
        parse_coord_pair_inputs(&self.origin_lat_input, &self.origin_lon_input)
    }

    pub(crate) fn parsed_target_point(&self) -> Result<(f64, f64), String> {
        parse_coord_pair_inputs(&self.target_lat_input, &self.target_lon_input)
    }

    pub(crate) fn parsed_circle(&self) -> Result<(f64, f64, f64), String> {
        let (lat, lon) =
            parse_coord_pair_inputs(&self.circle_center_lat_input, &self.circle_center_lon_input)?;
        if !self.circle_radius_m.is_finite() || self.circle_radius_m <= 0.0 {
            return Err("Target circle radius must be positive.".to_string());
        }
        Ok((lat, lon, self.circle_radius_m))
    }

    pub(crate) fn display_origin_coords(&self, mesh: &MeshNetwork) -> Option<(f64, f64)> {
        match self.origin_mode {
            EndpointMode::VirtualMapPoint => self.parsed_origin_point().ok(),
            EndpointMode::ExistingNode => self
                .origin_node_id
                .and_then(|id| mesh.get_node(id))
                .map(|node| (node.lat, node.lon)),
        }
    }

    pub(crate) fn display_target_coords(&self, mesh: &MeshNetwork) -> Option<(f64, f64)> {
        if self.scope != PacketDeliveryScope::SingleTargetPoint {
            return None;
        }
        match self.target_mode {
            EndpointMode::VirtualMapPoint => self.parsed_target_point().ok(),
            EndpointMode::ExistingNode => self
                .target_node_id
                .and_then(|id| mesh.get_node(id))
                .map(|node| (node.lat, node.lon)),
        }
    }

    pub(crate) fn display_circle(&self) -> Option<(f64, f64, f64)> {
        if self.scope != PacketDeliveryScope::TargetCircle {
            return None;
        }
        self.parsed_circle().ok()
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.rx.take() else {
            return;
        };
        // Workers wake the UI on updates. The delayed wake also detects a worker that
        // exits without sending a terminal update.
        for _ in 0..64 {
            match rx.try_recv() {
                Ok(PacketWorkerMessage::Progress {
                    stage,
                    completed,
                    total,
                }) => {
                    self.status = stage;
                    self.progress = Some((completed, total));
                }
                Ok(PacketWorkerMessage::Finished(result)) => {
                    self.publish_result(*result);
                    return;
                }
                Ok(PacketWorkerMessage::Failed(err)) => {
                    self.fail_run(err);
                    return;
                }
                Ok(PacketWorkerMessage::Canceled) => {
                    self.cancel_run();
                    return;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.fail_run(
                        "The Packet Delivery worker stopped before returning results.".into(),
                    );
                    return;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.rx = Some(rx);
                    ctx.request_repaint_after(std::time::Duration::from_millis(250));
                    return;
                }
            }
        }
        self.rx = Some(rx);
        ctx.request_repaint();
    }

    fn fail_run(&mut self, error: String) {
        self.cancel_run();
        self.status = format!("Failed: {error}");
        self.error = Some(error);
    }

    fn cancel_run(&mut self) {
        if let Some(token) = self.cancel.take() {
            token.cancel();
        }
        self.cov_cancel_flag.store(0, Ordering::Relaxed);
        if std::mem::take(&mut self.running) {
            self.status = "Canceled.".to_string();
        }
        self.progress = None;
        self.rx = None;
    }

    pub(crate) fn hide_probability_overlay(&mut self) {
        self.show_overlay = false;
        self.overlay_mesh.reset();
    }

    pub(super) fn close_window(&mut self) {
        self.open = false;
        self.map_interaction = PacketMapInteraction::None;
        self.hide_probability_overlay();
    }

    fn clear_test_points(&mut self) {
        self.cancel_run();
        self.prefill_pending = false;
        self.origin_lat_input.clear();
        self.origin_lon_input.clear();
        self.origin_node_id = None;
        self.target_lat_input.clear();
        self.target_lon_input.clear();
        self.target_node_id = None;
        self.circle_center_lat_input.clear();
        self.circle_center_lon_input.clear();
        self.map_interaction = PacketMapInteraction::None;
        self.hide_probability_overlay();
        self.replace_result(None);
        self.route_selection = RouteSelection::default();
        self.result_tab = PacketResultTab::Summary;
        self.clipboard_paste_rx = None;
        self.clipboard_copy_rx = None;
        self.clipboard_status.clear();
        self.error = None;
        self.status = "Test points cleared. Choose an origin to run Packet Delivery.".to_string();
    }

    pub(super) fn reset_for_document(&mut self) {
        self.clear_test_points();
        self.close_window();
        self.prefill_pending = true;
        self.status.clear();
    }

    fn replace_result(&mut self, result: Option<Arc<PacketDeliveryUiResult>>) {
        if let Some(previous) = std::mem::replace(&mut self.last_result, result) {
            rayon::spawn(move || drop(previous));
        }
    }

    fn publish_result(&mut self, result: PacketDeliveryUiResult) {
        self.running = false;
        self.progress = None;
        self.cancel = None;
        self.error = None;
        self.hide_probability_overlay();
        let duration_ms = result.duration_ms;
        self.status = if let Some(hex) = &result.hex_summary {
            let area = if result.config.scope == PacketDeliveryScope::TargetCircle {
                "circle"
            } else {
                "covered cells"
            };
            format!(
                "Done in {duration_ms} ms. {} reached hexels ({:.1}% mean across {area}).",
                hex.reached_hexes,
                hex.mean_prob_all * 100.0,
            )
        } else if let Some(point) = &result.point_outcome {
            format!(
                "Done in {duration_ms} ms. Combined RX chance {:.1}%.",
                point.combined_prob * 100.0
            )
        } else {
            format!("Done in {duration_ms} ms.")
        };
        self.route_selection = RouteSelection::default();
        if self
            .last_result
            .as_ref()
            .is_none_or(|last| last.config.scope != result.config.scope)
            || (result.routes.is_none() && self.result_tab == PacketResultTab::Routes)
        {
            self.result_tab = PacketResultTab::Summary;
        }
        self.replace_result(Some(Arc::new(result)));
    }

    pub(crate) fn current_result(
        &self,
        context: PacketDeliveryContext<'_>,
    ) -> Option<&Arc<PacketDeliveryUiResult>> {
        let result = self.last_result.as_ref()?;
        (self.open && !self.running && self.matches_result(result, context)).then_some(result)
    }

    fn available_overlay(&self, context: PacketDeliveryContext<'_>) -> Option<&Arc<Vec<HexCell>>> {
        let summary = self.current_result(context)?.hex_summary.as_ref()?;
        (!summary.overlay_cells.is_empty()).then_some(&summary.overlay_cells)
    }

    pub(crate) fn active_overlay(
        &self,
        context: PacketDeliveryContext<'_>,
    ) -> Option<&Arc<Vec<HexCell>>> {
        self.show_overlay
            .then(|| self.available_overlay(context))
            .flatten()
    }

    pub(crate) fn displayed_route(
        &self,
        context: PacketDeliveryContext<'_>,
    ) -> Option<Arc<PacketRoute>> {
        if !self.show_route {
            return None;
        }
        let routes = self.current_result(context)?.routes.as_ref()?;
        self.route_selection.selected(routes).cloned()
    }

    fn matches_result(
        &self,
        result: &PacketDeliveryUiResult,
        context: PacketDeliveryContext<'_>,
    ) -> bool {
        let config = &result.config;
        let mesh = context.mesh;
        if config.scope != self.scope
            || config.topology_revision != mesh.topology_revision()
            || !std::ptr::eq(config.terrain.as_ptr(), Arc::as_ptr(context.terrain))
            || config.terrain_revision != context.terrain.configuration_revision()
            || config.worldcover_revision != context.worldcover_revision
            || config.population_identity != context.population_identity
            || config.frequency_mhz != mesh.frequency_mhz
            || config.minimum_margin_db != self.minimum_margin_db
            || config.minimum_success_prob != self.minimum_success_probability()
            || config.prob_model != self.probability_model()
            || config.virtual_origin_radio.as_ref() != self.virtual_origin_radio()
            || config.custom_target_radio.as_ref() != self.custom_target_radio()
            || config.used_coverage_test_radio != self.uses_coverage_test_radio()
            || (config.used_coverage_test_radio && &config.captured_test_node != context.test_node)
            || config.requested_grid_radius_m != self.requested_grid_radius_m()
            || &config.propagation != context.propagation
            || &config.land_cover != context.land_cover
            || config.ambient_noise != mesh.config.ambient_noise
            || (config.requested_grid_radius_m.is_some()
                && config.coverage_range_m != context.coverage_range_m)
        {
            return false;
        }
        let origin_node = (self.origin_mode == EndpointMode::ExistingNode)
            .then_some(self.origin_node_id)
            .flatten();
        let target_node = (self.scope == PacketDeliveryScope::SingleTargetPoint
            && self.target_mode == EndpointMode::ExistingNode)
            .then_some(self.target_node_id)
            .flatten();
        let analyzed_origin = match result.config.origin {
            PacketOriginInput::ExistingNode { node_id, .. } => Some(node_id),
            PacketOriginInput::VirtualMapPoint { .. } => None,
        };
        origin_node == analyzed_origin
            && target_node == result.config.target_node_id
            && Some(result.config.origin_coords) == self.display_origin_coords(mesh)
            && result
                .config
                .target_point
                .as_ref()
                .map(|&(lat, lon, _)| (lat, lon))
                == self.display_target_coords(mesh)
            && result.config.circle == self.display_circle()
            && (self.scope != PacketDeliveryScope::SingleTargetPoint
                || self.include_direct_path == result.config.include_direct_path)
    }
}

fn parse_coord_pair_inputs(lat: &str, lon: &str) -> Result<(f64, f64), String> {
    parse_dialog_coordinates(lat, lon)
}

impl RidgeCastApp {
    pub(crate) fn packet_delivery_context(&self) -> PacketDeliveryContext<'_> {
        PacketDeliveryContext {
            mesh: &self.mesh,
            terrain: &self.terrain_manager,
            worldcover_revision: self.land_cover_manager.worldcover_configuration_revision(),
            population_identity: self.population_manager.source_identity(),
            propagation: &self.propagation_settings,
            coverage_range_m: self.coverage_range_m,
            land_cover: &self.land_cover_config,
            test_node: &self.test_node,
        }
    }

    pub(crate) fn open_packet_delivery_window(&mut self) {
        self.packet_delivery.open = true;
        if !std::mem::take(&mut self.packet_delivery.prefill_pending) {
            return;
        }
        // Prefill empty coordinates gently from visible map center or selected node for quick start.
        if self.packet_delivery.origin_lat_input.trim().is_empty()
            && self.packet_delivery.origin_lon_input.trim().is_empty()
        {
            if let Some(selected_id) = self
                .selected_node_recency
                .last()
                .copied()
                .filter(|id| self.mesh.get_node(*id).is_some())
            {
                self.packet_delivery.origin_node_id = Some(selected_id);
                if let Some(node) = self.mesh.get_node(selected_id) {
                    self.packet_delivery.origin_lat_input = format!("{:.6}", node.lat);
                    self.packet_delivery.origin_lon_input = format!("{:.6}", node.lon);
                }
            } else if let Some((w, s, e, n)) = self.visible_bounds {
                self.packet_delivery.origin_lat_input = format!("{:.6}", (s + n) * 0.5);
                self.packet_delivery.origin_lon_input = format!("{:.6}", (w + e) * 0.5);
            }
        }
        if self.packet_delivery.origin_node_id.is_none() {
            self.packet_delivery.origin_node_id = self
                .mesh
                .nodes()
                .find(|node| node.enabled && !node.hidden && node.node_type != NodeType::Marker)
                .map(|node| node.id);
        }
        if self.packet_delivery.target_node_id.is_none() {
            self.packet_delivery.target_node_id = self
                .mesh
                .nodes()
                .filter(|node| node.enabled && !node.hidden && node.node_type != NodeType::Marker)
                .nth(1)
                .or_else(|| {
                    self.mesh.nodes().find(|node| {
                        node.enabled && !node.hidden && node.node_type != NodeType::Marker
                    })
                })
                .map(|node| node.id);
        }
    }

    pub(crate) fn poll_packet_delivery(&mut self, ctx: &egui::Context) {
        if let Some(routes) = self
            .packet_delivery
            .last_result
            .as_ref()
            .and_then(|result| result.routes.as_ref())
        {
            self.packet_delivery.route_selection.poll(routes);
        }
        if let Some(rx) = &self.packet_delivery.clipboard_copy_rx
            && let Ok(res) = rx.try_recv()
        {
            self.packet_delivery.clipboard_copy_rx = None;
            self.packet_delivery.clipboard_status = match res {
                Ok(()) => "Copied report to clipboard.".to_string(),
                Err(err) => err,
            };
        }

        if let Some(rx) = &self.packet_delivery.clipboard_paste_rx
            && let Ok((target, res)) = rx.try_recv()
        {
            self.packet_delivery.clipboard_paste_rx = None;
            if self.packet_delivery.accepts_paste(target) {
                match res {
                    Ok((lat, lon)) => {
                        match target {
                            PasteTarget::Origin => self.packet_delivery.set_origin_point(lat, lon),
                            PasteTarget::TargetPoint => {
                                self.packet_delivery.set_target_point(lat, lon)
                            }
                            PasteTarget::CircleCenter => {
                                self.packet_delivery.set_circle_center(lat, lon)
                            }
                        }
                        self.packet_delivery.clipboard_status =
                            format!("Pasted coordinates: {lat:.6}, {lon:.6}");
                    }
                    Err(err) => {
                        self.packet_delivery.error = Some(err);
                    }
                }
            }
        }

        self.packet_delivery.poll_worker(ctx);
    }

    pub(crate) fn start_packet_delivery(&mut self, ctx: &egui::Context) {
        self.packet_delivery.cancel_run();
        self.packet_delivery.error = None;

        if self.packet_delivery.minimum_success_percent
            > self.packet_delivery.maximum_success_percent
        {
            self.packet_delivery.error =
                Some("Min Hop Success must be at or below Max Hop Success.".into());
            return;
        }

        // Validate and resolve origin.
        let (origin_input, origin_coords, origin_resolved) = match self.packet_delivery.origin_mode
        {
            EndpointMode::VirtualMapPoint => {
                let (lat, lon) = match self.packet_delivery.parsed_origin_point() {
                    Ok(coords) => coords,
                    Err(err) => {
                        self.packet_delivery.error = Some(format!("Origin: {err}"));
                        return;
                    }
                };
                let mut profile = self.packet_delivery.origin_radio.clone();
                profile.lat = lat;
                profile.lon = lon;
                if profile.name.trim().is_empty() {
                    profile.name = "Virtual Origin".to_string();
                }
                let system = profile.system_id.as_ref().and_then(|sid| {
                    self.mesh
                        .get_system(sid)
                        .or_else(|| crate::graph::models::SystemProfile::builtin_by_id(sid))
                });
                let resolved = profile.resolve(system);
                (
                    PacketOriginInput::VirtualMapPoint {
                        lat,
                        lon,
                        display_name: format!("Map Point ({lat:.4}, {lon:.4})"),
                    },
                    (lat, lon),
                    resolved,
                )
            }
            EndpointMode::ExistingNode => {
                let Some(node_id) = self.packet_delivery.origin_node_id else {
                    self.packet_delivery.error =
                        Some("Choose an existing origin node.".to_string());
                    return;
                };
                let Some(raw_node) = self.mesh.get_node(node_id) else {
                    self.packet_delivery.error =
                        Some("Selected origin node no longer exists.".to_string());
                    return;
                };
                if !raw_node.enabled || raw_node.node_type == NodeType::Marker {
                    self.packet_delivery.error = Some(
                        "Origin node must be an enabled radio node (Repeater or User).".to_string(),
                    );
                    return;
                }
                let Some(resolved) = self.mesh.resolve_node(node_id) else {
                    self.packet_delivery.error =
                        Some("Could not resolve origin node radio.".to_string());
                    return;
                };
                let name = if resolved.name.trim().is_empty() {
                    format!("Node {node_id}")
                } else {
                    resolved.name.clone()
                };
                let coords = (resolved.lat, resolved.lon);
                (
                    PacketOriginInput::ExistingNode {
                        node_id,
                        display_name: name,
                    },
                    coords,
                    resolved,
                )
            }
        };

        // Validate target according to scope.
        let mut target_point_meta = None;
        let mut target_node_id = None;
        let mut target_point_resolved = None;
        let mut circle_spec = None;

        match self.packet_delivery.scope {
            PacketDeliveryScope::NetworkWide => {}
            PacketDeliveryScope::SingleTargetPoint => match self.packet_delivery.target_mode {
                EndpointMode::VirtualMapPoint => {
                    let (lat, lon) = match self.packet_delivery.parsed_target_point() {
                        Ok(coords) => coords,
                        Err(err) => {
                            self.packet_delivery.error = Some(format!("Target point: {err}"));
                            return;
                        }
                    };
                    let resolved = self.resolve_virtual_target(lat, lon, "Target Point");
                    target_point_meta = Some((lat, lon, format!("Point ({lat:.4}, {lon:.4})")));
                    target_point_resolved = Some(resolved);
                }
                EndpointMode::ExistingNode => {
                    let Some(target_id) = self.packet_delivery.target_node_id else {
                        self.packet_delivery.error =
                            Some("Choose an existing target node.".to_string());
                        return;
                    };
                    if matches!(origin_input, PacketOriginInput::ExistingNode { node_id, .. } if node_id == target_id)
                    {
                        self.packet_delivery.error =
                            Some("Choose a target node different from the origin.".into());
                        return;
                    }
                    if !self
                        .mesh
                        .get_node(target_id)
                        .is_some_and(|node| node.enabled && node.node_type != NodeType::Marker)
                    {
                        self.packet_delivery.error =
                            Some("Target must be an enabled radio node.".to_string());
                        return;
                    }
                    let Some(resolved) = self.mesh.resolve_node(target_id) else {
                        self.packet_delivery.error =
                            Some("Selected target node could not be resolved.".to_string());
                        return;
                    };
                    let label = if resolved.name.trim().is_empty() {
                        format!("Node {target_id}")
                    } else {
                        resolved.name.clone()
                    };
                    target_node_id = Some(target_id);
                    target_point_meta = Some((resolved.lat, resolved.lon, label));
                    target_point_resolved = Some(resolved);
                }
            },
            PacketDeliveryScope::TargetCircle => {
                let circle = match self.packet_delivery.parsed_circle() {
                    Ok(c) => c,
                    Err(err) => {
                        self.packet_delivery.error = Some(format!("Target circle: {err}"));
                        return;
                    }
                };
                circle_spec = Some(circle);
            }
        }

        let coverage_test_receiver = self.test_node.resolve(None);
        let target_rx_resolved = if self.packet_delivery.use_coverage_test_radio_for_target {
            coverage_test_receiver.clone()
        } else {
            let sys = self
                .packet_delivery
                .target_radio
                .system_id
                .as_ref()
                .and_then(|sid| {
                    self.mesh
                        .get_system(sid)
                        .or_else(|| crate::graph::models::SystemProfile::builtin_by_id(sid))
                });
            self.packet_delivery.target_radio.resolve(sys)
        };

        let minimum_margin_db = self.packet_delivery.minimum_margin_db;
        let minimum_success_prob = self.packet_delivery.minimum_success_probability();
        let prob_model = self.packet_delivery.probability_model();

        let config = PacketDeliveryRunConfig {
            scope: self.packet_delivery.scope,
            topology_revision: self.mesh.topology_revision(),
            terrain: Arc::downgrade(&self.terrain_manager),
            terrain_revision: self.terrain_manager.configuration_revision(),
            worldcover_revision: self.land_cover_manager.worldcover_configuration_revision(),
            population_identity: self.population_manager.source_identity(),
            propagation: self.propagation_settings.clone(),
            frequency_mhz: self.mesh.frequency_mhz,
            minimum_margin_db,
            minimum_success_prob,
            prob_model,
            origin: origin_input,
            origin_coords,
            origin_tx_power_dbm: origin_resolved.tx_power_dbm,
            origin_gain_dbi: origin_resolved.antenna_gain_dbi,
            origin_height_agl_m: origin_resolved.antenna_height_agl,
            target_point: target_point_meta,
            target_node_id,
            circle: circle_spec,
            include_direct_path: self.packet_delivery.include_direct_path,
            coverage_range_m: self.coverage_range_m,
            land_cover: self.land_cover_config.clone(),
            ambient_noise: self.mesh.config.ambient_noise.clone(),
            used_coverage_test_radio: self.packet_delivery.uses_coverage_test_radio(),
            captured_test_node: self.test_node.clone(),
            virtual_origin_radio: self.packet_delivery.virtual_origin_radio().cloned(),
            custom_target_radio: self.packet_delivery.custom_target_radio().cloned(),
            requested_grid_radius_m: self.packet_delivery.requested_grid_radius_m(),
        };

        let requested_radius = self.packet_delivery.hex_resolution_m;
        let hex_resolution_m = circle_spec.map_or(requested_radius.max(10.0), |circle| {
            effective_circle_hex_resolution_at(requested_radius, circle)
        });

        self.packet_delivery.generation = self.packet_delivery.generation.wrapping_add(1).max(1);
        let generation = self.packet_delivery.generation;
        let cancel = CancellationToken::new();
        let cov_cancel_flag = Arc::new(AtomicU64::new(generation));
        let (sender, receiver) = mpsc::channel();
        self.packet_delivery.cancel = Some(cancel.clone());
        self.packet_delivery.cov_cancel_flag = cov_cancel_flag.clone();
        self.packet_delivery.rx = Some(receiver);
        self.packet_delivery.hide_probability_overlay();
        self.packet_delivery.running = true;
        self.packet_delivery.status =
            "Stage 1/3: Building network snapshot & ingress links...".to_string();
        self.packet_delivery.progress = Some((0, 1));

        let inputs = WorkerInputs {
            config,
            mesh: self.mesh.analysis_source_snapshot(),
            origin_resolved,
            target_point_resolved,
            coverage_test_receiver: target_rx_resolved,
            hex_resolution_m,
            coverage_range_m: self.coverage_range_m,
            snr_good: self.mesh.config.snr_color_good,
            snr_fair: self.mesh.config.snr_color_fair,
            snr_marginal: self.mesh.config.snr_color_marginal,
            smooth_coverage_colors: self.mesh.config.smooth_coverage_colors,
            best_unit_palette: self.active_best_unit_palette(),
            land_cover_config: self.land_cover_config.clone(),
            ambient_noise: self.mesh.config.ambient_noise.clone(),
            terrain_manager: self.terrain_manager.clone(),
            land_cover_manager: self.land_cover_manager.clone(),
            population_manager: self.population_manager.clone(),
            cache_mgr: self.coverage_cache_mgr.clone(),
            cancel,
            cov_cancel_flag,
            generation,
            sender,
            wake: crate::app::repaint_wake(ctx),
        };

        if let Err(error) = std::thread::Builder::new()
            .name("packet-delivery".into())
            // The reachability solver recurses; give it room well beyond its depth cap.
            .stack_size(crate::analysis::packet_delivery::SOLVER_THREAD_STACK_BYTES)
            .spawn(move || run_packet_delivery_worker(inputs))
        {
            self.packet_delivery
                .fail_run(format!("Could not start Packet Delivery: {error}"));
        }
    }

    fn resolve_virtual_target(
        &self,
        lat: f64,
        lon: f64,
        default_name: &str,
    ) -> ResolvedNodeProfile {
        let mut profile = if self.packet_delivery.use_coverage_test_radio_for_target {
            self.test_node.clone()
        } else {
            self.packet_delivery.target_radio.clone()
        };
        profile.lat = lat;
        profile.lon = lon;
        profile.name = default_name.to_string();
        profile.node_type = NodeType::User;
        let system = if self.packet_delivery.use_coverage_test_radio_for_target {
            None
        } else {
            profile.system_id.as_ref().and_then(|sid| {
                self.mesh
                    .get_system(sid)
                    .or_else(|| crate::graph::models::SystemProfile::builtin_by_id(sid))
            })
        };
        profile.resolve(system)
    }

    fn start_clipboard_paste(&mut self, target: PasteTarget, ctx: &egui::Context) {
        if self.packet_delivery.clipboard_paste_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.packet_delivery.clipboard_paste_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = crate::app::ui::coordinates_from_clipboard();
            let _ = tx.send((target, result));
            ctx.request_repaint();
        });
    }

    fn start_clipboard_copy(&mut self, text: Arc<String>, ctx: &egui::Context) {
        if self.packet_delivery.clipboard_copy_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.packet_delivery.clipboard_copy_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.set_text(text.as_ref().clone()))
                .map_err(|err| format!("Could not copy to clipboard: {err}"));
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    pub(crate) fn show_packet_delivery_window(&mut self, ui: &mut egui::Ui) {
        if !self.packet_delivery.open {
            return;
        }
        let ctx = ui.ctx().clone();
        let mut open = self.packet_delivery.open;
        let mut should_run = false;
        let mut should_cancel = false;
        let mut should_clear_points = false;
        let mut copy_text: Option<Arc<String>> = None;
        let mut paste_target: Option<PasteTarget> = None;

        window_layout::fit_to_contents(
            egui::Window::new("Packet Delivery Analysis")
                .id(egui::Id::new("packet_delivery_analysis_window"))
                .open(&mut open)
                .default_width(750.0)
                .max_width(1100.0)
                .resizable(true),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Analysis Scope");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        tool_guides::button(ui, ToolGuide::PacketDelivery);
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    for scope in [
                        PacketDeliveryScope::NetworkWide,
                        PacketDeliveryScope::SingleTargetPoint,
                        PacketDeliveryScope::TargetCircle,
                    ] {
                        ui.selectable_value(
                            &mut self.packet_delivery.scope,
                            scope,
                            scope.label(),
                        )
                        .on_hover_text(scope.tooltip());
                    }
                });

                ui.add_space(6.0);

                // 2. Packet Origin (TX)
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.strong("Packet Origin (TX)");
                        ui.selectable_value(
                            &mut self.packet_delivery.origin_mode,
                            EndpointMode::VirtualMapPoint,
                            "Map Point",
                        )
                        .on_hover_text("Transmit from any point on the map with configurable radio hardware.");
                        ui.selectable_value(
                            &mut self.packet_delivery.origin_mode,
                            EndpointMode::ExistingNode,
                            "Existing Node",
                        )
                        .on_hover_text("Transmit from an existing enabled Repeater or User node in your project.");
                    });

                    match self.packet_delivery.origin_mode {
                        EndpointMode::VirtualMapPoint => {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Lat:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.packet_delivery.origin_lat_input)
                                        .desired_width(92.0)
                                        .hint_text("e.g. 47.6062"),
                                )
                                .on_hover_text("Origin latitude (decimal degrees, DMS, or paste a full lat, lon pair here).");
                                ui.label("Lon:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.packet_delivery.origin_lon_input)
                                        .desired_width(92.0)
                                        .hint_text("e.g. -122.3321"),
                                )
                                .on_hover_text("Origin longitude (decimal degrees or DMS).");
                                let picking = self.packet_delivery.map_interaction == PacketMapInteraction::PickOrigin;
                                if ui
                                    .selectable_label(picking, "Pick on Map")
                                    .on_hover_text("Click anywhere on the map to set the Packet Origin coordinates (Esc cancels).")
                                    .clicked()
                                {
                                    self.packet_delivery.map_interaction = if picking {
                                        PacketMapInteraction::None
                                    } else {
                                        PacketMapInteraction::PickOrigin
                                    };
                                }
                                if ui
                                    .add_enabled(
                                        self.packet_delivery.clipboard_paste_rx.is_none(),
                                        egui::Button::new("Paste"),
                                    )
                                    .on_hover_text("Paste a coordinate pair from the system clipboard into Origin Lat/Lon.")
                                    .on_disabled_hover_text("Reading system clipboard...")
                                    .clicked()
                                {
                                    paste_target = Some(PasteTarget::Origin);
                                }
                            });

                            ui.horizontal_wrapped(|ui| {
                                ui.label("Origin Radio Preset:");
                                if ui
                                    .button("Pocket Node")
                                    .on_hover_text("Load built-in Pocket Node radio settings (22 dBm, 0 dBi, 1 m AGL).")
                                    .clicked()
                                {
                                    apply_system_template_to_profile(
                                        &mut self.packet_delivery.origin_radio,
                                        crate::graph::models::SystemProfile::builtin_by_id(
                                            POCKET_NODE_SYSTEM_ID,
                                        ),
                                    );
                                }
                                if ui
                                    .button("Copy Test Radio")
                                    .on_hover_text("Copy TX power, antenna gain, height AGL, and system loss from Coverage -> Test Radio.")
                                    .clicked()
                                {
                                    self.packet_delivery.origin_radio.tx_power_dbm = self.test_node.tx_power_dbm;
                                    self.packet_delivery.origin_radio.antenna_gain_dbi = self.test_node.antenna_gain_dbi;
                                    self.packet_delivery.origin_radio.antenna_height_agl = self.test_node.antenna_height_agl;
                                    self.packet_delivery.origin_radio.system_loss_db = self.test_node.system_loss_db;
                                    self.packet_delivery.origin_radio.system_id = self.test_node.system_id.clone();
                                }
                                egui::ComboBox::from_id_salt("pd_origin_system_combo")
                                    .selected_text(
                                        self.packet_delivery
                                            .origin_radio
                                            .system_id
                                            .as_ref()
                                            .and_then(|id| {
                                                self.mesh
                                                    .get_system(id)
                                                    .or_else(|| crate::graph::models::SystemProfile::builtin_by_id(id))
                                            })
                                            .map_or("Custom", |s| s.name.as_str()),
                                    )
                                    .show_ui(ui, |ui| {
                                        for sys in self.mesh.available_systems() {
                                            let selected = self.packet_delivery.origin_radio.system_id.as_deref() == Some(sys.id.as_str());
                                            if ui
                                                .selectable_label(selected, &sys.name)
                                                .on_hover_text("Apply this system profile's TX power, gain, height, and system loss.")
                                                .clicked()
                                            {
                                                apply_system_template_to_profile(&mut self.packet_delivery.origin_radio, Some(sys));
                                            }
                                        }
                                    })
                                    .response
                                    .on_hover_text("Choose a hardware system preset for the virtual Origin radio.");
                            });

                            ui.horizontal_wrapped(|ui| {
                                let mut tx_pwr = self.packet_delivery.origin_radio.tx_power_dbm.unwrap_or(22.0);
                                ui.label("TX Power (dBm):");
                                if ui
                                    .add(drag_value(&mut tx_pwr).speed(0.5).range(-10.0..=50.0))
                                    .on_hover_text("Conducted output power of the origin radio in dBm, before feedline loss and antenna gain. Raising it strengthens the signal at every receiver, but only helps links that were limited by signal rather than by terrain or interference.")
                                    .changed()
                                {
                                    self.packet_delivery.origin_radio.tx_power_dbm = Some(tx_pwr.clamp(-10.0, 50.0));
                                }

                                let mut gain = self.packet_delivery.origin_radio.antenna_gain_dbi.unwrap_or(0.0);
                                ui.label("Gain (dBi):");
                                if ui
                                    .add(drag_value(&mut gain).speed(0.2).range(-10.0..=30.0))
                                    .on_hover_text("Gain of the origin antenna in dBi (relative to an isotropic radiator). Added to the transmit power; a whip is typically 0–3 dBi, a directional antenna much more.")
                                    .changed()
                                {
                                    self.packet_delivery.origin_radio.antenna_gain_dbi = Some(gain.clamp(-10.0, 30.0));
                                }

                                let mut agl = self.packet_delivery.origin_radio.antenna_height_agl.unwrap_or(1.5);
                                ui.label("Height AGL (m):");
                                if ui
                                    .add(drag_value(&mut agl).speed(0.2).range(0.5..=200.0))
                                    .on_hover_text("Origin antenna height above ground in meters.")
                                    .changed()
                                {
                                    self.packet_delivery.origin_radio.antenna_height_agl = Some(agl.clamp(0.5, 200.0));
                                }

                                let mut loss = self.packet_delivery.origin_radio.system_loss_db.unwrap_or(2.0);
                                ui.label("Loss (dB):");
                                if ui
                                    .add(drag_value(&mut loss).speed(0.2).range(0.0..=20.0))
                                    .on_hover_text("Total feedline, connector and other system loss at the origin in dB. Subtracted from the transmit power, so a larger value weakens every link.")
                                    .changed()
                                {
                                    self.packet_delivery.origin_radio.system_loss_db = Some(loss.clamp(0.0, 20.0));
                                }
                            });
                        }
                        EndpointMode::ExistingNode => {
                            show_node_selector(
                                ui,
                                "pd_origin_node_combo",
                                &self.mesh,
                                &mut self.packet_delivery.origin_node_id,
                                "Select which existing network node sends the initial packet.",
                            );
                        }
                    }
                });

                // 3. Target (RX) section
                match self.packet_delivery.scope {
                    PacketDeliveryScope::NetworkWide => {
                        ui.add_space(4.0);
                        ui.group(|ui| {
                            ui.strong("Target Hexel Receiver (RX)");
                            show_target_rx_radio_controls(ui, &mut self.packet_delivery);
                        });
                    }
                    PacketDeliveryScope::SingleTargetPoint => {
                        ui.add_space(4.0);
                        ui.group(|ui| {
                            ui.horizontal(|ui| {
                                ui.strong("Target Point (RX)");
                                ui.selectable_value(
                                    &mut self.packet_delivery.target_mode,
                                    EndpointMode::VirtualMapPoint,
                                    "Map Point",
                                )
                                .on_hover_text("Evaluate packet reception at an arbitrary map coordinate.");
                                ui.selectable_value(
                                    &mut self.packet_delivery.target_mode,
                                    EndpointMode::ExistingNode,
                                    "Existing Node",
                                )
                                .on_hover_text("Evaluate packet reception at an existing node in your project.");
                            });
                            match self.packet_delivery.target_mode {
                                EndpointMode::VirtualMapPoint => {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label("Lat:");
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.packet_delivery.target_lat_input)
                                                .desired_width(92.0)
                                                .hint_text("e.g. 47.6205"),
                                        )
                                        .on_hover_text("Target latitude (or full lat, lon pair).");
                                        ui.label("Lon:");
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.packet_delivery.target_lon_input)
                                                .desired_width(92.0)
                                                .hint_text("e.g. -122.3493"),
                                        )
                                        .on_hover_text("Target longitude in decimal degrees (negative is west), for example -122.3493.");
                                        let picking = self.packet_delivery.map_interaction == PacketMapInteraction::PickTargetPoint;
                                        if ui
                                            .selectable_label(picking, "Pick on Map")
                                            .on_hover_text("Click anywhere on the map to set the Single Target Point coordinates (Esc cancels).")
                                            .clicked()
                                        {
                                            self.packet_delivery.map_interaction = if picking {
                                                PacketMapInteraction::None
                                            } else {
                                                PacketMapInteraction::PickTargetPoint
                                            };
                                        }
                                        if ui
                                            .add_enabled(
                                                self.packet_delivery.clipboard_paste_rx.is_none(),
                                                egui::Button::new("Paste"),
                                            )
                                            .on_hover_text("Paste target coordinates from the clipboard.")
                                            .on_disabled_hover_text("Reading system clipboard...")
                                            .clicked()
                                        {
                                            paste_target = Some(PasteTarget::TargetPoint);
                                        }
                                    });
                                    show_target_rx_radio_controls(ui, &mut self.packet_delivery);
                                }
                                EndpointMode::ExistingNode => {
                                    show_node_selector(
                                        ui,
                                        "pd_target_node_combo",
                                        &self.mesh,
                                        &mut self.packet_delivery.target_node_id,
                                        "Choose the existing node whose reception chance should be estimated.",
                                    );
                                }
                            }
                            ui.checkbox(
                                &mut self.packet_delivery.include_direct_path,
                                "Include direct Origin -> Target path",
                            )
                            .on_hover_text("Include the single radio hop from the origin to the target alongside delivery through intermediate repeaters.");
                        });
                    }
                    PacketDeliveryScope::TargetCircle => {
                        ui.add_space(4.0);
                        ui.group(|ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.strong("Target Circle (RX Area)");
                                let drawing = matches!(
                                    self.packet_delivery.map_interaction,
                                    PacketMapInteraction::DrawTargetCircle { .. }
                                );
                                if ui
                                    .selectable_label(drawing, "Draw Circle on Map")
                                    .on_hover_text("Click and drag (or click center then edge) on the map to draw the target circle (Esc cancels).")
                                    .clicked()
                                {
                                    self.packet_delivery.map_interaction = if drawing {
                                        PacketMapInteraction::None
                                    } else {
                                        PacketMapInteraction::DrawTargetCircle {
                                            center: None,
                                            dragging: false,
                                        }
                                    };
                                }
                                if ui
                                    .add_enabled(
                                        self.packet_delivery.clipboard_paste_rx.is_none(),
                                        egui::Button::new("Paste Center"),
                                    )
                                    .on_hover_text("Paste circle center coordinates from the system clipboard.")
                                    .on_disabled_hover_text("Reading system clipboard...")
                                    .clicked()
                                {
                                    paste_target = Some(PasteTarget::CircleCenter);
                                }
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Center Lat:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.packet_delivery.circle_center_lat_input)
                                        .desired_width(92.0)
                                        .hint_text("e.g. 47.6150"),
                                )
                                .on_hover_text("Target circle center latitude (or lat, lon pair).");
                                ui.label("Lon:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.packet_delivery.circle_center_lon_input)
                                        .desired_width(92.0)
                                        .hint_text("e.g. -122.3400"),
                                )
                                .on_hover_text("Longitude of the target circle's center in decimal degrees (negative is west), for example -122.3400.");
                                ui.label("Radius (m):");
                                ui.add(
                                    drag_value(&mut self.packet_delivery.circle_radius_m)
                                        .speed(25.0)
                                        .range(50.0..=200_000.0),
                                )
                                .on_hover_text("Radius of the target circle in meters (50 m to 200 km). The result is reported per hex cell inside the circle; very large circles automatically use coarser cells to stay fast.");
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Quick Radius:");
                                for (r_m, label) in [
                                    (250.0, "250 m"),
                                    (500.0, "500 m"),
                                    (1000.0, "1 km"),
                                    (2000.0, "2 km"),
                                    (5000.0, "5 km"),
                                ] {
                                    if ui
                                        .selectable_label(
                                            (self.packet_delivery.circle_radius_m - r_m).abs() < 1.0,
                                            label,
                                        )
                                        .on_hover_text(format!("Set target circle radius to {label}."))
                                        .clicked()
                                    {
                                        self.packet_delivery.circle_radius_m = r_m;
                                    }
                                }
                            });
                            show_target_rx_radio_controls(ui, &mut self.packet_delivery);
                        });
                    }
                }

                ui.add_space(4.0);

                // 4. Policy & Grid Settings
                egui::CollapsingHeader::new("Grid & Link Reliability Settings")
                    .default_open(false)
                    .show(ui, |ui| {
                        if self.packet_delivery.scope != PacketDeliveryScope::SingleTargetPoint {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Hex Grid:");
                                for (res, label, tip) in [
                                    (200.0, "Draft", "Request a 200 m cell radius for a quick estimate."),
                                    (50.0, "Planning", "Request a 50 m cell radius to balance detail and calculation time."),
                                    (15.0, "Detailed", "Request a 15 m cell radius for finer detail. Calculation usually takes longer."),
                                ] {
                                    let active = (self.packet_delivery.hex_resolution_m - res).abs() < 0.1;
                                    if ui
                                        .selectable_label(active, label)
                                        .on_hover_text(tip)
                                        .clicked()
                                    {
                                        self.packet_delivery.hex_resolution_m = res;
                                    }
                                }
                                ui.label("Hex (m):");
                                ui.add(
                                    slider(&mut self.packet_delivery.hex_resolution_m, 10.0..=500.0),
                                )
                                .on_hover_text("Set the map cell radius in meters. Smaller cells show more detail and take longer. Large circles may use larger cells.");
                            });
                        }

                        ui.horizontal_wrapped(|ui| {
                            ui.label("Min Fade Margin (dB):");
                            ui.add(drag_value(&mut self.packet_delivery.minimum_margin_db).speed(0.5).range(-30.0..=60.0))
                                .on_hover_text("Exclude individual hops below this fade margin. Raising it can remove routes.");
                            ui.label("Min Hop Success (%):");
                            ui.add(drag_value(&mut self.packet_delivery.minimum_success_percent).speed(1.0).range(0.0..=99.0))
                                .on_hover_text("Discard individual links whose success probability falls below this percentage.");
                            ui.label("Max Hop Success (%):");
                            ui.add(drag_value(&mut self.packet_delivery.maximum_success_percent).speed(0.1).range(50.0..=100.0).max_decimals(1))
                                .on_hover_text("Cap each radio hop's estimated success, including ingress and the final hop. The 99% default allows for losses beyond predicted fade margin. Set 100% to use the uncapped curve, then rerun Packet Delivery.");
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Logistic Midpoint (dB):");
                            ui.add(drag_value(&mut self.packet_delivery.logistic_midpoint_db).speed(0.25).range(-10.0..=30.0))
                                .on_hover_text("Fade margin at which single-hop packet success is 50% (RidgeCast default: 3.0 dB).");
                            ui.label("Steepness:");
                            ui.add(drag_value(&mut self.packet_delivery.logistic_steepness).speed(0.05).range(0.1..=5.0))
                                .on_hover_text("Raise this to increase estimated success above the midpoint and decrease it below the midpoint. At the midpoint, success stays at 50% before the cap.");
                        });
                    })
                    .header_response
                    .on_hover_text("Adjust hexel resolution, fade-margin cutoff, and hop probability model parameters.");

                ui.add_space(6.0);

                // 5. Action bar
                ui.horizontal_wrapped(|ui| {
                    if self.packet_delivery.running {
                        if ui
                            .button("Cancel")
                            .on_hover_text("Cancel the running Packet Delivery calculation.")
                            .clicked()
                        {
                            should_cancel = true;
                        }
                        ui.spinner();
                    } else if ui
                        .button(egui::RichText::new("Run Packet Delivery").strong())
                        .on_hover_text("Run the 3-stage Packet Delivery estimate using the active network, terrain, and settings.")
                        .clicked()
                    {
                        should_run = true;
                    }

                    if ui.button("Clear test points")
                        .on_hover_text("Remove packet origin, target, and circle. This cancels any active packet calculation, clears its results, and restores the underlying coverage map.")
                        .clicked()
                    {
                        should_clear_points = true;
                    }

                    let has_overlay = self.packet_delivery.available_overlay(self.packet_delivery_context()).is_some();
                    if self.packet_delivery.show_overlay && !has_overlay {
                        self.packet_delivery.hide_probability_overlay();
                    }
                    if has_overlay && ui.checkbox(
                                &mut self.packet_delivery.show_overlay,
                                "Show probability map overlay",
                            )
                            .on_hover_text("Temporarily replace the RF coverage layer with this run's probability hexels. Turn this off or close Packet Delivery to restore RF coverage.")
                            .changed() {
                        if self.packet_delivery.show_overlay {
                            if std::mem::take(&mut self.height_study.show_impact) {
                                self.coverage_mesh_cache.reset();
                            }
                        } else {
                            self.packet_delivery.hide_probability_overlay();
                        }
                    }

                    if let Some(result) = &self.packet_delivery.last_result {
                        if result.routes.is_some()
                            && self.packet_delivery.matches_result(result, self.packet_delivery_context())
                        {
                            ui.checkbox(&mut self.packet_delivery.show_route, "Show route on map")
                                .on_hover_text("Draw the selected source-to-target route as dashed directional links. The first matching route is selected automatically.");
                        }
                        if ui
                            .add_enabled(
                                self.packet_delivery.clipboard_copy_rx.is_none(),
                                egui::Button::new("Copy as CSV"),
                            )
                            .on_hover_text("Copy the node and repeater breakdown tables to the clipboard as CSV.")
                            .on_disabled_hover_text("Copying report...")
                            .clicked()
                        {
                            copy_text = Some(result.csv_report.clone());
                        }
                        if ui
                            .add_enabled(
                                self.packet_delivery.clipboard_copy_rx.is_none(),
                                egui::Button::new("Copy report JSON"),
                            )
                            .on_hover_text("Copy the last run's settings, summary, and node results as JSON.")
                            .on_disabled_hover_text("Copying report...")
                            .clicked()
                        {
                            copy_text = Some(result.json_report.clone());
                        }
                    }
                });

                // Progress / status / errors
                if let Some((done, total)) = self.packet_delivery.progress
                    && self.packet_delivery.running
                {
                    let frac = (done as f32 / total.max(1) as f32).clamp(0.0, 1.0);
                    ui.add(egui::ProgressBar::new(frac).text(&self.packet_delivery.status))
                        .on_hover_text("Progress of the active background Packet Delivery calculation.");
                } else if !self.packet_delivery.status.is_empty() {
                    ui.label(&self.packet_delivery.status);
                }
                if !self.packet_delivery.clipboard_status.is_empty() {
                    ui.label(egui::RichText::new(&self.packet_delivery.clipboard_status).small().weak());
                }
                if let Some(err) = &self.packet_delivery.error {
                    ui.colored_label(egui::Color32::from_rgb(235, 90, 90), err);
                }

                // 6. Results & Staleness Banner
                if let Some(result) = self.packet_delivery.last_result.clone() {
                    ui.separator();
                    if !self.packet_delivery.matches_result(&result, self.packet_delivery_context()) {
                        ui.colored_label(
                            egui::Color32::from_rgb(245, 180, 70),
                            "⚠ Inputs changed since this run. Run Packet Delivery again to refresh results.",
                        );
                    }
                    if !result.warnings.is_empty() {
                        for warn in &result.warnings {
                            ui.colored_label(egui::Color32::from_rgb(245, 180, 70), format!("⚠ {warn}"));
                        }
                    }

                    ui.horizontal_wrapped(|ui| {
                        if result.routes.is_some() {
                            ui.selectable_value(
                                &mut self.packet_delivery.result_tab,
                                PacketResultTab::Routes,
                                "Routes",
                            )
                            .on_hover_text("Compare complete delivery paths and filter them by the first or last repeater. Select a path to trace it on the map.");
                        }
                        ui.selectable_value(
                            &mut self.packet_delivery.result_tab,
                            PacketResultTab::Summary,
                            "Summary",
                        )
                        .on_hover_text("Show headline delivery probabilities, bands, and scope statistics.");
                        ui.selectable_value(
                            &mut self.packet_delivery.result_tab,
                            PacketResultTab::IngressAndNodes,
                            format!("Nodes & Ingress ({})", result.reachability.node_rows.len()),
                        )
                        .on_hover_text("See which nodes can hear the origin directly and the estimated chance of reaching each node through the network.");
                        ui.selectable_value(
                            &mut self.packet_delivery.result_tab,
                            PacketResultTab::Repeaters,
                            "Covering Repeaters",
                        )
                        .on_hover_text("See which repeaters help deliver packets to the selected target or map area.");
                    });
                    ui.add_space(4.0);

                    match self.packet_delivery.result_tab {
                        PacketResultTab::Summary => show_summary_tab(ui, &result),
                        PacketResultTab::Routes => {
                            if let Some(routes) = &result.routes {
                                show_routes_tab(
                                    ui, routes, &mut self.packet_delivery.route_selection, result.config.scope,
                                    RouteNames { mesh: &self.mesh, settings: &self.shortname },
                                );
                            }
                        }
                        PacketResultTab::IngressAndNodes => show_nodes_tab(ui, &result),
                        PacketResultTab::Repeaters => show_repeaters_tab(ui, &result),
                    }
                }
            });
        });

        if !open {
            self.packet_delivery.close_window();
            ctx.request_repaint();
        }
        self.packet_delivery.map_interaction = self.packet_delivery.active_map_interaction();
        if should_clear_points {
            self.packet_delivery.clear_test_points();
            ctx.request_repaint();
            return;
        }
        if should_cancel {
            self.packet_delivery.cancel_run();
        }
        if should_run {
            self.start_packet_delivery(&ctx);
        }
        if let Some(text) = copy_text {
            self.start_clipboard_copy(text, &ctx);
        }
        if let Some(target) = paste_target {
            self.start_clipboard_paste(target, &ctx);
        }
    }
}

#[derive(Clone, Copy)]
struct RouteNames<'a> {
    mesh: &'a MeshNetwork,
    settings: &'a ShortnameSettings,
}

impl RouteNames<'_> {
    fn short_name(self, id: NodeId) -> Option<String> {
        self.mesh
            .get_node(id)
            .map(|node| node.short_string(self.settings))
    }

    fn short_path(self, route: &PacketRoute) -> String {
        route
            .repeaters
            .iter()
            .map(|&id| self.short_name(id))
            .collect::<Option<Vec<_>>>()
            .map_or_else(|| route.label.clone(), |names| names.join(" → "))
    }
}

fn route_columns(ui: &mut egui::Ui, contents: impl FnOnce(&mut [egui::Ui; 3])) {
    let available = ui.available_rect_before_wrap();
    let gap = ui.spacing().item_spacing.x;
    let width = (available.width() - 2.0 * gap).max(0.0);
    let mut left = available.left();
    let mut columns = [0.23, 0.54, 0.23].map(|fraction| {
        let column_width = width * fraction;
        let rect = egui::Rect::from_min_max(
            egui::pos2(left, available.top()),
            egui::pos2(left + column_width, available.bottom()),
        );
        left += column_width + gap;
        let mut column = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down_justified(egui::Align::Min)),
        );
        column.set_width(column_width);
        column.set_clip_rect(ui.clip_rect().intersect(rect));
        column
    });
    contents(&mut columns);
    let height = columns
        .iter()
        .map(|column| column.min_size().y)
        .fold(0.0, f32::max);
    ui.advance_cursor_after_rect(egui::Rect::from_min_size(
        available.min,
        egui::vec2(available.width(), height),
    ));
}

fn show_routes_tab(
    ui: &mut egui::Ui,
    routes: &PacketRoutes,
    selection: &mut RouteSelection,
    scope: PacketDeliveryScope,
    names: RouteNames<'_>,
) {
    let is_circle = scope == PacketDeliveryScope::TargetCircle;
    let outcome = if is_circle {
        "Mean delivery chance across all evaluated circle cells, including unreached cells. The map traces the last hop to the cell with the strongest signal margin."
    } else {
        "Estimated chance this individual route delivers the packet to the target."
    };
    let mut filter = selection.filter;
    let matching: Vec<_> = selection.matching(routes).collect();
    let direct = selection.direct(routes);
    let has_matches = !matching.is_empty();
    let mut highlighted = selection.index;

    route_columns(ui, |panes| {
        show_route_endpoints(
            &mut panes[0],
            ("Entry repeaters", "Any entry"),
            &routes.entries,
            &mut filter.entry,
            "Repeaters that can hear the origin under the selected hop policy.",
            "First-hop chance",
            names,
        );

        let ui = &mut panes[1];
        ui.strong("Between paths").on_hover_text(format!(
            "{outcome} Each path uses directed hops and visits each repeater at most once."
        ));
        ui.label(format!("{} shown", matching.len()))
            .on_hover_text(outcome);
        if matching.is_empty() && direct.is_none() {
            ui.label(if selection.search.is_some() {
                "Finding matching paths…"
            } else if selection.error {
                "Route search unavailable."
            } else {
                "No matching delivery paths."
            });
        } else if has_matches {
            egui::ScrollArea::vertical()
                .id_salt(("pd_between", filter.entry, filter.exit))
                .auto_shrink([false, true])
                .max_height(224.0)
                .show_rows(ui, ui.spacing().interact_size.y, matching.len(), |ui, rows| {
                    for i in rows {
                        let route = matching[i];
                        let label = route_list_label(route.probability, &names.short_path(route));
                        let tooltip = format!(
                            "Origin → {} → Target\n{} · {} radio hops. {} Click to trace this path on the map.",
                            route.label,
                            route_probability_detail(route.probability),
                            route.hops.len(),
                            outcome,
                        );
                        if route_row(ui, highlighted == i, label, tooltip) {
                            highlighted = i;
                        }
                    }
                });
        }
        if let Some(path) = direct
            && route_row(
                ui,
                highlighted == matching.len(),
                route_list_label(path.probability, "Direct delivery"),
                format!(
                    "Origin → Target in one hop. {}. {outcome} Click to trace direct delivery on the map.",
                    route_probability_detail(path.probability)
                ),
            )
        {
            highlighted = matching.len();
        }

        show_route_endpoints(
            &mut panes[2],
            ("Exit repeaters", "Any exit"),
            &routes.exits,
            &mut filter.exit,
            if is_circle {
                "Repeaters with a usable last hop to one or more evaluated circle cells. The displayed last-hop chance averages across all evaluated cells."
            } else {
                "Repeaters that can deliver directly to the target under the selected hop policy."
            },
            if is_circle {
                "Mean last-hop chance"
            } else {
                "Last-hop chance"
            },
            names,
        );
    });

    if filter != selection.filter {
        selection.set_filter(filter, routes, ui.ctx());
    } else {
        selection.index = highlighted;
    }
    if let Some(path) = selection.selected(routes)
        && !path.repeaters.is_empty()
    {
        ui.monospace(format!("Origin → {} → Target", names.short_path(path)))
            .on_hover_text(format!("Origin → {} → Target", path.label));
    }
    if selection.search.is_some() {
        if has_matches {
            ui.label("Finding more matching paths…");
        }
    } else if selection.error {
        ui.label("Showing available matches. Change or clear a repeater filter to retry.");
    } else if selection.list(routes).limited {
        ui.label(format!("Showing up to {ROUTE_LIMIT} paths. Filter by repeater to explore more."))
            .on_hover_text("Search is bounded on dense meshes. The most reliable matching path is always included when one exists.");
    }
}

fn show_route_endpoints(
    ui: &mut egui::Ui,
    title_and_filter: (&str, &str),
    rows: &[RouteEndpoint],
    selected: &mut Option<NodeId>,
    description: &str,
    hop_label: &str,
    names: RouteNames<'_>,
) {
    let (title, any) = title_and_filter;
    ui.strong(title).on_hover_text(description);
    if ui
        .selectable_label(selected.is_none(), any)
        .on_hover_text(format!("Clear this filter. {description}"))
        .clicked()
    {
        *selected = None;
    }
    if rows.is_empty() {
        ui.label("No usable hops.").on_hover_text(description);
    }
    egui::ScrollArea::vertical()
        .id_salt(title)
        .auto_shrink([false, true])
        .max_height(224.0)
        .show_rows(ui, ui.spacing().interact_size.y, rows.len(), |ui, range| {
            for row in &rows[range] {
                let selected_here = *selected == Some(row.node_id);
                let shortname = names.short_name(row.node_id)
                    .unwrap_or_else(|| generate_shortname(&row.name, names.settings));
                if route_row(
                    ui,
                    selected_here,
                    route_list_label(row.delivery_probability, &shortname),
                    format!(
                        "{}\n{hop_label} {}. Best complete delivery chance {}. Click to filter between paths. Click again to clear.",
                        row.name, route_probability_detail(row.hop_probability), route_probability_detail(row.delivery_probability),
                    ),
                ) {
                    *selected = (!selected_here).then_some(row.node_id);
                }
            }
        });
}

fn route_row(ui: &mut egui::Ui, selected: bool, label: String, tooltip: String) -> bool {
    ui.add(
        egui::Button::selectable(selected, egui::RichText::new(label).monospace())
            .truncate()
            .min_size(egui::vec2(
                ui.available_width(),
                ui.spacing().interact_size.y,
            )),
    )
    .on_hover_text(tooltip)
    .clicked()
}

fn route_list_label(prob: f64, name: &str) -> String {
    let percent = format!("{:.0}%", prob * 100.0);
    format!("{percent:>5}  {name}")
}

fn route_probability_detail(prob: f64) -> String {
    if prob > 0.0 && prob < 0.0001 {
        "<0.01%".to_string()
    } else {
        format!("{:.2}%", prob * 100.0)
    }
}

fn show_target_rx_radio_controls(ui: &mut egui::Ui, state: &mut PacketDeliveryState) {
    ui.checkbox(
        &mut state.use_coverage_test_radio_for_target,
        "Use Coverage Test Radio at Target",
    )
    .on_hover_text(
        "Assume the Coverage panel's Test Radio receives packets at the target coordinates.",
    );
    if !state.use_coverage_test_radio_for_target {
        ui.horizontal_wrapped(|ui| {
            let mut sens = state.target_radio.rx_sensitivity_dbm.unwrap_or(-100.0);
            ui.label("RX Sens (dBm):");
            if ui
                .add(drag_value(&mut sens).speed(0.5).range(-150.0..=-50.0))
                .on_hover_text("Target receiver rated sensitivity in dBm (ambient noise floor still dominates when higher).")
                .changed()
            {
                state.target_radio.rx_sensitivity_dbm = Some(sens.clamp(-150.0, -50.0));
            }
            let mut gain = state.target_radio.antenna_gain_dbi.unwrap_or(0.0);
            ui.label("Gain (dBi):");
            if ui
                .add(drag_value(&mut gain).speed(0.2).range(-10.0..=30.0))
                .on_hover_text("Gain of the target receiver's antenna in dBi (relative to an isotropic radiator). Added to the received signal.")
                .changed()
            {
                state.target_radio.antenna_gain_dbi = Some(gain.clamp(-10.0, 30.0));
            }
            let mut agl = state.target_radio.antenna_height_agl.unwrap_or(1.5);
            ui.label("Height AGL (m):");
            if ui
                .add(drag_value(&mut agl).speed(0.2).range(0.5..=200.0))
                .on_hover_text("Target receiver antenna height above ground in meters.")
                .changed()
            {
                state.target_radio.antenna_height_agl = Some(agl.clamp(0.5, 200.0));
            }
            let mut loss = state.target_radio.system_loss_db.unwrap_or(2.0);
            ui.label("Loss (dB):");
            if ui
                .add(drag_value(&mut loss).speed(0.2).range(0.0..=20.0))
                .on_hover_text("Total feedline, connector and other system loss at the target receiver in dB. Subtracted from the received signal, so a larger value makes the target harder to reach.")
                .changed()
            {
                state.target_radio.system_loss_db = Some(loss.clamp(0.0, 20.0));
            }
        });
    }
}

fn show_node_selector(
    ui: &mut egui::Ui,
    combo_id: &str,
    mesh: &MeshNetwork,
    selected: &mut Option<NodeId>,
    tooltip: &str,
) {
    let mut nodes: Vec<_> = mesh
        .nodes()
        .filter(|node| node.enabled && !node.hidden && node.node_type != NodeType::Marker)
        .collect();
    nodes.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));

    let selected_label = selected.and_then(|id| mesh.get_node(id)).map_or_else(
        || "Select a node...".to_string(),
        |n| format!("{} ({:?})", n.name, n.node_type),
    );

    egui::ComboBox::from_id_salt(combo_id)
        .selected_text(selected_label)
        .show_ui(ui, |ui| {
            for node in nodes {
                let text = if node.name.trim().is_empty() {
                    format!("Node {} ({:?})", node.id, node.node_type)
                } else {
                    format!("{} ({:?})", node.name, node.node_type)
                };
                if ui
                    .selectable_label(*selected == Some(node.id), text)
                    .on_hover_text(format!(
                        "{tooltip} This radio is at {:.5}°, {:.5}°.",
                        node.lat, node.lon
                    ))
                    .clicked()
                {
                    *selected = Some(node.id);
                }
            }
        })
        .response
        .on_hover_text(tooltip);
}

fn show_summary_tab(ui: &mut egui::Ui, result: &PacketDeliveryUiResult) {
    let reachable_repeaters = result.reachability.repeater_probs.len();
    let total_ingress = result
        .ingress
        .iter()
        .filter(|obs| obs.policy_accepted && obs.ingress_prob > 0.0 && !obs.is_origin_node)
        .count();

    if let Some(pt) = &result.point_outcome {
        ui.group(|ui| {
            if let Some((tlat, tlon, tname)) = &result.config.target_point {
                ui.label(
                    egui::RichText::new(format!("Target: {tname} ({tlat:.4}, {tlon:.4})")).weak(),
                );
            }
            ui.label(
                egui::RichText::new(format!(
                    "Combined Target RX Chance: {}{:.1}%",
                    if pt.exact_point_reachability { "" } else { "about " },
                    pt.combined_prob * 100.0
                ))
                .size(18.0)
                .strong(),
            );
            ui.label(format!(
                "Via covering repeaters alone: {}{:.1}% ({} repeaters evaluated)",
                if pt.exact_point_reachability { "" } else { "about " },
                pt.prob_via_repeaters * 100.0,
                pt.repeater_rows.len()
            ));
            if let Some(direct) = pt.direct_prob {
                let margin_txt = pt
                    .direct_margin_db
                    .map_or_else(|| "n/a".to_string(), |m| format!("{m:+.1} dB"));
                if pt.direct_deduplicated_as_origin_repeater {
                    ui.label(format!(
                        "Direct Origin -> Target: {:.1}% ({margin_txt}, already included as origin repeater above)",
                        direct * 100.0
                    ));
                } else {
                    ui.label(format!(
                        "Direct Origin -> Target: {:.1}% ({margin_txt}, {:.2} km)",
                        direct * 100.0,
                        pt.direct_distance_m / 1000.0
                    ));
                }
            } else if result.config.include_direct_path {
                ui.label(
                    pt.direct_rejection_reason
                        .as_deref()
                        .unwrap_or("Direct path unavailable (blocked by terrain/policy)."),
                );
            }
        });
    }

    if let Some(hex) = &result.hex_summary {
        ui.group(|ui| {
            ui.label("Map estimate assumes covering repeaters receive the packet independently.")
                .on_hover_text("Shared upstream links can make hexel probabilities optimistic. Nodes & Ingress marks relays whose chance was estimated by simulation (*).");
            match result.config.scope {
                PacketDeliveryScope::TargetCircle => {
                    ui.label(
                        egui::RichText::new(format!(
                            "Mean Circle RX Chance (all {} hexels, incl. 0%): {:.1}%",
                            hex.total_evaluated_hexes,
                            hex.mean_prob_all * 100.0
                        ))
                        .size(17.0)
                        .strong(),
                    );
                    if let Some(mean_reached) = hex.mean_prob_reached {
                        ui.label(format!(
                            "Mean RX over reached hexels ({}/{}): {:.1}%",
                            hex.reached_hexes,
                            hex.total_evaluated_hexes,
                            mean_reached * 100.0
                        ));
                    } else {
                        ui.label("Reached hexels in circle: 0 (no reachable repeater covers this circle)");
                    }
                    ui.label(format!(
                        "Min / Median / Max: {:.1}% / {:.1}% / {:.1}% | Grid {:.0} m",
                        hex.min_prob_all.unwrap_or(0.0) * 100.0,
                        hex.median_prob_all.unwrap_or(0.0) * 100.0,
                        hex.max_prob_all.unwrap_or(0.0) * 100.0,
                        hex.grid_resolution_m,
                    ));
                    ui.label(format!(
                        "Area covered: {:.2} / {:.2} km²",
                        hex.area_reached_km2, hex.area_evaluated_km2
                    ));
                }
                _ => {
                    ui.label(
                        egui::RichText::new(format!(
                            "Covered Hexels: {} ({:.2} km²) — Mean RX {:.1}%",
                            hex.reached_hexes,
                            hex.area_reached_km2,
                            hex.mean_prob_all * 100.0
                        ))
                        .size(17.0)
                        .strong(),
                    );
                    ui.label(format!(
                        "Min / Median / Max (over evaluated cells): {:.1}% / {:.1}% / {:.1}% | Grid {:.0} m",
                        hex.min_prob_all.unwrap_or(0.0) * 100.0,
                        hex.median_prob_all.unwrap_or(0.0) * 100.0,
                        hex.max_prob_all.unwrap_or(0.0) * 100.0,
                        hex.grid_resolution_m,
                    ));
                }
            }

            ui.add_space(4.0);
            ui.label(format!(
                "Bands: ≥90%: {} | 50–90%: {} | 10–50%: {} | 0–10%: {} | Unreached (0%): {}{}",
                hex.bands.p90_plus,
                hex.bands.p50_to_90,
                hex.bands.p10_to_50,
                hex.bands.p0_to_10,
                hex.bands.zero,
                if hex.bands.unavailable_offline > 0 {
                    format!(" | RF estimate unavailable: {}", hex.bands.unavailable_offline)
                } else {
                    String::new()
                }
            ));
        });
    }

    ui.label(format!(
        "Stage 1 direct ingress links: {total_ingress} | Stage 2 reachable repeaters: {reachable_repeaters} | Graph solver: {}",
        if result.reachability.exact_graph {
            "exact edge-conditioned"
        } else {
            "simulated on dense subgraphs (* rows are estimates, about ±0.3%)"
        }
    ));
    ui.label(format!(
        "Hop reliability model · {}",
        result.config.prob_model.describe()
    ));
}

fn show_nodes_tab(ui: &mut egui::Ui, result: &PacketDeliveryUiResult) {
    let rows = &result.reachability.node_rows;
    if rows.is_empty() {
        ui.label("No enabled non-marker nodes in network snapshot.");
        return;
    }
    let page_id = egui::Id::new("pd_nodes_page");
    let indices = analysis_result_page(ui, page_id, rows.len());
    egui::Grid::new("pd_nodes_grid")
        .striped(true)
        .show(ui, |ui| {
            ui.strong("Node");
            ui.strong("Role");
            ui.strong("Direct Margin");
            ui.strong("Direct p0");
            ui.strong("Total RX P");
            ui.strong("Min Hops");
            ui.end_row();
            for row in &rows[indices] {
                ui.label(if row.is_origin_node {
                    format!("{} (Origin)", row.display_name)
                } else {
                    row.display_name.clone()
                });
                ui.label(if row.can_relay { "Relays" } else { "RX only" });
                ui.label(
                    row.direct_margin_db
                        .map_or_else(|| "—".to_string(), |m| format!("{m:+.1} dB")),
                );
                ui.label(format!("{:.1}%", row.direct_ingress_prob * 100.0));
                ui.label(format!(
                    "{:.1}%{}",
                    row.total_rx_prob * 100.0,
                    if row.exact_reachability { "" } else { "*" }
                ));
                ui.label(
                    row.best_hop_count
                        .map_or_else(|| "—".to_string(), |h| h.to_string()),
                );
                ui.end_row();
            }
        });
}

fn show_repeaters_tab(ui: &mut egui::Ui, result: &PacketDeliveryUiResult) {
    if let Some(pt) = &result.point_outcome {
        if pt.repeater_rows.is_empty() {
            ui.label("No reachable repeaters cover the network for this target.");
            return;
        }
        let page_id = egui::Id::new("pd_pt_repeaters_page");
        let indices = analysis_result_page(ui, page_id, pt.repeater_rows.len());
        egui::Grid::new("pd_pt_repeaters_grid")
            .striped(true)
            .show(ui, |ui| {
                ui.strong("Repeater");
                ui.strong("Node P");
                ui.strong("TX Margin");
                ui.strong("Hop p");
                ui.strong("Contribution");
                ui.end_row();
                for row in &pt.repeater_rows[indices] {
                    ui.label(&row.display_name);
                    ui.label(format!("{:.1}%", row.repeater_rx_prob * 100.0));
                    ui.label(
                        row.tx_margin_db
                            .map_or_else(|| "—".to_string(), |m| format!("{m:+.1} dB")),
                    );
                    ui.label(format!("{:.1}%", row.link_prob * 100.0));
                    ui.label(format!("{:.1}%", row.combined_contribution * 100.0));
                    ui.end_row();
                }
            });
        return;
    }

    if let Some(hex) = &result.hex_summary {
        if hex.repeater_summaries.is_empty() {
            ui.label("No reachable repeaters covered any hexels in this scope.");
            return;
        }
        let page_id = egui::Id::new("pd_hex_repeaters_page");
        let indices = analysis_result_page(ui, page_id, hex.repeater_summaries.len());
        egui::Grid::new("pd_hex_repeaters_grid")
            .striped(true)
            .show(ui, |ui| {
                ui.strong("Repeater");
                ui.strong("Node P");
                ui.strong("Hexels");
                ui.strong("Mean Contrib");
                ui.strong("Max Contrib");
                ui.end_row();
                for row in &hex.repeater_summaries[indices] {
                    ui.label(&row.display_name);
                    ui.label(format!("{:.1}%", row.repeater_rx_prob * 100.0));
                    ui.label(row.hexels_covered.to_string());
                    ui.label(format!("{:.2}%", row.mean_contribution * 100.0));
                    ui.label(format!("{:.1}%", row.max_contribution * 100.0));
                    ui.end_row();
                }
            });
    }
}

fn apply_system_template_to_profile(
    profile: &mut NodeProfile,
    sys: Option<&crate::graph::models::SystemProfile>,
) {
    if let Some(s) = sys {
        profile.system_id = Some(s.id.clone());
        profile.tx_power_dbm = Some(s.tx_power_dbm);
        profile.rx_sensitivity_dbm = Some(s.rx_sensitivity_dbm);
        profile.antenna_gain_dbi = Some(s.antenna_gain_dbi);
        profile.antenna_height_agl = Some(s.antenna_height_agl);
        profile.system_loss_db = Some(s.system_loss_db);
    }
}

fn run_packet_delivery_worker(mut inputs: WorkerInputs) {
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
            let target_rx = inputs
                .target_point_resolved
                .clone()
                .expect("SingleTargetPoint always carries target_point_resolved");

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

                let population = Arc::clone(&inputs.population_manager);
                std::thread::spawn(move || {
                    run.run_packet_delivery(cov_tx, &population);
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
                                        "Stage 3/3: Computing repeater coverage ({}/{})...",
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
                &reachability.repeater_probs,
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
fn accumulate_coverage_hexes(collected: &mut Vec<HexCell>, mut chunk: Vec<HexCell>) {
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

fn point_repeaters(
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

pub(crate) fn build_csv_report(
    reachability: &RelayReachabilityResult,
    point_outcome: Option<&PointDeliveryOutcome>,
    hex_summary: Option<&HexelDeliverySummary>,
) -> String {
    let mut out = String::new();
    out.push_str("section,name,node_id,can_relay,direct_margin_db,direct_p0_pct,total_rx_pct,min_hops,link_prob_pct,contribution_pct,hexels_covered,exact_reachability\n");
    for row in &reachability.node_rows {
        let margin = row
            .direct_margin_db
            .map_or_else(String::new, |m| format!("{m:.2}"));
        let hops = row
            .best_hop_count
            .map_or_else(String::new, |h| h.to_string());
        out.push_str(&format!(
            "node,{},{},{},{},{:.2},{:.2},{},,,,{}\n",
            csv_escape(&row.display_name),
            row.node_id,
            row.can_relay,
            margin,
            row.direct_ingress_prob * 100.0,
            row.total_rx_prob * 100.0,
            hops,
            row.exact_reachability,
        ));
    }
    if let Some(pt) = point_outcome {
        for r in &pt.repeater_rows {
            let margin = r
                .tx_margin_db
                .map_or_else(String::new, |m| format!("{m:.2}"));
            out.push_str(&format!(
                "point_repeater,{},{},true,{},,{:.2},,{:.2},{:.2},,\n",
                csv_escape(&r.display_name),
                r.node_id,
                margin,
                r.repeater_rx_prob * 100.0,
                r.link_prob * 100.0,
                r.combined_contribution * 100.0
            ));
        }
    }
    if let Some(hex) = hex_summary {
        for r in &hex.repeater_summaries {
            out.push_str(&format!(
                "hex_repeater,{},{},true,,,{:.2},,,{:.2},{},\n",
                csv_escape(&r.display_name),
                r.node_id,
                r.repeater_rx_prob * 100.0,
                r.mean_contribution * 100.0,
                r.hexels_covered
            ));
        }
    }
    out
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

#[derive(Serialize)]
struct JsonReport<'a> {
    scope: String,
    origin_name: String,
    origin_coords: (f64, f64),
    origin_tx_power_dbm: f64,
    origin_gain_dbi: f64,
    origin_height_agl_m: f64,
    target_point: Option<(f64, f64, String)>,
    topology_revision: u64,
    frequency_mhz: f64,
    minimum_margin_db: f32,
    minimum_success_prob: f32,
    hop_probability_model: String,
    exact_graph: bool,
    assumptions: JsonAssumptions<'a>,
    duration_ms: u64,
    warnings: Vec<String>,
    point_combined_prob: Option<f64>,
    point_via_repeaters_prob: Option<f64>,
    point_direct_prob: Option<f64>,
    point_exact_reachability: Option<bool>,
    hex_total_evaluated: Option<usize>,
    hex_reached: Option<usize>,
    hex_mean_prob_all: Option<f64>,
    hex_mean_prob_reached: Option<f64>,
    hex_median_prob: Option<f64>,
    hex_unavailable: Option<usize>,
    nodes: Vec<JsonNodeRow>,
}

#[derive(Serialize)]
struct JsonAssumptions<'a> {
    direction: &'static str,
    final_delivery_model: &'static str,
    hop_model: SuccessProbabilityModel,
    origin_node_id: Option<NodeId>,
    target_node_id: Option<NodeId>,
    origin_radio: &'a ResolvedNodeProfile,
    target_radio: &'a ResolvedNodeProfile,
    target_radio_source: &'static str,
    include_direct_path: Option<bool>,
    target_circle: Option<(f64, f64, f64)>,
    requested_grid_radius_m: Option<f64>,
    effective_grid_radius_m: Option<f64>,
    default_coverage_range_m: Option<f64>,
    propagation: &'a PropagationSettings,
    land_cover: &'a LandCoverConfig,
    ambient_noise: &'a AmbientNoiseConfig,
}

#[derive(Serialize)]
struct JsonNodeRow {
    node_id: NodeId,
    name: String,
    can_relay: bool,
    direct_ingress_prob: f32,
    total_rx_prob: f32,
    best_hop_count: Option<usize>,
    exact_reachability: bool,
}

fn build_json_report(
    inputs: &WorkerInputs,
    reachability: &RelayReachabilityResult,
    point_outcome: Option<&PointDeliveryOutcome>,
    hex_summary: Option<&HexelDeliverySummary>,
    warnings: &[String],
    duration_ms: u64,
) -> String {
    let config = &inputs.config;
    let point_scope = config.scope == PacketDeliveryScope::SingleTargetPoint;
    let report = JsonReport {
        scope: config.scope.label().to_string(),
        origin_name: config.origin.display_name().to_string(),
        origin_coords: config.origin_coords,
        origin_tx_power_dbm: config.origin_tx_power_dbm,
        origin_gain_dbi: config.origin_gain_dbi,
        origin_height_agl_m: config.origin_height_agl_m,
        target_point: config.target_point.clone(),
        topology_revision: config.topology_revision,
        frequency_mhz: config.frequency_mhz,
        minimum_margin_db: config.minimum_margin_db,
        minimum_success_prob: config.minimum_success_prob,
        hop_probability_model: config.prob_model.describe(),
        exact_graph: reachability.exact_graph,
        assumptions: JsonAssumptions {
            direction: "one_way",
            final_delivery_model: if point_scope {
                "shared_link_conditioning"
            } else {
                "independent_repeater_estimate"
            },
            hop_model: config.prob_model,
            origin_node_id: match config.origin {
                PacketOriginInput::ExistingNode { node_id, .. } => Some(node_id),
                PacketOriginInput::VirtualMapPoint { .. } => None,
            },
            target_node_id: config.target_node_id,
            origin_radio: &inputs.origin_resolved,
            target_radio: inputs
                .target_point_resolved
                .as_ref()
                .unwrap_or(&inputs.coverage_test_receiver),
            target_radio_source: if config.target_node_id.is_some() {
                "existing_node"
            } else if config.used_coverage_test_radio {
                "coverage_test_radio"
            } else {
                "custom"
            },
            include_direct_path: point_scope.then_some(config.include_direct_path),
            target_circle: config.circle,
            requested_grid_radius_m: config.requested_grid_radius_m,
            effective_grid_radius_m: hex_summary.map(|hex| hex.grid_resolution_m),
            default_coverage_range_m: (!point_scope).then_some(config.coverage_range_m),
            propagation: &config.propagation,
            land_cover: &config.land_cover,
            ambient_noise: &config.ambient_noise,
        },
        duration_ms,
        warnings: warnings.to_vec(),
        point_combined_prob: point_outcome.map(|p| p.combined_prob),
        point_via_repeaters_prob: point_outcome.map(|p| p.prob_via_repeaters),
        point_direct_prob: point_outcome.and_then(|p| p.direct_prob),
        point_exact_reachability: point_outcome.map(|p| p.exact_point_reachability),
        hex_total_evaluated: hex_summary.map(|h| h.total_evaluated_hexes),
        hex_reached: hex_summary.map(|h| h.reached_hexes),
        hex_mean_prob_all: hex_summary.map(|h| h.mean_prob_all),
        hex_mean_prob_reached: hex_summary.and_then(|h| h.mean_prob_reached),
        hex_median_prob: hex_summary.and_then(|h| h.median_prob_all),
        hex_unavailable: hex_summary.map(|h| h.bands.unavailable_offline),
        nodes: reachability
            .node_rows
            .iter()
            .map(|row| JsonNodeRow {
                node_id: row.node_id,
                name: row.display_name.clone(),
                can_relay: row.can_relay,
                direct_ingress_prob: row.direct_ingress_prob,
                total_rx_prob: row.total_rx_prob,
                best_hop_count: row.best_hop_count,
                exact_reachability: row.exact_reachability,
            })
            .collect(),
    };
    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::packet_delivery::NodeDeliveryRow;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn packet_probability_overlay_needs_opt_in_and_matching_open_result() {
        let mesh = MeshNetwork::new();
        let temp = tempfile::tempdir().unwrap();
        let terrain = Arc::new(TerrainManager::with_config(
            Some(temp.path().to_path_buf()),
            Default::default(),
        ));
        let mut state = PacketDeliveryState {
            open: true,
            scope: PacketDeliveryScope::TargetCircle,
            ..Default::default()
        };
        state.set_origin_point(47.0, -122.0);
        state.set_circle(47.02, -122.0, 500.0);
        let circle = state.display_circle();
        let context = PacketDeliveryContext {
            mesh: &mesh,
            terrain: &terrain,
            worldcover_revision: 0,
            population_identity: [0; 32],
            propagation: &PropagationSettings::default(),
            coverage_range_m: 500.0,
            land_cover: &LandCoverConfig::default(),
            test_node: &default_test_node(),
        };
        let summary = evaluate_hexel_delivery(
            &[],
            50.0,
            &HashMap::new(),
            &HashMap::new(),
            &HexelDeliveryOptions {
                prob_model: state.probability_model(),
                minimum_margin_db: 0.0,
                minimum_success_prob: 0.0,
                circle,
            },
            &CancellationToken::new(),
        )
        .unwrap();
        assert!(!summary.overlay_cells.is_empty());
        state.publish_result(PacketDeliveryUiResult {
            config: PacketDeliveryRunConfig {
                scope: state.scope,
                topology_revision: mesh.topology_revision(),
                terrain: Arc::downgrade(&terrain),
                terrain_revision: terrain.configuration_revision(),
                worldcover_revision: context.worldcover_revision,
                population_identity: context.population_identity,
                propagation: PropagationSettings::default(),
                frequency_mhz: mesh.frequency_mhz,
                minimum_margin_db: 0.0,
                minimum_success_prob: 0.0,
                prob_model: state.probability_model(),
                origin: PacketOriginInput::VirtualMapPoint {
                    lat: 47.0,
                    lon: -122.0,
                    display_name: "Origin".into(),
                },
                origin_coords: (47.0, -122.0),
                origin_tx_power_dbm: 22.0,
                origin_gain_dbi: 0.0,
                origin_height_agl_m: 1.5,
                target_point: None,
                target_node_id: None,
                circle,
                include_direct_path: true,
                coverage_range_m: 500.0,
                land_cover: LandCoverConfig::default(),
                ambient_noise: AmbientNoiseConfig::default(),
                used_coverage_test_radio: true,
                captured_test_node: context.test_node.clone(),
                virtual_origin_radio: state.virtual_origin_radio().cloned(),
                custom_target_radio: state.custom_target_radio().cloned(),
                requested_grid_radius_m: state.requested_grid_radius_m(),
            },
            ingress: Vec::new(),
            reachability: RelayReachabilityResult {
                node_rows: Vec::new(),
                repeater_probs: HashMap::new(),
                exact_graph: true,
            },
            point_outcome: None,
            hex_summary: Some(summary),
            routes: None,
            warnings: Vec::new(),
            duration_ms: 0,
            csv_report: Arc::new(String::new()),
            json_report: Arc::new(String::new()),
        });
        assert!(state.active_overlay(context).is_none());
        state.show_overlay = true;
        assert!(state.active_overlay(context).is_some());
        let other_terrain = Arc::new((*terrain).clone());
        assert!(
            state
                .active_overlay(PacketDeliveryContext {
                    terrain: &other_terrain,
                    ..context
                })
                .is_none()
        );
        state.minimum_margin_db = 3.0;
        assert!(
            state.active_overlay(context).is_none(),
            "changed fade-margin cutoff"
        );
        state.minimum_margin_db = 0.0;
        state.minimum_success_percent = 20.0;
        assert!(
            state.active_overlay(context).is_none(),
            "changed minimum hop success"
        );
        state.minimum_success_percent = 0.0;
        let original_radio = state.origin_radio.clone();
        state.origin_radio.tx_power_dbm = Some(10.0);
        assert!(
            state.active_overlay(context).is_none(),
            "changed origin radio"
        );
        state.origin_radio = original_radio;
        state.use_coverage_test_radio_for_target = false;
        assert!(
            state.active_overlay(context).is_none(),
            "changed target radio source"
        );
        state.use_coverage_test_radio_for_target = true;
        state.hex_resolution_m = 100.0;
        assert!(
            state.active_overlay(context).is_none(),
            "changed coverage grid"
        );
        state.hex_resolution_m = 50.0;
        assert!(state.active_overlay(context).is_some());

        state.scope = PacketDeliveryScope::SingleTargetPoint;
        assert!(state.active_overlay(context).is_none());
        state.scope = PacketDeliveryScope::TargetCircle;
        state.set_circle(47.02, -122.0, 1000.0);
        assert!(state.active_overlay(context).is_none());
        state.set_circle(47.02, -122.0, 500.0);
        state.close_window();
        assert!(state.active_overlay(context).is_none());
        assert!(state.last_result.is_some());
        assert!(state.display_circle().is_some());
        state.open = true;
        assert!(state.active_overlay(context).is_none());
        state.show_overlay = true;
        state.clear_test_points();
        assert!(state.active_overlay(context).is_none());
        assert!(state.last_result.is_none());
        assert!(!state.prefill_pending);
    }

    #[test]
    fn point_repeaters_exclude_the_direct_origin_and_target() {
        let reachability = RelayReachabilityResult {
            repeater_probs: HashMap::from([(1, 1.0), (2, 0.75), (3, 0.5)]),
            node_rows: [(1, 1.0), (2, 0.75), (3, 0.5), (4, 0.0)]
                .into_iter()
                .map(|(node_id, total_rx_prob)| NodeDeliveryRow {
                    node_id,
                    node_ix: 0,
                    display_name: format!("Relay {node_id}"),
                    node_type: NodeType::Repeater,
                    can_relay: true,
                    is_origin_node: node_id == 1,
                    direct_ingress_prob: 0.0,
                    total_rx_prob,
                    direct_margin_db: None,
                    direct_distance_m: 0.0,
                    best_hop_count: Some(2),
                    exact_reachability: true,
                })
                .collect(),
            exact_graph: true,
        };
        assert_eq!(
            point_repeaters(&reachability, Some(1), Some(3)),
            [(2, 0.75), (4, 0.0)]
        );
    }

    #[test]
    fn changing_scope_or_endpoint_mode_disarms_inactive_map_tools() {
        let mut state = PacketDeliveryState {
            open: true,
            scope: PacketDeliveryScope::SingleTargetPoint,
            map_interaction: PacketMapInteraction::PickTargetPoint,
            ..Default::default()
        };
        assert_eq!(
            state.active_map_interaction(),
            PacketMapInteraction::PickTargetPoint
        );
        state.scope = PacketDeliveryScope::NetworkWide;
        assert_eq!(state.active_map_interaction(), PacketMapInteraction::None);
        assert!(!state.accepts_paste(PasteTarget::TargetPoint));
        state.map_interaction = PacketMapInteraction::PickOrigin;
        state.origin_mode = EndpointMode::ExistingNode;
        assert_eq!(state.active_map_interaction(), PacketMapInteraction::None);
        state.scope = PacketDeliveryScope::TargetCircle;
        state.map_interaction = PacketMapInteraction::DrawTargetCircle {
            center: None,
            dragging: false,
        };
        assert_ne!(state.active_map_interaction(), PacketMapInteraction::None);
        state.close_window();
        assert_eq!(state.active_map_interaction(), PacketMapInteraction::None);
    }

    #[test]
    fn streamed_coverage_chunks_are_all_kept_after_the_empty_finish_update() {
        let cell = |lat: f64| HexCell {
            polygon: vec![(lat, -122.0), (lat, -121.99), (lat + 0.01, -122.0)],
            color_rgba: (0, 0, 0, 0),
            snr_db: 0.0,
            unavailable_offline: false,
            best_unit: None,
        };
        // A coverage run streams chunks, then finishes with no cells of its own.
        let updates = [
            vec![cell(47.0), cell(47.1)],
            vec![cell(47.2)],
            Vec::new(), // finishing update
        ];
        let mut collected = Vec::new();
        for chunk in updates {
            accumulate_coverage_hexes(&mut collected, chunk);
        }
        assert_eq!(collected.len(), 3);
        assert_eq!(collected[2].polygon[0].0, 47.2);
    }

    #[test]
    fn packet_worker_disconnect_ends_the_run() {
        let (sender, receiver) = mpsc::channel();
        let mut state = PacketDeliveryState {
            running: true,
            progress: Some((1, 2)),
            rx: Some(receiver),
            cancel: Some(CancellationToken::new()),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        state.poll_worker(&ctx);
        assert!(state.running);
        drop(sender);
        state.poll_worker(&ctx);
        assert!(!state.running);
        assert!(state.error.is_some());
        assert!(state.progress.is_none());
        assert!(state.rx.is_none());
    }

    #[test]
    fn clearing_packet_test_points_cancels_inflight_work_and_preserves_settings() {
        let mut state = PacketDeliveryState {
            maximum_success_percent: 96.0,
            scope: PacketDeliveryScope::TargetCircle,
            origin_node_id: Some(1),
            target_node_id: Some(2),
            running: true,
            show_overlay: true,
            ..Default::default()
        };
        state.set_origin_point(47.0, -122.0);
        state.set_target_point(47.01, -122.0);
        state.set_circle(47.02, -122.0, 500.0);
        state.map_interaction = PacketMapInteraction::PickTargetPoint;
        let token = CancellationToken::new();
        state.cancel = Some(token.clone());
        state.cov_cancel_flag.store(7, Ordering::Relaxed);
        let (run_tx, run_rx) = mpsc::channel();
        state.rx = Some(run_rx);
        let (paste_tx, paste_rx) = mpsc::channel();
        state.clipboard_paste_rx = Some(paste_rx);

        state.clear_test_points();
        assert!(token.is_canceled());
        assert_eq!(state.cov_cancel_flag.load(Ordering::Relaxed), 0);
        assert!(run_tx.send(PacketWorkerMessage::Canceled).is_err());
        assert!(
            paste_tx
                .send((PasteTarget::Origin, Ok((47.0, -122.0))))
                .is_err()
        );
        assert!(state.parsed_origin_point().is_err());
        assert!(state.parsed_target_point().is_err());
        assert!(state.parsed_circle().is_err());
        assert_eq!(state.origin_node_id, None);
        assert_eq!(state.target_node_id, None);
        assert_eq!(state.map_interaction, PacketMapInteraction::None);
        assert!(!state.show_overlay);
        assert!(!state.running);
        assert_eq!(state.maximum_success_percent, 96.0);
        assert_eq!(state.scope, PacketDeliveryScope::TargetCircle);
    }

    #[test]
    fn packet_delivery_default_limits_high_margin_hops() {
        use crate::analysis::builder::build_snapshot;
        use crate::graph::models::DirectedLink;

        let model = PacketDeliveryState::default().probability_model();
        let mut mesh = MeshNetwork::new();
        for id in [1, 2] {
            mesh.add_node(NodeProfile {
                id,
                ..Default::default()
            });
        }
        mesh.add_link(DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 70.0,
            snr_db: 35.0,
            rsl_dbm: -55.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let (snapshot, _) = build_snapshot(
            &mesh,
            &SnapshotOptions {
                success_model: model,
                ..Default::default()
            },
        );
        let endpoint_hop = f64::from(hop_probability(model, 35.0, 0.0));
        let mesh_hop = f64::from(snapshot.edges[0].success_probability);
        assert!((endpoint_hop * mesh_hop * endpoint_hop - 0.970299).abs() < 1e-6);
        assert_eq!(hop_probability(model, 3.0, 0.0), 0.5);
    }

    #[test]
    fn state_coordinate_and_circle_helpers_round_trip() {
        let mut state = PacketDeliveryState::default();
        state.set_origin_point(47.60621, -122.33207);
        let (olat, olon) = state.parsed_origin_point().unwrap();
        assert!((olat - 47.60621).abs() < 1e-5);
        assert!((olon - -122.33207).abs() < 1e-5);

        state.set_circle(47.62, -122.35, 1500.0);
        let (clat, clon, rad) = state.parsed_circle().unwrap();
        assert!((clat - 47.62).abs() < 1e-5);
        assert!((clon - -122.35).abs() < 1e-5);
        assert!((rad - 1500.0).abs() < 1e-3);
    }

    #[test]
    fn csv_report_escapes_names_and_emits_sections() {
        let reach = RelayReachabilityResult {
            node_rows: vec![NodeDeliveryRow {
                node_ix: 0,
                node_id: 7,
                display_name: "Ridge, Peak \"A\"".to_string(),
                node_type: NodeType::Repeater,
                can_relay: true,
                is_origin_node: false,
                direct_ingress_prob: 0.75,
                total_rx_prob: 0.85,
                direct_margin_db: Some(4.2),
                direct_distance_m: 1200.0,
                best_hop_count: Some(1),
                exact_reachability: true,
            }],
            repeater_probs: HashMap::from([(7, 0.85)]),
            exact_graph: true,
        };
        let csv = build_csv_report(&reach, None, None);
        assert!(csv.contains("\"Ridge, Peak \"\"A\"\"\""));
        assert!(csv.contains("85.00"));
    }

    #[test]
    fn scope_tooltips_and_guide_route_are_populated() {
        for scope in [
            PacketDeliveryScope::NetworkWide,
            PacketDeliveryScope::SingleTargetPoint,
            PacketDeliveryScope::TargetCircle,
        ] {
            assert!(!scope.tooltip().trim().is_empty());
        }
        let ctx = egui::Context::default();
        let mut state = PacketDeliveryState::default();
        ctx.run_test_frame(egui::RawInput::default(), |ui| {
            show_target_rx_radio_controls(ui, &mut state);
        });
    }

    #[test]
    fn packet_route_panes_render_ranked_and_filter_from_either_side() {
        use crate::analysis::fixtures::{SnapshotBuilder, any_link};
        use crate::analysis::packet_delivery::routes::{PacketRouteHop, RouteExit};

        let cancel = CancellationToken::new();
        let graph = PacketRouteGraph::new(
            &SnapshotBuilder::with_nodes(0).build(),
            &any_link(),
            &RelayReachabilityResult {
                node_rows: Vec::new(),
                repeater_probs: HashMap::new(),
                exact_graph: true,
            },
            None,
            &[],
            &[] as &[RouteExit],
            &cancel,
        )
        .unwrap();
        let endpoint = |node_id, name: &str, probability| RouteEndpoint {
            node_id,
            name: name.to_owned(),
            hop_probability: 0.9,
            delivery_probability: probability,
        };
        let path = |repeaters, label: &str, probability| {
            Arc::new(PacketRoute {
                repeaters,
                label: label.to_owned(),
                probability,
                target: (47.0, -122.0),
                hops: vec![
                    PacketRouteHop {
                        margin_db: 8.0,
                        probability: 0.9
                    };
                    3
                ],
            })
        };
        let routes = PacketRoutes {
            graph: Arc::new(graph),
            entries: vec![
                endpoint(1, "North Ridge", 0.72),
                endpoint(2, "South Ridge", 0.50),
            ],
            exits: vec![
                endpoint(3, "East Hill", 0.72),
                endpoint(4, "West Hill", 0.50),
            ],
            all: PacketRouteList {
                paths: vec![
                    path(vec![1, 3], "North Ridge → East Hill", 0.72),
                    path(vec![2, 4], "South Ridge → West Hill", 0.50),
                ],
                direct: Some(path(Vec::new(), "Direct delivery", 0.98)),
                limited: false,
            },
        };
        let mut mesh = MeshNetwork::new();
        for (id, full, short) in [
            (1, "North Ridge", "NRdg"),
            (2, "South Ridge", "SRdg"),
            (3, "East Hill", "EHill"),
            (4, "West Hill", "WHill"),
        ] {
            mesh.add_node(NodeProfile {
                id,
                name: full.into(),
                shortname: Some(short.into()),
                ..Default::default()
            });
        }
        let shortname = ShortnameSettings::default();
        let ctx = egui::Context::default();
        let mut selection = RouteSelection::default();
        let mut render = |events| {
            ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(750.0, 400.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        show_routes_tab(
                            ui,
                            &routes,
                            &mut selection,
                            PacketDeliveryScope::SingleTargetPoint,
                            RouteNames {
                                mesh: &mesh,
                                settings: &shortname,
                            },
                        );
                    });
                },
            )
        };
        let label_pos = |output: &egui::FullOutput, label: &str| {
            output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some(text.pos + egui::vec2(4.0, 4.0))
                }
                _ => None,
            })
        };
        let click = |pos| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        render(Vec::new());
        let frame = render(Vec::new());
        let x = |label| label_pos(&frame, label).unwrap().x;
        assert!(
            x("Entry repeaters") < x("Between paths") && x("Between paths") < x("Exit repeaters")
        );
        assert!(
            x("Exit repeaters") - x("Between paths")
                > 1.75 * (x("Between paths") - x("Entry repeaters"))
        );
        assert!(frame.shapes.iter().any(|shape| matches!(
            &shape.shape, egui::Shape::Text(text)
                if text.galley.text() == "  72%  NRdg → EHill"
                    && text.galley.job.sections[0].format.font_id.family == egui::FontFamily::Monospace
        )));
        assert!(label_pos(&frame, "  98%  Direct delivery").is_some());
        let south = label_pos(&frame, "  50%  SRdg").unwrap();
        render(click(south));
        let filtered = render(Vec::new());
        assert!(label_pos(&filtered, "  72%  NRdg → EHill").is_none());
        assert!(label_pos(&filtered, "  50%  SRdg → WHill").is_some());
        assert!(label_pos(&filtered, "  98%  Direct delivery").is_none());
        let east = label_pos(&filtered, "  72%  EHill").unwrap();
        render(click(east));
        let filtered = render(Vec::new());
        assert!(label_pos(&filtered, "No matching delivery paths.").is_some());
    }
}
