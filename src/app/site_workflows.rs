//! Site scan snapshots, radio selection, and candidate publication controls.
mod finalists;
use super::RidgeCastApp;
use crate::engine::site_assumptions::{
    ResolvedSiteTarget, SiteFinderRadioAssumptions, SiteOriginReference, SiteScanAssumptions,
    SiteScoringObjective, SiteTargetDirection, TargetPointsAssumptions,
};
use crate::graph::models::{HeightReference, NodeProfile};
pub(crate) use finalists::FinalistUi;

fn missing_refinement_input(
    saved: &SiteScanAssumptions,
    has_coverage: bool,
    water_identity: Option<&str>,
) -> Option<&'static str> {
    if saved.coverage_exclusion.is_some() && !has_coverage {
        Some("The original RF coverage filter was not saved. Start a new scan to refine.")
    } else if saved.water_source_identity.is_some()
        && saved.water_source_identity.as_deref() != water_identity
    {
        Some("The original water data is unavailable for this result. Start a new scan to refine.")
    } else {
        None
    }
}

impl RidgeCastApp {
    pub(crate) fn site_placement_current(
        &self,
        report: Option<&crate::engine::site_finder::constraints::PlacementReport>,
    ) -> bool {
        match report {
            None => !self.site_settings.placement.active(),
            Some(report) => {
                report.terrain_current(&self.terrain_manager)
                    && report.input.as_ref().is_some_and(|input| {
                        input.current(&self.site_settings.placement, &self.vectors.overlays)
                    })
            }
        }
    }

