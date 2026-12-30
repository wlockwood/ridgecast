//! Desktop-application driving of the repeater-chain planner.
//!
//! The search itself lives in [`crate::repeater_path`]; this is the window, the
//! polling, and turning an accepted plan into nodes.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};

use eframe::egui;

use crate::app::ui::window_layout;
use crate::app::{NetworkCommand, RidgeCastApp};
use crate::engine::landcover::LandCoverClass;
use crate::graph::models::{NodeId, NodeProfile, NodeType};
pub use crate::repeater_path::*;

fn parse_placement_inputs(
    supplied_mode: bool,
    candidates_json: &str,
    exclusions_json: &str,
) -> Result<(RepeaterCandidateMode, Vec<RepeaterExclusionPolygon>), String> {
    let mode = if supplied_mode {
        let candidates = serde_json::from_str(candidates_json)
            .map_err(|error| format!("Invalid candidates JSON: {error}"))?;
        RepeaterCandidateMode::Supplied(candidates)
    } else {
        RepeaterCandidateMode::Corridor
    };
    let exclusions: Vec<RepeaterExclusionPolygon> = serde_json::from_str(exclusions_json)
        .map_err(|error| format!("Invalid exclusions JSON: {error}"))?;
    validate_candidate_inputs(&mode, &exclusions)?;
    Ok((mode, exclusions))
}

impl RidgeCastApp {
    fn selected_relay_template(&self) -> Option<crate::graph::models::ResolvedNodeProfile> {
        match self.repeater_path.relay_system_id.as_deref() {
            Some(id) => self
                .mesh
                .system_for_selection(id)
                .map(|system| relay_template(Some(system))),
            None => Some(relay_template(None)),
        }
    }

    /// Whether every input the plan was computed from still matches the live
    /// network: same two selected endpoints (profile and resolved radio), their
    /// systems, any marker-sourced candidates, frequency, and calculation
    /// settings. A stale plan must not be previewed or applied.
    fn repeater_plan_is_current(&self, plan: &RepeaterPathPlan) -> bool {
        self.repeater_path.document_epoch == Some(self.network_document.epoch)
            && self.site_placement_current(plan.placement.as_ref())
            && self.selected_relay_template().as_ref() == Some(&plan.template)
            && self.selection.selected_nodes.len() == 2
            && self.selection.selected_nodes.contains(&plan.source.id)
            && self.selection.selected_nodes.contains(&plan.target.id)
            && self.mesh.get_node(plan.source.id) == Some(&plan.source)
            && self.mesh.get_node(plan.target.id) == Some(&plan.target)
            && self.mesh.resolve_node(plan.source.id).as_ref() == Some(&plan.source_rf)
            && self.mesh.resolve_node(plan.target.id).as_ref() == Some(&plan.target_rf)
            && match &plan.candidate_mode {
                RepeaterCandidateMode::Supplied(candidates) => candidates
                    .iter()
                    .filter(|candidate| candidate.provenance.starts_with("marker:"))
                    .all(|candidate| {
                        candidate
                            .provenance
                            .strip_prefix("marker:")
                            .and_then(|id| id.parse::<u32>().ok())
                            .and_then(|id| self.mesh.get_node(id))
                            .is_some_and(|marker| {
                                marker.node_type == NodeType::Marker
                                    && marker.lat == candidate.lat
                                    && marker.lon == candidate.lon
                            })
                    }),
                _ => true,
            }
            && plan
                .source_rf
                .radio
                .pair_mhz(plan.target_rf.radio, self.mesh.frequency_mhz)
                == Some(plan.frequency_mhz)
            && self.land_cover_config == plan.land_cover_config
            && self.radio_settings.propagation_settings == plan.propagation_settings
            && self.mesh.config.ambient_noise == plan.ambient_noise_config
            && self.mesh.config.snr_color_marginal == plan.snr_marginal_db
            && self
                .mesh
                .get_node(plan.source.id)
                .and_then(|node| node.system_id.as_ref())
                .and_then(|id| self.mesh.get_system(id))
                .cloned()
                == plan.source_system
            && self
                .mesh
                .get_node(plan.target.id)
                .and_then(|node| node.system_id.as_ref())
                .and_then(|id| self.mesh.get_system(id))
                .cloned()
                == plan.target_system
    }

