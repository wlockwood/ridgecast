//! Workbench state, endpoint selection, and result validity.

use super::routes::RouteSelection;
use super::{
    ClipboardPasteMessage, EndpointMode, PacketDeliveryContext, PacketDeliveryScope,
    PacketDeliveryUiResult, PacketMapInteraction, PacketResultTab, PacketWorkerMessage,
    PasteTarget,
};
use crate::analysis::builder::SuccessProbabilityModel;
use crate::analysis::jobs::CancellationToken;
use crate::analysis::packet_delivery::PacketOriginInput;
use crate::analysis::packet_delivery::routes::PacketRoute;
use crate::app::coverage_mesh::CoverageMeshSlot;
use crate::app::coverage_workspace::default_test_node;
use crate::app::ui::coordinates::parse_dialog_coordinates;
use crate::graph::models::{NodeId, NodeProfile, NodeType};
use crate::graph::routing::MeshNetwork;
use crate::jobs::HexCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};

pub(crate) struct PacketDeliveryState {
    pub(super) simulation: super::simulation::SimulationState,
    /// Temporarily simplify the map without changing saved layer preferences.
    pub(crate) traffic_focus: bool,
    pub(crate) open: bool,
    pub(super) prefill_pending: bool,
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
    pub(super) maximum_success_percent: f32,
    pub(crate) logistic_midpoint_db: f32,
    pub(crate) logistic_steepness: f32,

    // Map interaction & overlay
    pub(crate) map_interaction: PacketMapInteraction,
    pub(super) show_overlay: bool,
    pub(super) show_route: bool,
    pub(crate) overlay_mesh: CoverageMeshSlot,
    pub(super) route_selection: RouteSelection,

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
    pub(super) clipboard_copy_rx: Option<mpsc::Receiver<Result<(), String>>>,
    pub(super) clipboard_paste_rx: Option<mpsc::Receiver<ClipboardPasteMessage>>,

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
            simulation: Default::default(),
            traffic_focus: false,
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
    pub(crate) fn active_map_interaction(&self) -> PacketMapInteraction {
        let active = self.open
            && match self.map_interaction {
                PacketMapInteraction::None => false,
                PacketMapInteraction::PickOrigin => {
                    !self.traffic_active() && self.origin_mode == EndpointMode::VirtualMapPoint
                }
                PacketMapInteraction::PickTargetPoint => {
                    !self.traffic_active()
                        && self.scope == PacketDeliveryScope::SingleTargetPoint
                        && self.target_mode == EndpointMode::VirtualMapPoint
                }
                PacketMapInteraction::DrawTargetCircle { .. } => {
                    !self.traffic_active() && self.scope == PacketDeliveryScope::TargetCircle
                }
                PacketMapInteraction::PickTrafficSender
                | PacketMapInteraction::PickTrafficRecipient => {
                    self.traffic_active()
                        && !self.simulation.results
                        && self.simulation.history.is_none()
                        && self.simulation.cancel.is_none()
                }
            };
        if active {
            self.map_interaction
        } else {
            PacketMapInteraction::None
        }
    }