    pub(crate) fn site_finder_busy_reason(&self) -> Option<&'static str> {
        if self.site_scan.site_workbench.finalists.busy() {
            Some("Finish or cancel Full CPU verification first.")
        } else if self.site_scan.start_time.is_some() {
            Some("Finish or stop the active Site Finder scan first.")
        } else if self.coverage_run.is_calculating_coverage {
            Some("Wait for the active RF coverage calculation to finish.")
        } else if self.local_data.workspace_restore_pending() {
            Some("Wait for the project's land-cover sources to finish restoring.")
        } else if self.performance.is_running() {
            Some("Finish or cancel the active benchmark first.")
        } else if self.site_scan.import_rx.is_some() || self.site_scan.export_rx.is_some() {
            Some("Finish or cancel the retained-result operation first.")
        } else {
            None
        }
    }

    /// Resolves targets against the current mesh. Radio nodes keep their profiles;
    /// map points and markers use Site Finder's reference target radio.
    pub(crate) fn resolve_site_targets(&self) -> Vec<ResolvedSiteTarget> {
        self.site_scan
            .site_workbench
            .targets
            .iter()
            .filter_map(|spec| match spec {
                super::ui::site_finder_window::SiteTargetSpec::Node(node_id) => {
                    ResolvedSiteTarget::node(
                        &self.mesh,
                        *node_id,
                        &self.site_settings.radio.receiver,
                    )
                }
                super::ui::site_finder_window::SiteTargetSpec::MapPoint {
                    label, lat, lon, ..
                } => Some(ResolvedSiteTarget::point(
                    label.clone(),
                    *lat,
                    *lon,
                    &self.site_settings.radio.receiver,
                )),
            })
            .collect()
    }

    pub(crate) fn site_finder_scan_blocker(&self) -> Option<&'static str> {
        self.site_finder_busy_reason().or_else(|| {
            if self.site_settings.objective == SiteScoringObjective::TargetPoints {
                self.resolve_site_targets()
                    .is_empty()
                    .then_some("Add at least one target point or node before scanning.")
            } else {
                (self.site_settings.skip_existing_coverage
                    && self.current_full_coverage().is_none())
                .then_some(
                    "Calculate current RF coverage or turn off Skip existing coverage to scan.",
                )
            }
        })
    }

    /// Gives the next scan a fresh water-geometry slot and frees the old one on a worker.
    pub(crate) fn reset_site_water_snapshot(&mut self) {
        // Each scan owns its publication slot. A late canceled worker cannot
        // replace another scan's snapshot, and geometry is retired off the UI.
        let previous = std::mem::take(&mut self.site_scan.water_snapshot);
        rayon::spawn(move || drop(previous));
    }

    /// Shared by both entry points and the scan dispatcher. Water identity is already
    /// computed by the scan worker, and the slot is only inspected if it is immediately free.
    pub(crate) fn site_finder_refinement_blocker(&self) -> Option<&'static str> {
        if let Some(reason) = self.site_finder_busy_reason() {
            return Some(reason);
        }
        let Some(saved) = self.site_scan.completed_assumptions.as_deref() else {
            return Some("The original scan inputs are unknown. Start a new scan to refine.");
        };
        if !self.site_placement_current(saved.placement.as_ref()) {
            return Some(
                "Placement rules, layer or terrain changed. Start a new scan before refining.",
            );
        }
        if saved
            .placement
            .as_ref()
            .is_some_and(|p| p.settings.hosts.is_some())
        {
            return Some("Willing hosts are exact locations. Refinement would move them.");
        }
        let has_coverage = self.site_scan.scan_coverage.is_some();
        if saved.backend == "gpu" && self.gpu_engine.is_none() {
            return Some(
                "This legacy scan needs its original GPU path. Start a new Fast scan to refine.",
            );
        }
        if saved.water_source_identity.is_some() {
            let retained = match self.site_scan.water_snapshot.try_lock() {
                Ok(retained) => retained,
                Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    return Some("Checking the original water data. Try again when it is ready.");
                }
            };
            missing_refinement_input(
                saved,
                has_coverage,
                retained.as_ref().and_then(|water| water.cached_identity()),
            )
        } else {
            missing_refinement_input(saved, has_coverage, None)
        }
    }

    /// Rescans one cell at half its resolution using the completed scan's frozen
    /// assumptions, so refined scores stay comparable. Refuses (with a status
    /// message) while another calculation runs or when no frozen inputs exist.
    pub(crate) fn start_site_refinement(
        &mut self,
        context: &egui::Context,
        site: crate::jobs::SiteFinderResult,
    ) {
        if let Some(reason) = self.site_finder_refinement_blocker() {
            self.site_scan.status = reason.into();
            return;
        }
        let Some(saved) = self.site_scan.completed_assumptions.as_ref() else {
            return;
        };
        self.site_scan.current_recursion = saved.refinement_depth;
        let mode = match saved.scan_mode() {
            Ok(mode) => mode,
            Err(error) => {
                self.site_scan.status = error;
                return;
            }
        };
        let points =
            crate::engine::site_finder::subdivide_hex(site.lat, site.lon, site.resolution_m);
        self.start_site_finder(context, mode, Some(points), Some(site.resolution_m / 2.0));
    }
    /// Queues a background rescore of the displayed (cluster-suppressed) scores
    /// for the new `radius` and `jealousy`. Ignored during a scan or with no results.
    pub(crate) fn request_site_suppression(
        &mut self,
        radius: u32,
        jealousy: f32,
        context: &egui::Context,
    ) {
        // Completion applies the latest live values to the full immutable scan.
        if self.site_scan.start_time.is_some()
            || (self.site_scan.results.is_empty() && self.site_scan.overlay_results.is_empty())
        {
            return;
        }
        self.site_scan
            .suppression_work
            .request(super::site_suppression::Request {
                epoch: self.network_document.epoch,
                scan_version: self.site_scan.version,
                base: self.site_scan.results.clone(),
                overlays: self.site_scan.overlay_results.clone(),
                display: crate::site_export::SiteScoreDisplay { radius, jealousy },
                selected: self
                    .site_scan
                    .highlighted_site
                    .as_ref()
                    .map(super::ui::site_finder_window::candidate_key),
                shortlist: self
                    .site_scan
                    .site_workbench
                    .shortlist
                    .iter()
                    .map(super::ui::site_finder_window::candidate_key)
                    .collect(),
            });
        context.request_repaint();
    }

    /// Applies a finished suppression reply, refreshing the selected and shortlisted
    /// sites and invalidating rankings and render caches only if the results changed.
    pub(crate) fn poll_site_suppression(&mut self, context: &egui::Context) {
        let Some(reply) = self.site_scan.suppression_work.poll(
            self.network_document.epoch,
            self.site_scan.version,
            self.site_scan.start_time.is_none() && self.site_scan.export_rx.is_none(),
            context,
        ) else {
            return;
        };
        let changed = !std::sync::Arc::ptr_eq(&self.site_scan.results, &reply.base)
            || !std::sync::Arc::ptr_eq(&self.site_scan.overlay_results, &reply.overlays);
        if changed {
            self.invalidate_site_rankings();
        }
        self.site_scan.results = reply.base;
        self.site_scan.overlay_results = reply.overlays;
        self.site_scan.display_suppression = Some(reply.display);
        if let Some(selected) = reply.selected
            && self
                .site_scan
                .highlighted_site
                .as_ref()
                .map(super::ui::site_finder_window::candidate_key)
                == Some(super::ui::site_finder_window::candidate_key(&selected))
        {
            self.site_scan.highlighted_site = Some(selected);
        }
        for pinned in &mut self.site_scan.site_workbench.shortlist {
            if let Some(updated) = reply.shortlist.iter().find(|updated| {
                super::ui::site_finder_window::candidate_key(updated)
                    == super::ui::site_finder_window::candidate_key(pinned)
            }) {
                *pinned = updated.clone();
            }
        }
        if changed {
            self.site_display.render_revision = self.site_display.render_revision.wrapping_add(1);
            self.site_display.vector_cache = None;
            self.site_display.raster = None;
        }
    }
    /// Snapshots every input that affects a scan's scores, to be stored with its
    /// results. Land cover is forced on because Site Finder always grades with it.
    pub(crate) fn current_site_scan_assumptions(
        &self,
        bounds: (f64, f64, f64, f64),
        backend: &str,
    ) -> SiteScanAssumptions {
        let mut land_cover = self.land_cover_config.clone();
        land_cover.enabled = true;
        let is_target_points = self.site_settings.objective == SiteScoringObjective::TargetPoints;
        let target_points = is_target_points.then(|| TargetPointsAssumptions {
            mode: self.site_settings.target_scoring_mode,
            direction: self.site_settings.target_direction,
            min_fade_margin_db: self
                .site_settings
                .target_min_fade_margin_enabled
                .then_some(self.site_settings.target_min_fade_margin_db),
            targets: self.resolve_site_targets(),
        });
        SiteScanAssumptions {
            version: 1, radio: self.site_settings.radio.clone(), propagation: self.radio_settings.propagation_settings.clone(),
            terrain_sources: serde_json::to_value(self.terrain_manager.config()).unwrap_or(serde_json::Value::Null), population_sources: self.population_manager.sources(),
            land_cover, ambient_noise: self.mesh.config.ambient_noise.clone(), bounds,
            frequency_mhz: self.mesh.frequency_mhz, range_m: self.coverage_settings.range_m, resolution_m: self.site_scan.resolution_m,
            thresholds_db: [self.mesh.config.snr_color_good, self.mesh.config.snr_color_fair, self.mesh.config.snr_color_marginal],
            sampling: self.site_settings.sample_mode, use_land_cover_clutter: self.site_settings.use_land_cover,
            grade_by_population: self.site_settings.objective == SiteScoringObjective::Population,
            target_points,
            factor_in_noise: self.site_settings.factor_in_ambient_noise,
            exclude_fully_water: self.site_settings.exclude_fully_water,
            placement: None, water_source_identity: None, water_weight: self.site_settings.water_weight as f64, coastline_attenuation: self.site_settings.coastline_attenuation,
            coastline_falloff_m: self.site_settings.water_coastline_distance_km as f64 * 1000.0,
            backend: backend.into(), coverage_exclusion: None,
            coverage_cutoff_db: if is_target_points { None } else { self.site_finder_coverage_cutoff() },
            cluster_jealousy: self.site_settings.jealousy,
            cluster_radius: self.site_settings.cluster_radius, refinement_depth: self.site_settings.recursion,
            data_availability: "Terrain and land-cover samples use the available configured sources; sampled elevations are virtual model inputs, not surveyed tower elevations.".into(),
        }
    }

    /// Draws the transmitter/receiver/range/model controls. Returns whether anything
    /// changed. Edits apply to the next scan only; a hand-edited radio is renamed
    /// "Custom (...)" so retained scans do not claim a library profile.
    pub(crate) fn site_radio_ui(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        let experimental = self.experimental_enabled();
        let target_direction = (self.site_settings.objective == SiteScoringObjective::TargetPoints)
            .then_some(self.site_settings.target_direction);
        let [tx_candidate, tx_target] = match target_direction {
            None | Some(SiteTargetDirection::Downlink) => [true, false],
            Some(SiteTargetDirection::Uplink) => [false, true],
            Some(SiteTargetDirection::TwoWay) => [true, true],
        };
        let [rx_candidate, rx_target] = match target_direction {
            None | Some(SiteTargetDirection::Downlink) => [false, true],
            Some(SiteTargetDirection::Uplink) => [true, false],
            Some(SiteTargetDirection::TwoWay) => [true, true],
        };
        ui.collapsing("Change radios, range or model", |ui| {
            ui.small("Radio copies apply to the next scan. Keep a consistent comparison baseline; saved results retain their original inputs.");
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button("Basic / Pocket Node")
                    .on_hover_text("Restore Basic at the candidate site and Pocket Node as the reference profile. A target scan uses these profiles in the selected direction.")
                    .clicked()
                {
                    self.site_settings.radio = SiteFinderRadioAssumptions::default();
                    changed = true;
                }
                if ui
                    .button("Legacy radios")
                    .on_hover_text("Restore historical 10 m TX / 2 m RX, 33 dBm EIRP, 125 kHz receiver bandwidth and explicit 6 dB noise figure. Use when comparing with older scans.")
                    .clicked()
                {
                    self.site_settings.radio = SiteFinderRadioAssumptions::legacy_default();
                    changed = true;
                }
            });
            let systems = self.mesh.available_systems();
            for (label, radio, transmits, receives) in [
                (if target_direction.is_some() { "Candidate radio" } else { "Transmitter" }, &mut self.site_settings.radio.transmitter, tx_candidate, rx_candidate),
                (if target_direction.is_some() { "Reference target radio" } else { "Reference receiver" }, &mut self.site_settings.radio.receiver, tx_target, rx_target),
            ] {
                ui.push_id(label, |ui| {
                    ui.strong(label);
                    egui::ComboBox::from_id_salt("profile")
                        .selected_text(&radio.name)
                        .show_ui(ui, |ui| {
                            for system in &systems {
                                if ui
                                    .selectable_label(false, &system.name)
                                    .on_hover_text("Copy this profile's resolved RF inputs. Later profile edits do not change the copy or retained scans; built-in selection does not modify this network.")
                                    .clicked()
                                {
                                    *radio = NodeProfile::default().resolve(Some(system));
                                    radio.name = system.name.clone();
                                    changed = true;
                                }
                            }
                        })
                        .response
                        .on_hover_text("Choose a shared or built-in system as this scan endpoint. Pocket Node is available in older networks too.");
                    let previous = radio.clone();
                    crate::app::units::height_input(
                        ui,
                        self.unit_system,
                        &mut radio.antenna_height_agl,
                        0.1..=3000.0,
                        "Antenna height",
                        0.1,
                        "Height above the chosen ground or surface reference at this endpoint. Changing it affects future scans only.",
                    );
                    egui::ComboBox::from_label("Height reference")
                        .selected_text(format!("{:?}", radio.antenna_height_reference))
                        .show_ui(ui, |ui| {
                            for reference in [HeightReference::Ground, HeightReference::Surface] {
                                ui.selectable_value(
                                    &mut radio.antenna_height_reference,
                                    reference,
                                    format!("{reference:?}"),
                                )
                                .on_hover_text("Ground uses the selected terrain elevation; Surface places the antenna above the modeled roof or canopy. Surface reference requires Full quality Site Finder.");
                            }
                        })
                        .response
                        .on_hover_text("Choose ground or canopy/surface as the antenna mounting reference.");
                    ui.scope(|ui| {
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                        egui::Grid::new("endpoint-numbers")
                            .num_columns(2)
                            .min_col_width(0.0)
                            .show(ui, |ui| {
                                for (name, value, range, tip) in [
                                    (
                                        "TX power dBm",
                                        &mut radio.tx_power_dbm,
                                        -100.0..=100.0,
                                        if transmits { "Transmitter output for this path direction. Radiated power also accounts for antenna gain and feedline loss." } else { "This endpoint receives in the current path direction. TX power applies when it transmits." },
                                    ),
                                    (
                                        "Gain dBi",
                                        &mut radio.antenna_gain_dbi,
                                        -100.0..=100.0,
                                        "Peak antenna gain. Frozen geographic orientation and any selected antenna pattern determine directional response.",
                                    ),
                                    (
                                        "System loss dB",
                                        &mut radio.system_loss_db,
                                        0.0..=300.0,
                                        "Feedline and insertion loss, applied once at this endpoint.",
                                    ),
                                    (
                                        "RX threshold dBm",
                                        &mut radio.rx_sensitivity_dbm,
                                        -300.0..=100.0,
                                        if receives { "Operating sensitivity used for receive-margin grading. Environmental noise can raise the scoring floor." } else { "This endpoint transmits in the current path direction. RX sensitivity applies when it receives." },
                                    ),
                                    (
                                        "Noise figure dB",
                                        &mut radio.receiver_noise_figure_db,
                                        0.0..=100.0,
                                        "Resolved receiver noise figure. System selection derives it when the system has no explicit figure; editing here makes this a custom scan radio.",
                                    ),
                                    (
                                        "Bandwidth Hz",
                                        &mut radio.noise_equivalent_bandwidth_hz,
                                        1.0..=1e9,
                                        "Receiver noise-equivalent bandwidth. New systems start at 62,500 Hz; retained legacy inputs keep their historical bandwidth.",
                                    ),
                                ] {
                                    ui.label(name);
                                    ui.add(crate::app::ui::drag_value(value).range(range).speed(0.1))
                                        .on_hover_text(tip);
                                    ui.end_row();
                                }
                            });
                    });
                    ui.checkbox(&mut radio.antenna_directional, "Directional antenna")
                        .on_hover_text("Use the frozen geographic azimuth and front-to-back ratio. The transmitter/receiver are not automatically aimed toward every ray.");
                    if radio.antenna_directional {
                        ui.horizontal(|ui| {
                            ui.label("Azimuth °");
                            ui.add(
                                crate::app::ui::drag_value(&mut radio.antenna_azimuth_deg)
                                    .range(0.0..=360.0),
                            )
                            .on_hover_text("Geographic bearing clockwise from north. Remains fixed across candidates and sampled ray directions.");
                            ui.label("F/B dB");
                            ui.add(
                                crate::app::ui::drag_value(&mut radio.antenna_front_to_back_db)
                                    .range(0.0..=100.0),
                            )
                            .on_hover_text("Difference between forward and backward antenna response for the legacy directional pattern.");
                        });
                    }
                    ui.add(
                        crate::app::ui::drag_value(&mut radio.antenna_elevation_deg)
                            .range(-90.0..=90.0)
                            .suffix("° tilt"),
                    )
                    .on_hover_text("Positive tilt points above the horizon. This resolved angle stays fixed geographically; vertical response or measured cuts can change path gains and require CPU evaluation.");
                    super::ui::rf_settings::antenna_response_ui(
                        ui,
                        &mut radio.antenna_vertical_response,
                        &mut radio.antenna_pattern,
                        experimental,
                    );
                    if *radio != previous {
                        if !radio.name.starts_with("Custom (") {
                            radio.name = format!("Custom ({})", radio.name);
                        }
                        changed = true;
                    }
                });
            }
            ui.separator();
            let previous_range = self.coverage_settings.range_m;
            let response = crate::app::units::distance_input(
                ui,
                self.unit_system,
                &mut self.coverage_settings.range_m,
                crate::app::units::COVERAGE_RANGE_M,
                "Evaluation range",
                "Shared with Coverage. Larger ranges evaluate more area and can take longer. Retained scans use the settings recorded when they ran.",
            );
            let range = self.coverage_settings.range_m;
            if range != previous_range {
                self.mesh.config.coverage_range_m = range;
            }
            if response.drag_stopped() || (range != previous_range && !response.dragged()) {
                self.packet_delivery.hide_probability_overlay();
                self.trigger_coverage_for_selection(ui.ctx(), false);
                changed = true;
            }
            if ui
                .add_enabled(self.can_edit_shared_catalog(), egui::Button::new("Frequency settings…"))
                .on_hover_text("Open the network frequency settings used by future scans and ordinary network calculations. Retained scan frequencies are frozen.")
                .on_disabled_hover_text("Open the shared network as its administrator or publisher to change its frequency.")
                .clicked()
            {
                self.radio_settings.show_network_frequency_window = true;
            }
            if ui
                .button("Propagation model/settings…")
                .on_hover_text("Open application-wide propagation settings, shared with network links and Coverage. Fast Site Finder requires compatible legacy Longley–Rice settings. Retained results preserve their model.")
                .clicked()
            {
                self.show_settings_window = true;
            }
        })
        .header_response
        .on_hover_text("Rare comparison-baseline controls: transmitter, receiver, heights, RF values, antenna response, range, frequency and propagation model.");
        changed
    }

    /// Draws the evaluated-origin readout and the confirm-then-create-node flow
    /// for a candidate. The new node takes the scan's frozen transmitter, not the
    /// current Site Finder radio. Legacy results without an origin offer only the hex center.
    pub(crate) fn site_origin_controls(
        &mut self,
        ui: &mut egui::Ui,
        site: crate::jobs::SiteFinderResult,
    ) {
        let Some(origin) = site.evaluated_origin else {
            ui.small("Evaluated origin unknown; this legacy cell has no sampled node location.");
            if ui
                .button("Copy hex center coordinates")
                .on_hover_text("Copy this legacy result's grid center. Its actual evaluated transmitter origin was not recorded.")
                .clicked()
            {
                ui.ctx()
                    .copy_text(format!("{:.8}, {:.8}", site.lat, site.lon));
            }
            return;
        };
        ui.small(format!(
            "Evaluated origin {:.6}, {:.6}, {:.1} m ({:?}); hex center {:.6}, {:.6}.",
            origin.lat, origin.lon, origin.elevation_m, origin.reference, site.lat, site.lon
        ));
        if ui.add_enabled(self.site_scan.completed_assumptions.is_some() && self.site_scan.start_time.is_none(),
            egui::Button::new("Pin finalist"))
            .on_hover_text("Keep the exact evaluated location, transmitter and score through later scans. See Full CPU finalists above.")
            .on_disabled_hover_text("Finish a scan with recorded transmitter settings to pin a finalist.")
            .clicked()
            && let Some(saved) = &self.site_scan.completed_assumptions
        {
            let state = &mut self.site_scan.site_workbench.finalists;
            let result = state.pins.scan(&self.mesh,&site,saved);
            state.pinned(result);
        }
        if ui
            .button("Copy evaluated coordinates")
            .on_hover_text("Copy the actual modeled transmitter origin as latitude, longitude.")
            .clicked()
        {
            ui.ctx()
                .copy_text(format!("{:.8}, {:.8}", origin.lat, origin.lon));
        }
        if !self.verify_site_placement(ui, origin.lat, origin.lon) {
            return;
        }
        let confirm_id = egui::Id::new((
            "confirm-candidate-node",
            self.network_document.epoch,
            site.lat.to_bits(),
            site.lon.to_bits(),
            site.resolution_m.to_bits(),
        ));
        if ui
            .add_enabled(
                self.can_edit_shared_nodes(),
                egui::Button::new("Create node at evaluated origin…"),
            )
            .on_disabled_hover_text(crate::app::ui::windows::VIEW_ONLY_NETWORK)
            .on_hover_text("Review and confirm the transmitter radio assumptions before creating an undoable node.")
            .clicked()
        {
            ui.data_mut(|data| data.insert_temp(confirm_id, true));
        }
        if ui.data_mut(|data| data.get_temp::<bool>(confirm_id).unwrap_or(false)) {
            ui.group(|ui| {
                ui.label("Confirm creation using the frozen scan transmitter. The node will recalculate using terrain at these coordinates; average/canopy origins are model inputs, not surveyed locations.");
                if let Some(snapshot) = &self.site_scan.completed_assumptions {
                    let transmitter = &snapshot.radio.transmitter;
                    ui.small(format!(
                        "{}; {} dBm, {} dBi, {} dB loss, {} m",
                        transmitter.name,
                        transmitter.tx_power_dbm,
                        transmitter.antenna_gain_dbi,
                        transmitter.system_loss_db,
                        transmitter.antenna_height_agl
                    ));
                    // Validated up front so an invalid retained radio disables the button with
                    // the reason, instead of the click silently doing nothing.
                    let radio_check = snapshot.radio.validate();
                    if let Err(error) = &radio_check {
                        ui.colored_label(
                            ui.visuals().error_fg_color,
                            format!("The retained radio is invalid: {error}"),
                        );
                    }
                    if ui
                        .add_enabled(
                            self.can_edit_shared_nodes() && radio_check.is_ok(),
                            egui::Button::new("Confirm frozen radio and create node"),
                        )
                        .on_hover_text("Create this node and record one undo command after validating the retained transmitter profile.")
                        .on_disabled_hover_text(if self.can_edit_shared_nodes() {
                            "The retained radio profile failed validation; see the message above."
                        } else {
                            crate::app::ui::windows::VIEW_ONLY_NETWORK
                        })
                        .clicked()
                    {
                        let radio = snapshot.radio.transmitter.clone();
                        let Some(id) = self.allocate_node_id_for_edit() else {
                            return;
                        };
                        let node = NodeProfile {
                            planning_origin: Some(crate::engine::site_assumptions::NodePlanningOrigin {
                                kind: "site_finder".into(),
                                candidate_id: None,
                                note: "Frozen scan transmitter; modeled origin requires terrain and mounting validation.".into(),
                                evaluated_origin: Some(origin),
                            }),
                            id,
                            name: format!("Candidate {}", self.mesh.nodes().count() + 1),
                            lat: origin.lat,
                            lon: origin.lon,
                            tx_power_dbm: Some(radio.tx_power_dbm),
                            rx_sensitivity_dbm: Some(radio.rx_sensitivity_dbm),
                            receiver_noise_figure_db: Some(radio.receiver_noise_figure_db),
                            noise_equivalent_bandwidth_hz: Some(radio.noise_equivalent_bandwidth_hz),
                            antenna_gain_dbi: Some(radio.antenna_gain_dbi),
                            antenna_height_agl: Some(radio.antenna_height_agl),
                            system_loss_db: Some(radio.system_loss_db),
                            antenna_height_reference: Some(
                                if origin.reference == SiteOriginReference::CanopyTop {
                                    HeightReference::Surface
                                } else {
                                    radio.antenna_height_reference
                                },
                            ),
                            antenna_directional: Some(radio.antenna_directional),
                            antenna_azimuth_deg: Some(radio.antenna_azimuth_deg),
                            antenna_front_to_back_db: Some(radio.antenna_front_to_back_db),
                            antenna_elevation_deg: radio.antenna_elevation_deg,
                            antenna_vertical_response: radio.antenna_vertical_response,
                            antenna_pattern: radio.antenna_pattern,
                            ..NodeProfile::default()
                        };
                        self.mesh.add_node(node.clone());
                        self.push_command(super::NetworkCommand::NodeAdded(node));
                        self.save_network();
                        self.trigger_recalculation(ui.ctx(), Some(id));
                        ui.data_mut(|data| {
                            data.remove::<bool>(confirm_id);
                        });
                    }
                } else {
                    ui.label("Radio assumptions are unknown; select and validate an explicit radio system before creating a node.");
                }
                if ui
                    .button("Cancel creation")
                    .on_hover_text("Dismiss this confirmation without adding a node to the network.")
                    .clicked()
                {
                    ui.data_mut(|data| {
                        data.remove::<bool>(confirm_id);
                    });
                }
            });
        }
    }
}

