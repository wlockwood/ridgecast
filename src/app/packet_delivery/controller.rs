//! Application commands, worker launch, and asynchronous clipboard handling.

use super::worker::{WorkerInputs, run_packet_delivery_worker};
use super::{
    EndpointMode, PacketDeliveryContext, PacketDeliveryRunConfig, PacketDeliveryScope, PasteTarget,
};
use crate::analysis::jobs::CancellationToken;
use crate::analysis::packet_delivery::{PacketOriginInput, effective_circle_hex_resolution_at};
use crate::app::RidgeCastApp;
use crate::graph::models::{NodeType, ResolvedNodeProfile};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, mpsc};

impl RidgeCastApp {
    pub(crate) fn packet_delivery_context(&self) -> PacketDeliveryContext<'_> {
        PacketDeliveryContext {
            mesh: &self.mesh,
            terrain: &self.terrain_manager,
            worldcover_revision: self.land_cover_manager.worldcover_configuration_revision(),
            population_identity: self.population_manager.source_identity(),
            propagation: &self.radio_settings.propagation_settings,
            coverage_range_m: self.coverage_settings.range_m,
            land_cover: &self.land_cover_config,
            test_node: &self.coverage_settings.test_node,
        }
    }

    pub(crate) fn open_packet_delivery_window(&mut self) {
        if self.packet_delivery.simulation.live.is_some() {
            self.packet_delivery.simulation.stop();
        }
        if self.packet_delivery.traffic_active() {
            self.packet_delivery.map_interaction = super::PacketMapInteraction::None;
        }
        self.packet_delivery.simulation.active = false;
        self.packet_delivery.open = true;
        if !std::mem::take(&mut self.packet_delivery.prefill_pending) {
            return;
        }
        // Prefill empty coordinates gently from visible map center or selected node for quick start.
        if self.packet_delivery.origin_lat_input.trim().is_empty()
            && self.packet_delivery.origin_lon_input.trim().is_empty()
        {
            if let Some(selected_id) = self
                .selection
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
        self.packet_delivery.simulation.poll(ctx);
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

        let coverage_test_receiver = self.coverage_settings.test_node.resolve(None);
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
            propagation: self.radio_settings.propagation_settings.clone(),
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
            coverage_range_m: self.coverage_settings.range_m,
            land_cover: self.land_cover_config.clone(),
            ambient_noise: self.mesh.config.ambient_noise.clone(),
            used_coverage_test_radio: self.packet_delivery.uses_coverage_test_radio(),
            captured_test_node: self.coverage_settings.test_node.clone(),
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
            coverage_range_m: self.coverage_settings.range_m,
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
            cache_mgr: self.coverage_display.cache_mgr.clone(),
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
            self.coverage_settings.test_node.clone()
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

    pub(super) fn start_clipboard_paste(&mut self, target: PasteTarget, ctx: &egui::Context) {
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

    pub(super) fn start_clipboard_copy(&mut self, text: Arc<String>, ctx: &egui::Context) {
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
}

impl super::simulation::SimulationState {
    pub fn poll(&mut self, ctx: &egui::Context) {
        if let Some(live) = &mut self.live {
            if !live.poll(ctx) {
                return;
            }
            self.live = None;
        }
        if let Some(rx) = &self.rx {
            match rx.try_recv() {
                Ok((generation, result)) => self.finish(generation, result),
                Err(mpsc::TryRecvError::Disconnected) => self.finish(
                    self.generation,
                    Err("Simulation worker disconnected.".into()),
                ),
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(150))
                }
            }
        }
        if let Some(replay) = &self.replay_job {
            match replay.rx.try_recv() {
                Ok(Ok(replay)) => {
                    self.replay_job = None;
                    self.cursor.stop_playback();
                    self.cursor.row = self
                        .visible
                        .as_ref()
                        .and_then(|study| study.runs.get(self.cursor.variant))
                        .map_or(0, |run| self.cursor.preferred_event(run, Some(&replay)));
                    self.replay = Some(replay);
                    self.status.clear();
                }
                Ok(Err(error)) => {
                    self.replay_job = None;
                    self.status = error;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.replay_job = None;
                    self.status = "Message replay worker disconnected.".into();
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(150))
                }
            }
        }
        if let Some(file) = &self.file {
            let result = match file.rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err("Study file worker disconnected.".into())
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(250));
                    return;
                }
            };
            self.file = None;
            match result {
                Ok(Some(study)) => {
                    self.reset_replay();
                    if let Some(old) = self.history.replace(Arc::new(study)) {
                        rayon::spawn(move || drop(old));
                    }
                    self.status.clear();
                }
                Ok(None) => {
                    self.status =
                        "Exported study without project identifiers or coordinates.".into()
                }
                Err(err) => self.status = err,
            }
        }
    }
}