    pub(crate) fn open_repeater_path(&mut self) {
        self.repeater_path.open = true;
        self.repeater_path.status =
            "Choose a hop limit and allowed site classes, then search for a bounded proposal."
                .into();
    }

    /// Per-frame: discards the search or plan if the document or its inputs
    /// changed, and applies the worker's reply when it arrives. Runs on the UI thread.
    pub(crate) fn poll_repeater_path(&mut self, ctx: &egui::Context) {
        if self.repeater_path.receiver.is_some()
            && self.repeater_path.document_epoch != Some(self.network_document.epoch)
        {
            if let Some(flag) = self.repeater_path.cancellation.take() {
                flag.store(ACTIVE + 1, Ordering::Relaxed);
            }
            self.repeater_path.receiver = None;
            self.repeater_path.plan = None;
            self.repeater_path.status =
                "Search discarded because the network document changed.".into();
            return;
        }
        if self
            .repeater_path
            .plan
            .as_ref()
            .is_some_and(|plan| !self.repeater_plan_is_current(plan))
        {
            self.repeater_path.plan = None;
            self.repeater_path.status =
                "The selected endpoints or calculation settings changed. Search again.".into();
        }
        let message = self
            .repeater_path
            .receiver
            .as_ref()
            .map(|receiver| receiver.try_recv());
        if let Some(Err(mpsc::TryRecvError::Disconnected)) = message {
            self.repeater_path.receiver = None;
            self.repeater_path.cancellation = None;
            self.repeater_path.plan = None;
            self.repeater_path.status =
                "The repeater search worker stopped unexpectedly. Search again.".into();
            ctx.request_repaint();
            return;
        }
        if let Some(Ok(result)) = message {
            self.repeater_path.receiver = None;
            self.repeater_path.cancellation = None;
            match result {
                Ok(plan) => {
                    if self.repeater_plan_is_current(&plan) {
                        self.repeater_path.status = format!(
                            "Proposed {} repeater sites over {} modeled hops at {} MHz. Review the preview before applying.",
                            plan.points.len().saturating_sub(2),
                            plan.hop_margins_db.len(),
                            plan.frequency_mhz
                        );
                        self.repeater_path.plan = Some(plan);
                    } else {
                        self.repeater_path.plan = None;
                        self.repeater_path.status = "The selected endpoints or calculation settings changed during the search. Search again.".into();
                    }
                }
                Err(message) => {
                    self.repeater_path.plan = None;
                    self.repeater_path.status = message;
                }
            }
            ctx.request_repaint();
        }
    }