impl crate::app::state::SiteScan {
    /// Draws the candidate export controls. Export runs on a worker, including the
    /// native save dialog, and is unavailable while a scan, rescore or export is active.
    pub(crate) fn site_candidate_export_ui(&mut self, ui: &mut egui::Ui) {
        use crate::site_export::{CandidateExportFormat as Format, CandidateExportScope as Scope};
        let scope_id = egui::Id::new("site-candidate-export-scope");
        let mut choice: usize = ui.data_mut(|data| data.get_temp(scope_id).unwrap_or(0));
        egui::ComboBox::from_id_salt(scope_id)
            .selected_text(["Full results", "Top 10", "Selected site"][choice.min(2)])
            .show_ui(ui, |ui| {
                for (index, (label, help)) in [
                    ("Full results", "Include all retained candidates in their current ranking."),
                    ("Top 10", "Include up to ten candidates, starting with the highest ranked."),
                    ("Selected site", "Include the highlighted candidate. Choose its base or refined result in the list first."),
                ]
                    .iter()
                    .enumerate()
                {
                    ui.selectable_value(&mut choice, index, *label)
                        .on_hover_text(*help);
                }
            })
            .response
            .on_hover_text("Choose which retained candidates to export.");
        ui.data_mut(|data| data.insert_temp(scope_id, choice));
        ui.horizontal(|ui| {
            for (label, format, extension, help) in [
                ("Export CSV…", Format::Csv, "csv", "Save the chosen candidates as a spreadsheet-ready table with their scores and scan settings."),
                ("Export GeoJSON…", Format::GeoJson, "geojson", "Save the chosen candidates as map points with their scores and scan settings for a GIS or map viewer."),
            ] {
                let has_results = !self.results.is_empty()
                    || !self.overlay_results.is_empty();
                let available = has_results
                    && self.start_time.is_none()
                    && !self.suppression_work.is_busy()
                    && self.export_rx.is_none()
                    && (choice != 2 || self.highlighted_site.is_some());
                if ui
                    .add_enabled(available, egui::Button::new(label))
                    .on_hover_text(help)
                    .on_disabled_hover_text("Retain candidates and finish the scan, live ranking and any export. Select a candidate when exporting Selected site.")
                    .clicked()
                {
                    let export = crate::site_export::SiteFinderExport {
    schema_version:Default::default(),extensions:Default::default(),
                        version: 2,
                        resolution_m: self.completed_assumptions
                            .as_ref()
                            .map_or(self.scan_resolution_m.max(1.0), |snapshot| {
                                snapshot.resolution_m
                            }),
                        results: self.results.clone(),
                        overlay_results: self.overlay_results.clone(),
                        assumptions: self.completed_assumptions.as_deref().cloned(),
                        display_suppression: self.display_suppression,
                    };
                    let scope = match choice {
                        1 => Scope::TopK(10),
                        2 => Scope::ExactCandidates(
                            self.highlighted_site
                                .as_ref()
                                .map(|site| vec![super::ui::site_finder_window::candidate_key(site)])
                                .unwrap_or_default(),
                        ),
                        _ => Scope::Full,
                    };
                    let (sender, receiver) = std::sync::mpsc::channel();
                    self.export_rx = Some(receiver);
                    self.export_status = Some("Choosing export destination…".into());
                    self.export_control = Default::default();
                    let control = self.export_control.clone();
                    let context = ui.ctx().clone();
                    std::thread::spawn(move || {
                        let status = if let Some(path) = rfd::FileDialog::new()
                            .add_filter(extension, &[extension])
                            .set_file_name(format!("site_candidates.{extension}"))
                            .save_file()
                        {
                            match crate::site_export::export_candidates(
                                &export, &scope, format, &path, &control,
                            ) {
                                Ok(count) => {
                                    format!("Exported {count} candidates to {}", path.display())
                                }
                                Err(error) => format!("Export failed: {error}"),
                            }
                        } else {
                            "Export canceled.".into()
                        };
                        let _ = sender.send(status);
                        context.request_repaint();
                    });
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imported_water_only_scan_needs_its_original_geometry() {
        let mut saved = crate::engine::site_assumptions::test_snapshot();
        saved.water_source_identity = Some("water:original".into());
        assert!(saved.coverage_exclusion.is_none());
        assert!(
            missing_refinement_input(&saved, false, None)
                .unwrap()
                .contains("water")
        );
        assert!(missing_refinement_input(&saved, false, Some("water:other")).is_some());
        assert_eq!(
            missing_refinement_input(&saved, false, Some("water:original")),
            None
        );
    }
}