    pub(super) fn accepts_paste(&self, target: PasteTarget) -> bool {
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

    pub(super) fn probability_model(&self) -> SuccessProbabilityModel {
        SuccessProbabilityModel::FadeMarginLogisticWithCeiling {
            midpoint_db: self.logistic_midpoint_db,
            steepness: self.logistic_steepness.max(0.05),
            ceiling: self.maximum_success_percent / 100.0,
        }
    }

    pub(super) fn minimum_success_probability(&self) -> f32 {
        (self.minimum_success_percent / 100.0).clamp(0.0, 1.0)
    }

    pub(super) fn virtual_origin_radio(&self) -> Option<&NodeProfile> {
        (self.origin_mode == EndpointMode::VirtualMapPoint).then_some(&self.origin_radio)
    }

    pub(super) fn uses_virtual_target(&self) -> bool {
        self.scope != PacketDeliveryScope::SingleTargetPoint
            || self.target_mode == EndpointMode::VirtualMapPoint
    }

    pub(super) fn uses_coverage_test_radio(&self) -> bool {
        self.uses_virtual_target() && self.use_coverage_test_radio_for_target
    }

    pub(super) fn custom_target_radio(&self) -> Option<&NodeProfile> {
        (self.uses_virtual_target() && !self.use_coverage_test_radio_for_target)
            .then_some(&self.target_radio)
    }

    pub(super) fn requested_grid_radius_m(&self) -> Option<f64> {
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

    pub(super) fn poll_worker(&mut self, ctx: &egui::Context) {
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

    pub(super) fn fail_run(&mut self, error: String) {
        self.cancel_run();
        self.status = format!("Failed: {error}");
        self.error = Some(error);
    }

    pub(super) fn cancel_run(&mut self) {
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

    pub(in crate::app) fn close_window(&mut self) {
        if self.simulation.live.is_some() {
            self.simulation.stop();
        }
        self.open = false;
        self.map_interaction = PacketMapInteraction::None;
        self.hide_probability_overlay();
    }

    /// Stops a running traffic study and returns the window to Packet Delivery.
    pub(in crate::app) fn close_traffic(&mut self) {
        self.simulation.stop();
        self.close_window();
        self.simulation.active = false;
    }

    pub(super) fn clear_test_points(&mut self) {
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

    pub(in crate::app) fn reset_for_document(&mut self) {
        self.simulation = Default::default();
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

    pub(super) fn publish_result(&mut self, result: PacketDeliveryUiResult) {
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
        (self.open
            && !self.simulation.active
            && !self.running
            && self.matches_result(result, context))
        .then_some(result)
    }

    pub(super) fn available_overlay(
        &self,
        context: PacketDeliveryContext<'_>,
    ) -> Option<&Arc<Vec<HexCell>>> {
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

    pub(super) fn matches_result(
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

type TrafficHighlight = (super::simulation::trace::Highlight, Vec<NodeId>);

impl PacketDeliveryState {
    pub(crate) fn analytical_active(&self) -> bool {
        self.open && !self.simulation.active
    }

    pub(crate) fn traffic_active(&self) -> bool {
        self.open && self.simulation.active
    }

    pub(crate) fn open_traffic(&mut self, sender: Option<NodeId>, mesh: &MeshNetwork) {
        self.open = true;
        self.simulation.active = true;
        self.map_interaction = PacketMapInteraction::None;
        if let Some(id) = sender {
            self.pick_traffic_node(true, id, mesh);
        }
    }

    pub(crate) fn pick_traffic_node(&mut self, sender: bool, id: NodeId, mesh: &MeshNetwork) {
        if !self.traffic_active() || self.simulation.cancel.is_some() {
            return;
        }
        let sim = &mut self.simulation;
        if mesh
            .get_node(id)
            .is_some_and(super::simulation::participant)
        {
            sim.history = None;
            sim.results = false;
            sim.draft.set_endpoint(sender, id);
            self.map_interaction = PacketMapInteraction::None;
        } else {
            sim.status =
                "Choose an enabled radio. Markers and disabled radios cannot send or receive."
                    .into();
        }
    }

    pub(crate) fn traffic_endpoints(&self, mesh: &MeshNetwork) -> Vec<(NodeId, bool)> {
        let sim = &self.simulation;
        if !self.traffic_active() || sim.history.is_some() {
            return vec![];
        }
        let draft = if sim.results {
            if sim.rf_changed {
                return vec![];
            }
            let Some(case) = sim
                .visible
                .as_ref()
                .and_then(|study| study.local.as_ref())
                .and_then(|local| local.cases.get(sim.cursor.variant))
            else {
                return vec![];
            };
            if !case.project.matches_project(mesh) {
                return vec![];
            }
            &case.project.draft
        } else {
            &sim.draft
        };
        let mut endpoints = draft
            .senders
            .iter()
            .copied()
            .map(|id| (id, true))
            .chain(draft.target.map(|id| (id, false)))
            .filter(|&(id, _)| {
                mesh.get_node(id)
                    .is_some_and(super::simulation::participant)
            })
            .collect::<Vec<_>>();
        if let Some(group) = draft.group_stream {
            for (id, sender) in [(group.sender, true), (group.recipient, false)] {
                if let Some(id) = id
                    && mesh
                        .get_node(id)
                        .is_some_and(super::simulation::participant)
                    && !endpoints.contains(&(id, sender))
                {
                    endpoints.push((id, sender));
                }
            }
        }
        endpoints
    }

    pub(crate) fn traffic_highlight(&self, mesh: &MeshNetwork) -> Option<TrafficHighlight> {
        let sim = &self.simulation;
        if !self.traffic_active()
            || !sim.results
            || sim.history.is_some()
            || sim.rf_changed
            || sim.live.is_some()
        {
            return None;
        }
        let study = sim.visible.as_ref()?;
        let run = study.runs.get(sim.cursor.variant)?;
        let selected = &study.local.as_ref()?.cases.get(sim.cursor.variant)?.project;
        if !selected.matches_project(mesh) {
            return None;
        }
        Some((
            sim.cursor.highlight(run, sim.replay.as_ref())?,
            selected.nodes.iter().map(|node| node.id).collect(),
        ))
    }

    pub(crate) fn traffic_live(
        &self,
        mesh: &MeshNetwork,
    ) -> Option<super::simulation::live::LiveMap> {
        self.simulation
            .live
            .as_ref()
            .filter(|live| self.traffic_active() && live.matches(mesh))
            .map(|live| live.map())
    }
}