    /// Validates inputs and starts the search on a worker. Cancellation works by
    /// storing any value other than `ACTIVE` into the shared flag; replacing the
    /// receiver orphans the old worker's reply.
    fn start_repeater_path(&mut self, ctx: &egui::Context) {
        if let Some(flag) = self.repeater_path.cancellation.take() {
            flag.store(ACTIVE + 1, Ordering::Relaxed);
        }
        self.repeater_path.receiver = None;
        self.repeater_path.plan = None;
        if self.selection.selected_nodes.len() != 2 {
            self.repeater_path.status = "Select exactly two network nodes first.".into();
            return;
        }
        if self.repeater_path.allowed_classes.is_empty() {
            self.repeater_path.status = "Select at least one allowed land-cover class.".into();
            return;
        }
        if !self.repeater_path.max_hop_km.is_finite()
            || !self.repeater_path.minimum_margin_db.is_finite()
            || !self.mesh.frequency_mhz.is_finite()
            || self.mesh.frequency_mhz <= 0.0
            || !self.mesh.config.snr_color_marginal.is_finite()
        {
            self.repeater_path.status =
                "Enter finite hop and margin limits and a valid network frequency.".into();
            return;
        }
        let mut ids: Vec<NodeId> = self.selection.selected_nodes.iter().copied().collect();
        ids.sort_unstable();
        let Some((source, target, source_rf, target_rf)) = self
            .mesh
            .get_node(ids[0])
            .zip(self.mesh.get_node(ids[1]))
            .zip(self.mesh.resolve_node(ids[0]))
            .zip(self.mesh.resolve_node(ids[1]))
            .map(|(((source, target), source_rf), target_rf)| {
                (source.clone(), target.clone(), source_rf, target_rf)
            })
        else {
            self.repeater_path.status = "One selected endpoint is no longer in the network.".into();
            return;
        };
        if !source.enabled || !target.enabled {
            self.repeater_path.status = "Both selected endpoints must be enabled.".into();
            return;
        }
        if source.node_type == NodeType::Marker || target.node_type == NodeType::Marker {
            self.repeater_path.status = "Markers cannot serve as radio endpoints.".into();
            return;
        }
        let Some(template) = self.selected_relay_template() else {
            self.repeater_path.status =
                "The selected repeater system is unavailable. Choose another profile.".into();
            return;
        };
        let (candidate_mode, exclusions) = match parse_placement_inputs(
            self.repeater_path.supplied_mode,
            &self.repeater_path.candidates_json,
            &self.repeater_path.exclusions_json,
        ) {
            Ok(inputs) => inputs,
            Err(error) => {
                self.repeater_path.status = error;
                return;
            }
        };
        let placement = match crate::engine::site_finder::constraints::PlacementInput::capture(
            &self.site_settings.placement,
            &self.vectors.overlays,
        ) {
            Ok(input) => input,
            Err(error) => {
                self.repeater_path.status = error;
                return;
            }
        };
        let request = SearchRequest {
            placement,
            candidate_mode,
            exclusions,
            source,
            target,
            source_rf,
            target_rf,
            template,
            frequency_mhz: self.mesh.frequency_mhz,
            // Clamp so hand-typed or imported values cannot make the search unbounded.
            max_hop_m: self.repeater_path.max_hop_km.clamp(0.5, 50.0) * 1_000.0,
            minimum_margin_db: self.repeater_path.minimum_margin_db.clamp(-20.0, 40.0),
            allowed_classes: self.repeater_path.allowed_classes.clone(),
            land_cover_config: self.land_cover_config.clone(),
            propagation_settings: self.radio_settings.propagation_settings.clone(),
            ambient_noise_config: self.mesh.config.ambient_noise.clone(),
            snr_marginal_db: self.mesh.config.snr_color_marginal,
            source_system: self
                .mesh
                .get_node(ids[0])
                .and_then(|node| node.system_id.as_ref())
                .and_then(|id| self.mesh.get_system(id))
                .cloned(),
            target_system: self
                .mesh
                .get_node(ids[1])
                .and_then(|node| node.system_id.as_ref())
                .and_then(|id| self.mesh.get_system(id))
                .cloned(),
        };
        let terrain = self.terrain_manager.clone();
        let land_cover = self.land_cover_manager.clone();
        let population = self.population_manager.clone();
        let cancellation = Arc::new(AtomicU64::new(ACTIVE));
        let worker_cancellation = cancellation.clone();
        let worker_ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.repeater_path.cancellation = Some(cancellation);
        self.repeater_path.receiver = Some(rx);
        self.repeater_path.document_epoch = Some(self.network_document.epoch);
        self.repeater_path.status =
            "Checking candidate terrain, land cover, and radio hops…".into();
        std::thread::spawn(move || {
            let result = solve(
                request,
                &terrain,
                &land_cover,
                &population,
                &worker_cancellation,
            );
            let _ = tx.send(result);
            worker_ctx.request_repaint();
        });
    }

    /// Adds the previewed repeater sites as one undoable batch, saves, and
    /// recalculates links. Re-checks the plan is current first.
    fn apply_repeater_path(&mut self, ctx: &egui::Context) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        let Some(plan) = self.repeater_path.plan.as_ref() else {
            return;
        };
        if plan.points.len() < 3 {
            self.repeater_path.plan = None;
            self.repeater_path.status = "This proposal has no repeater sites to apply.".into();
            return;
        }
        if !self.repeater_plan_is_current(plan) {
            self.repeater_path.plan = None;
            self.repeater_path.status =
                "The network or calculation settings changed. Search again before applying.".into();
            return;
        }
        let positions = plan.points[1..plan.points.len() - 1].to_vec();
        let template = plan.template.clone();
        let carrier = (plan.frequency_mhz != self.mesh.frequency_mhz)
            .then(|| (plan.frequency_mhz * 1e6).round() as u64);
        let planning_origins: Vec<_> = (1..plan.points.len() - 1)
            .map(|index| {
                let candidate_id = plan.candidate_ids.get(index).cloned().flatten();
                let note = match (&plan.candidate_mode, &candidate_id) {
                    (RepeaterCandidateMode::Supplied(candidates), Some(id)) => candidates
                        .iter()
                        .find(|candidate| &candidate.id == id)
                        .map_or_else(String::new, |candidate| candidate.provenance.clone()),
                    _ => "Generated bounded corridor candidate".into(),
                };
                crate::engine::site_assumptions::NodePlanningOrigin {
                    kind: "repeater_candidate".into(),
                    candidate_id,
                    note,
                    evaluated_origin: None,
                }
            })
            .collect();
        let ids = match self.mesh.reserve_node_ids(positions.len()) {
            Ok(ids) => ids,
            Err(error) => {
                self.compaction_warning_dismissed = false;
                self.repeater_path.status = error;
                return;
            }
        };
        let mut added = Vec::with_capacity(positions.len());
        for (index, ((lat, lon), id)) in positions.into_iter().zip(ids).enumerate() {
            let node = NodeProfile {
                planning_origin: planning_origins.get(index).cloned(),
                id,
                name: format!("Proposed Repeater {}", index + 1),
                lat,
                lon,
                node_type: NodeType::Repeater,
                radio: crate::graph::radio::Radio {
                    frequency_hz: carrier,
                    ..Default::default()
                },
                ..relay_node(&template)
            };
            self.mesh.add_node(node.clone());
            added.push(node);
        }
        let count = added.len();
        if !added.is_empty() {
            self.push_command(NetworkCommand::MultipleNodesAdded(added));
            self.save_network();
            self.trigger_recalculation(ctx, None);
        }
        self.repeater_path.plan = None;
        self.repeater_path.status = format!(
            "Added {count} repeater nodes as one undoable step. Network link recalculation started; review each site before deployment."
        );
    }

    pub(crate) fn show_repeater_path_window(&mut self, ui: &mut egui::Ui) {
        if !self.repeater_path.open {
            return;
        }
        let mut open = self.repeater_path.open;
        let mut search = false;
        let mut apply = false;
        let mut cancel = false;
        let mut inputs_changed = false;
        let running = self.repeater_path.receiver.is_some();
        window_layout::fit_to_contents(
            egui::Window::new("Propose Repeater Chain")
                .open(&mut open)
                .default_width(430.0)
                .min_width(360.0),
            ui.ctx(),
        )
            .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::RepeaterChain);
                ui.label("Bounded proposal between the two selected network nodes.");
                ui.label("Only sites with known, allowed land-cover classes are considered. Each hop must meet the distance limit and reach the higher of Minimum fade margin and Fade Margin Settings → Marginal (dB) in both directions. The search uses the current ambient noise model.");
                let selected = &mut self.repeater_path.relay_system_id;
                if self.site_settings.placement.active() {
                    ui.small("Site Finder placement constraints apply. A willing host layer supplies up to 32 sites in corridor mode. Supplied points must match those hosts.");
                }
                let label = selected.as_deref().map_or("Default omnidirectional repeater", |id| {
                    self.mesh.system_for_selection(id).map_or("Unavailable profile", |system| system.name.as_str())
                });
                egui::ComboBox::from_label("Repeater installation").selected_text(label)
                    .show_ui(ui, |ui| {
                        inputs_changed |= ui.selectable_value(selected, None, "Default omnidirectional repeater")
                            .on_hover_text("Use the standard 6 m mast and omnidirectional antenna at every proposed site.").changed();
                        for system in self.mesh.available_systems() {
                            inputs_changed |= ui.selectable_value(selected, Some(system.id.clone()), &system.name)
                                .on_hover_text("Use this system's radio, mast and antenna pattern at every proposed site. A directional antenna uses its saved compass bearing.").changed();
                        }
                    }).response.on_hover_text("Choose the radio and installation used when searching and adding proposed repeater nodes.");
                ui.horizontal(|ui| {
                    ui.label("Maximum hop:");
                    let mut meters = self.repeater_path.max_hop_km * 1000.0;
                    let changed = crate::app::units::distance_input(
                        ui,
                        self.unit_system,
                        &mut meters,
                        500.0..=50_000.0,
                        "Maximum hop",
                        "Longest allowed distance between consecutive nodes in the proposed path.",
                    )
                    .changed();
                    if changed { self.repeater_path.max_hop_km = meters / 1000.0; }
                    inputs_changed |= changed;
                });
                ui.horizontal(|ui| {
                    ui.label("Minimum fade margin:");
                    inputs_changed |= ui.add(crate::app::ui::drag_value(&mut self.repeater_path.minimum_margin_db).range(-20.0..=40.0).speed(0.5).suffix(" dB"))
                        .on_hover_text("Each hop must reach the higher of this margin and Settings → Fade Margin Settings → Marginal (dB) in both directions.").changed();
                });
                inputs_changed |= ui.checkbox(&mut self.repeater_path.supplied_mode, "Use supplied candidate sites").on_hover_text("Search only explicit candidates or copied network markers, including sites outside the generated corridor. At most 32; missing land cover remains unknown.").changed();
                if self.repeater_path.supplied_mode {
                    if ui.button("Copy visible network markers as candidates").on_hover_text("Copy marker IDs and WGS84 coordinates into the candidate list. Markers remain annotations until a reviewed plan is applied.").clicked() {
                        let mut candidates: Vec<_> = self.mesh.nodes().filter(|node| node.node_type == NodeType::Marker && node.enabled && !node.hidden).map(|node| SuppliedRepeaterCandidate { id: format!("marker:{}",node.id), lat: node.lat, lon: node.lon, provenance: format!("marker:{}",node.id) }).collect(); candidates.sort_by(|a,b| a.id.cmp(&b.id));
                        if candidates.len() > MAX_SUPPLIED_CANDIDATES { self.repeater_path.status = "Too many markers: provide at most 32 candidates.".into(); } else if let Ok(json) = serde_json::to_string_pretty(&candidates) { self.repeater_path.candidates_json = json; inputs_changed = true; }
                    }
                    ui.small(r#"JSON array: [{"id":"site-a","lat":47.0,"lon":-122.0}]"#);
                    inputs_changed |= ui.add(egui::TextEdit::multiline(&mut self.repeater_path.candidates_json).char_limit(64*1024).desired_rows(4)).on_hover_text("Explicit candidate IDs, latitude, longitude, and optional provenance. IDs and coordinates must be unique.").changed();
                }
                ui.collapsing("Optional placement exclusion polygons", |ui| {
                    ui.small("Exclusions are placement constraints supplied by you; land-cover classes do not imply ownership or permission.");
                    inputs_changed |= ui.add(egui::TextEdit::multiline(&mut self.repeater_path.exclusions_json).char_limit(128*1024).desired_rows(3)).on_hover_text("JSON array of {id,vertices:[[latitude,longitude],...]}; at most 32 polygons, 256 vertices each. Boundary sites are excluded.").changed();
                }).header_response.on_hover_text("Apply explicit candidate placement exclusions in either search mode.");
                ui.collapsing("Allowed repeater-site land cover", |ui| {
                    egui::Grid::new("repeater_allowed_classes").num_columns(2).show(ui, |ui| {
                        for (index, class) in LandCoverClass::all().iter().copied().enumerate() {
                            let mut allowed = self.repeater_path.allowed_classes.contains(&(class as u8));
                            if ui.checkbox(&mut allowed, class.label())
                                .on_hover_text("Allow a proposed repeater site on this land-cover class. Sites with missing tiles or NoData pixels are excluded.")
                                .changed()
                            {
                                inputs_changed = true;
                                if allowed {
                                    self.repeater_path.allowed_classes.insert(class as u8);
                                } else {
                                    self.repeater_path.allowed_classes.remove(&(class as u8));
                                }
                            }
                            if index % 2 == 1 { ui.end_row(); }
                        }
                    });
                }).header_response.on_hover_text("Choose which known land-cover classes may host proposed repeater sites. Missing tiles and NoData pixels are excluded.");
                ui.horizontal(|ui| {
                    if ui.add_enabled(!running, egui::Button::new("Search")).on_disabled_hover_text("Finish or cancel the current search before starting another.")
                        .on_hover_text(if self.repeater_path.supplied_mode {
                            "Find a chain through your supplied sites. Each hop must work in both directions."
                        } else {
                            "Find a chain through candidate sites along the corridor. Each hop must work in both directions."
                        })
                        .clicked() { search = true; }
                    if ui.add_enabled(running, egui::Button::new("Cancel search")).on_disabled_hover_text("There is no repeater search in progress.")
                        .on_hover_text("Stop the current repeater search.")
                        .clicked() { cancel = true; }
                    if ui.add_enabled(self.can_edit_shared_nodes() && !running && self.repeater_path.plan.is_some(), egui::Button::new("Apply repeater nodes"))
                        .on_disabled_hover_text(if !self.can_edit_shared_nodes() {
                            crate::app::ui::windows::VIEW_ONLY_NETWORK
                        } else {
                            "Finish a repeater search before applying its nodes."
                        })
                        .on_hover_text("Add the previewed repeater sites to the network as one undoable batch, save the network, and start link recalculation.")
                        .clicked() { apply = true; }
                });
                ui.label(&self.repeater_path.status);
                if let Some(report) = self.repeater_path.plan.as_ref().and_then(|plan| plan.placement.as_ref()) {
                    ui.small(report.summary());
                }
                if let Some(plan) = &self.repeater_path.plan {
                    ui.separator();
                    ui.strong(format!("{} repeater sites, {} modeled hops", plan.points.len().saturating_sub(2), plan.hop_margins_db.len()));
                    for (index, &(lat, lon)) in plan.points.iter().enumerate().skip(1).take(plan.points.len().saturating_sub(2)) {
                        ui.label(format!("Site {} [{}]: {lat:.5}, {lon:.5}", index, plan.candidate_ids.get(index).and_then(|id| id.as_deref()).unwrap_or("generated corridor")));
                    }
                    for (index, margin) in plan.hop_margins_db.iter().enumerate() {
                        ui.label(format!("Hop {}: {margin:.1} dB minimum fade margin", index + 1));
                    }
                }
            }));
        if running {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(200));
        }
        if cancel || !open {
            if let Some(flag) = self.repeater_path.cancellation.take() {
                flag.store(ACTIVE + 1, Ordering::Relaxed);
            }
            self.repeater_path.receiver = None;
            if cancel {
                self.repeater_path.status = "Repeater search cancelled.".into();
            }
            if !open {
                self.repeater_path.plan = None;
            }
        }
        self.repeater_path.open = open;
        if inputs_changed {
            if let Some(flag) = self.repeater_path.cancellation.take() {
                flag.store(ACTIVE + 1, Ordering::Relaxed);
            }
            self.repeater_path.receiver = None;
            self.repeater_path.plan = None;
            self.repeater_path.status =
                "Search settings changed. Search again to preview a matching route.".into();
        }
        if search {
            self.start_repeater_path(ui.ctx());
        }
        if apply {
            self.apply_repeater_path(ui.ctx());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corridor_ignores_the_hidden_supplied_candidate_draft() {
        assert!(matches!(
            parse_placement_inputs(false, "{", "[]"),
            Ok((RepeaterCandidateMode::Corridor, exclusions)) if exclusions.is_empty()
        ));
        assert!(
            parse_placement_inputs(true, "{", "[]")
                .unwrap_err()
                .starts_with("Invalid candidates JSON")
        );
    }

    #[test]
    fn both_modes_check_exclusions() {
        for supplied in [false, true] {
            assert!(
                parse_placement_inputs(supplied, "[]", "{")
                    .unwrap_err()
                    .starts_with("Invalid exclusions JSON")
            );
        }
    }
}
