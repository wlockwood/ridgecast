use super::candidate_links::{group_hams_by_location, ham_location_key};
use crate::app::ui::window_layout;
use crate::app::{NetworkCommand, RidgeCastApp};
use crate::engine::download_tracker::{self, DownloadControlState};
use crate::graph::models::{NodeProfile, ResolvedNodeProfile};
use eframe::egui;

impl RidgeCastApp {
    pub fn show_amateur_window(&mut self, ui: &mut egui::Ui) {
        self.show_ham_analysis_warning(ui);
        if !self.amateur.show_window {
            self.show_amateur_group_window(ui);
            return;
        }
        let mut open = self.amateur.show_window;
        let mut filters_changed = false;
        let mut create_selected = false;
        let mut rf_system_changed = false;

        window_layout::fit_to_contents(
            egui::Window::new("FCC Amateur Licenses")
                .open(&mut open)
                .default_width(440.0)
                .min_width(360.0),
            ui.ctx(),
        )
            .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Amateur);
                let overlay_changed = ui
                    .horizontal(|ui| {
                        let changed = ui
                            .checkbox(
                                &mut self.amateur.show_overlay,
                                "Show FCC amateur overlay",
                            )
                            .on_hover_text(
                                "Show geocoded FCC mailing addresses on the map. While online, RidgeCast downloads the catalog if needed. These are not verified radio sites.",
                            )
                            .changed();
                        if self.amateur.is_loading_overlay() {
                            ui.add(egui::Spinner::new().size(14.0))
                                .on_hover_text(self.amateur.overlay_loading_message());
                        } else if self.amateur.is_viewport_too_broad() {
                            ui.colored_label(egui::Color32::from_rgb(225, 170, 70), "⚠")
                                .on_hover_text(
                                    "Zoom in to display amateur licenses; this view is too broad.",
                                );
                        }
                        changed
                    })
                    .inner;
                if overlay_changed {
                    self.amateur.overlay_visibility_changed();
                    self.save_map_settings();
                    ui.ctx().request_repaint();
                }
                ui.label(self.amateur.freshness_text());
                if let Some(source) = &self.amateur.metadata.source {
                    ui.small(format!("Source: {source}"));
                }
                ui.label(format!(
                    "{} licenses · {} active · {}/{} addresses cached",
                    self.amateur.metadata.license_count,
                    self.amateur.metadata.active_count,
                    self.amateur.metadata.geocoded_address_count,
                    self.amateur.metadata.total_address_count,
                ));
                if ui.checkbox(&mut self.amateur.auto_geocode, "Automatically geocode the map")
                    .on_hover_text("While the overlay is visible and online, send uncached FCC mailing addresses near the map to Census. Resolve the visible area first, then prefetch one screen past each edge.")
                    .changed()
                {
                    if !self.amateur.auto_geocode {
                        self.amateur.cancel_auto_geocoding();
                    }
                    self.save_map_settings();
                }

                let view_is_local = self.amateur.current_bounds.is_some_and(crate::amateur::geocode_view_supported);
                ui.horizontal(|ui| {
                    let busy = self.amateur.operation.is_some();
                    let offline = download_tracker::control_state() == DownloadControlState::Offline;
                    if ui.add_enabled(!busy && !offline, egui::Button::new("Refresh from FCC"))
                        .on_hover_text("Download and refresh the local FCC license catalog.")
                        .on_disabled_hover_text(if offline {
                            "Turn off Work Offline to refresh from the FCC."
                        } else {
                            "Wait for the current catalog operation to finish."
                        })
                        .clicked() {
                        self.amateur.start_refresh(ui.ctx().clone());
                    }
                    if ui
                        .add_enabled(
                            !busy
                                && !offline
                                && view_is_local
                                && self.amateur.metadata.license_count > 0,
                            egui::Button::new("Find hams in current view"),
                        )
                        .on_hover_text(
                            "Look up uncached FCC mailing addresses near the visible map, then prefetch one screen past each edge. Results are stored locally.",
                        )
                        .on_disabled_hover_text(if offline {
                            "Turn off Work Offline to geocode nearby addresses."
                        } else {
                            "Load a catalog, zoom in, and wait for any current catalog operation to finish."
                        })
                        .clicked()
                    {
                        self.amateur.start_geocoding_nearby(ui.ctx().clone(), false);
                    }
                    let folder_dialog = egui::Id::new("amateur-import-folder");
                    let choosing = crate::app::ui::file_dialog::is_pending(ui.ctx(), folder_dialog);
                    if ui.add_enabled(!busy && !choosing, egui::Button::new("Import folder…")).on_disabled_hover_text("Finish the current catalog operation or close the folder picker before importing.")
                        .on_hover_text("Import FCC license data files from a local folder.")
                        .clicked()
                    {
                        crate::app::ui::file_dialog::request(ui.ctx(), folder_dialog, || {
                            rfd::FileDialog::new().pick_folder()
                        });
                    }
                    if let Some(Some(folder)) =
                        crate::app::ui::file_dialog::take(ui.ctx(), folder_dialog)
                    {
                        self.amateur.start_local_import(folder, ui.ctx().clone());
                    }
                });
                if self
                    .amateur
                    .current_bounds
                    .is_some_and(|_| !view_is_local)
                {
                    ui.colored_label(
                        egui::Color32::from_rgb(225, 170, 70),
                        "Zoom in before finding hams; this view is too broad.",
                    );
                }

                if self.amateur.operation.is_some() {
                    ui.add(
                        egui::ProgressBar::new(self.amateur.operation_progress)
                            .show_percentage()
                            .text(self.amateur.operation_message.clone()),
                    );
                }
                if let Some(error) = &self.amateur.last_error {
                    ui.colored_label(egui::Color32::from_rgb(230, 100, 80), error);
                }

                ui.separator();
                ui.strong("License status");
                ui.horizontal_wrapped(|ui| {
                    filters_changed |= ui.checkbox(&mut self.amateur.filter.active, "Active").on_hover_text("Show currently active licenses.").changed();
                    filters_changed |= ui.checkbox(&mut self.amateur.filter.expired, "Expired").on_hover_text("Show expired licenses.").changed();
                    filters_changed |= ui.checkbox(&mut self.amateur.filter.canceled, "Canceled").on_hover_text("Show canceled licenses.").changed();
                    filters_changed |= ui.checkbox(&mut self.amateur.filter.terminated, "Terminated").on_hover_text("Show terminated licenses.").changed();
                });

                ui.add_space(4.0);
                ui.strong("Operator class");
                ui.horizontal_wrapped(|ui| {
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.technician, "Technician")
                        .on_hover_text("Show Technician class licenses (VHF/UHF and limited HF privileges).")
                        .changed();
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.general, "General")
                        .on_hover_text("Show General class licenses (broad HF privileges).")
                        .changed();
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.extra, "Extra")
                        .on_hover_text("Show Amateur Extra class licenses (all amateur frequency bands).")
                        .changed();
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.advanced, "Advanced")
                        .on_hover_text("Show legacy Advanced class licenses (renewed licenses only).")
                        .changed();
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.novice, "Novice")
                        .on_hover_text("Show legacy Novice class licenses (entry-level historical class).")
                        .changed();
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.technician_plus, "Tech Plus")
                        .on_hover_text("Show legacy Technician Plus class licenses (Technician with Morse code credit).")
                        .changed();
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.no_class, "No class / club")
                        .on_hover_text("Show club stations, military recreation, and licenses with unassigned operator classes.")
                        .changed();
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    filters_changed |= ui
                        .checkbox(
                            &mut self.amateur.filter.recently_licensed_only,
                            "New hams licensed within",
                        )
                        .on_hover_text("Show licenses whose earliest available FCC grant or history date falls within the specified number of years. Incomplete history can make an older license appear new.")
                        .changed();
                    filters_changed |= ui
                        .add(
                            crate::app::ui::drag_value(&mut self.amateur.filter.recently_licensed_years)
                                .range(1..=50)
                                .suffix(" years"),
                        )
                        .on_hover_text("Number of years to look back from today using each license's earliest available FCC grant or history date.")
                        .changed();
                });
                ui.small(
                    "“New” uses the earliest event in FCC license history, so ordinary renewals are excluded.",
                );

                ui.separator();
                ui.horizontal(|ui| {
                    ui.strong(format!(
                        "Selected: {} licenses at {} locations",
                        self.amateur.selected.len(),
                        self.amateur.selected_location_count()
                    ));
                    if ui
                        .button("Clear")
                        .on_hover_text("Deselect all amateur licenses and clear candidate links.")
                        .clicked()
                    {
                        self.amateur.selected.clear();
                        self.amateur.candidate_links.clear();
                    }
                });

                let feet_first = self.unit_system.prefers_feet();
                egui::ComboBox::from_label("RF system for created nodes / analysis")
                    .selected_text(
                        self.amateur
                            .selected_system_id
                            .as_deref()
                            .and_then(|id| self.mesh.system_for_selection(id))
                            .map(|system| system.short_string_with(feet_first))
                            .unwrap_or_else(|| "Default System".into()),
                    )
                    .show_ui(ui, |ui| {
                        for system in self.mesh.available_systems() {
                            rf_system_changed |= ui.selectable_value(
                                &mut self.amateur.selected_system_id,
                                Some(system.id.clone()),
                                system.short_string_with(feet_first),
                            ).on_hover_text(format!(
                                "Use this profile for reference analysis; creating nodes adds an editable network copy if needed. ID: {}.",
                                system.id
                            )).changed();
                        }
                    })
                    .response
                    .on_hover_text(
                        "Selected amateur locations use this radio system for automatic coverage, candidate links, and newly created nodes.",
                    );
                ui.horizontal(|ui| {
                    create_selected = ui
                        .add_enabled(
                            !self.is_online_network() && !self.amateur.selected.is_empty(),
                            egui::Button::new("Create selected nodes"),
                        )
                        .on_hover_text("Create planning nodes from the selected amateur locations.")
                        .on_disabled_hover_text(if self.is_online_network() {
                            "Create a batch from amateur locations in a local network."
                        } else {
                            "Select one or more amateur locations first."
                        })
                        .clicked();
                });
                if self.amateur.selected.len() >= 2
                    && self.amateur.selected_location_count() < 2
                {
                    ui.small(
                        "All selected licenses are co-located; one coverage is calculated and there are no paths to evaluate.",
                    );
                } else if self.amateur.selected_location_count() >= 2 {
                    ui.small(
                        "Coverage and viable links are recalculated automatically after selection.",
                    );
                } else if self.amateur.selected_location_count() == 1 {
                    ui.small("Coverage is recalculated automatically for the selected location.");
                }
                if !self.amateur.candidate_links.is_empty() {
                    ui.label(format!(
                        "{} viable candidate pair{}",
                        self.amateur.candidate_links.len(),
                        if self.amateur.candidate_links.len() == 1 { "" } else { "s" }
                    ));
                    ui.push_id("ham_candidate_links", |ui| {
                            for link in self.amateur.candidate_links.iter() {
                                ui.horizontal_wrapped(|ui| {
                                    ui.strong(format!(
                                        "{} ↔ {}",
                                        link.source_callsign, link.target_callsign
                                    ));
                                    ui.label(format!(
                                        "{} · {:.1}/{:.1} dB",
                                        self.unit_system.distance(link.distance_m),
                                        link.snr_forward,
                                        link.snr_reverse
                                    ));
                                });
                            }
                        });
                }
            }));
        self.amateur.show_window = open;
        if filters_changed {
            self.amateur.filters_changed();
        }
        if create_selected {
            self.create_nodes_from_selected_hams(ui.ctx());
        }
        if rf_system_changed && !self.amateur.selected.is_empty() {
            self.trigger_coverage_for_selection(ui.ctx(), false);
        }
        self.show_amateur_group_window(ui);
    }

    /// Confirmation dialog for a slow candidate-link analysis; records approval or dismissal
    /// against the analysis key so changing the selection asks again.
    fn show_ham_analysis_warning(&mut self, ui: &mut egui::Ui) {
        let Some(warning) = self.amateur.analysis_warning.clone() else {
            return;
        };
        let mut approve = false;
        let mut dismiss = false;
        let mut open = true;
        window_layout::fit_to_contents(
            egui::Window::new("Ham link calculation may take a while")
                .open(&mut open)
                .collapsible(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .default_width(440.0),
            ui.ctx(),
        )
            .show(ui.ctx(), |ui| {
                window_layout::scrolling_body_with_footer(ui, |ui| {
                ui.label(format!(
                    "{} selected amateur licenses at {} unique locations produce {} link pairs.",
                    warning.selected_count, warning.location_count, warning.pair_count
                ));
                ui.label(format!(
                    "Estimated time: {}.",
                    format_analysis_duration(warning.expected_seconds)
                ));
                ui.small(
                    "This uses full CPU ITM, terrain, and land-cover data. Missing map data may make the first run take longer.",
                );
                }, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .button("Calculate links")
                        .on_hover_text("Proceed with calculating the links for these selections.")
                        .clicked()
                    {
                        approve = true;
                    }
                    if ui
                        .button("Not now")
                        .on_hover_text("Close this warning without calculating links.")
                        .clicked()
                    {
                        dismiss = true;
                    }
                });
                });
            });
        if approve {
            self.amateur.approved_analysis_key = warning.key;
            self.amateur.analysis_warning = None;
        } else if dismiss || !open {
            self.amateur.dismissed_analysis_key = warning.key;
            self.amateur.analysis_warning = None;
        }
    }

    fn show_amateur_group_window(&mut self, ui: &mut egui::Ui) {
        let Some(group_snapshot) = self.amateur.group.clone() else {
            return;
        };
        let mut open = true;
        window_layout::fit_to_contents(
            egui::Window::new("FCC licenses at this map location")
                .open(&mut open)
                .default_width(430.0)
                .min_width(340.0),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                if group_snapshot.is_empty() {
                    ui.spinner();
                    ui.label("Loading licenses…");
                    return;
                }
                ui.label(format!(
                    "{} licenses are represented by this marker.",
                    group_snapshot.len()
                ));
                if group_snapshot
                    .iter()
                    .any(|license| license.location_quality.contains("centroid"))
                {
                    ui.colored_label(
                        egui::Color32::from_rgb(225, 170, 70),
                        "One or more addresses use a ZIP-centroid fallback.",
                    );
                }
                ui.horizontal(|ui| {
                    if ui
                        .button("Select all")
                        .on_hover_text("Select all amateur licenses in this group.")
                        .clicked()
                    {
                        for license in &group_snapshot {
                            self.amateur
                                .selected
                                .insert(license.uls_id, license.clone());
                        }
                    }
                    if ui
                        .button("Clear these")
                        .on_hover_text("Deselect all amateur licenses in this group.")
                        .clicked()
                    {
                        for license in &group_snapshot {
                            self.amateur.selected.remove(&license.uls_id);
                        }
                    }
                });
                ui.separator();
                ui.scope(|ui| {
                    for license in &group_snapshot {
                        let mut selected = self.amateur.selected.contains_key(&license.uls_id);
                        ui.horizontal(|ui| {
                            if ui
                                .checkbox(&mut selected, "")
                                .on_hover_text("Include this license in the current selection.")
                                .changed()
                            {
                                if selected {
                                    self.amateur
                                        .selected
                                        .insert(license.uls_id, license.clone());
                                } else {
                                    self.amateur.selected.remove(&license.uls_id);
                                }
                            }
                            ui.vertical(|ui| {
                                ui.strong(&license.callsign);
                                ui.label(format!(
                                    "{} · {} · first recorded {}",
                                    license.status_label(),
                                    license.class_label(),
                                    license.first_seen_date.as_deref().unwrap_or("unknown")
                                ));
                                ui.small(format!(
                                    "Current grant {} · expires {}",
                                    license.grant_date.as_deref().unwrap_or("unknown"),
                                    license.expired_date.as_deref().unwrap_or("unknown")
                                ));
                                ui.small(format!(
                                    "{} · {}",
                                    license.entity_name,
                                    license.display_address()
                                ));
                            });
                        });
                        ui.separator();
                    }
                });
            })
        });
        if !open {
            self.amateur.group = None;
        }
    }

    /// Adds a node per selected license, skipping ones already created (ids derive from the ULS id).
    fn create_nodes_from_selected_hams(&mut self, ctx: &egui::Context) {
        if self.is_online_network() {
            return;
        }
        let selected: Vec<_> = self.amateur.selected.values().cloned().collect();
        let system_id = self.amateur.selected_system_id.clone();
        let mut added = Vec::new();
        for ham in selected {
            let id = crate::graph::models::deterministic_id(&format!("fcc:{}", ham.uls_id));
            if self.mesh.get_node(id).is_some() {
                continue;
            }
            let node = NodeProfile {
                id,
                name: ham.callsign.clone(),
                shortname: Some(ham.callsign.clone()),
                lat: ham.lat,
                lon: ham.lon,
                enabled: true,
                hidden: false,
                system_id: system_id.clone(),
                tx_power_dbm: None,
                rx_sensitivity_dbm: None,
                antenna_gain_dbi: None,
                antenna_height_agl: None,
                system_loss_db: None,
                antenna_azimuth_deg: Some(0.0),
                antenna_elevation_deg: 0.0,
                coverage_range_m: Some(self.coverage_settings.range_m),
                coverage_resolution_m: self.coverage_settings.hex_resolution_m,
                coverage_angular_resolution_deg: self.coverage_settings.angular_resolution_deg,
                ..NodeProfile::default()
            };
            self.mesh.add_node(node.clone());
            self.selection.selected_nodes.insert(id);
            added.push(node);
        }
        if !added.is_empty() {
            // One entry for the whole selection: the user picked a set of
            // licences, not a node at a time.
            self.flush_system_selection_edits();
            let mut commands = Vec::new();
            if let Some(system_id) = system_id.as_deref()
                && let Some(command) = self.materialize_system_command(system_id)
            {
                commands.push(command);
            }
            commands.push(NetworkCommand::MultipleNodesAdded(added));
            self.push_command(if commands.len() == 1 {
                commands.pop().unwrap()
            } else {
                NetworkCommand::Compound(commands)
            });
            self.save_network();
            self.trigger_recalculation(ctx, None);
        }
    }

    /// One synthetic coverage node per distinct selected location, using the chosen RF system
    /// (or the default system if it no longer exists). These are not added to the network.
    pub(crate) fn selected_ham_coverage_nodes(&self) -> Vec<ResolvedNodeProfile> {
        let system = self
            .amateur
            .selected_system_id
            .as_ref()
            .and_then(|id| self.mesh.system_for_selection(id))
            .cloned()
            .unwrap_or_default();
        group_hams_by_location(self.amateur.selected.values().cloned())
            .into_iter()
            .map(|group| {
                let ham = &group[0];
                let location_key = ham_location_key(ham.lat, ham.lon);
                NodeProfile {
                    id: crate::graph::models::deterministic_id(&format!(
                        "fcc-coverage-location:{}:{}",
                        location_key.0, location_key.1
                    )),
                    name: ham.callsign.clone(),
                    shortname: Some(ham.callsign.clone()),
                    lat: ham.lat,
                    lon: ham.lon,
                    system_id: Some(system.id.clone()),
                    coverage_range_m: Some(self.coverage_settings.range_m),
                    coverage_resolution_m: self.coverage_settings.hex_resolution_m,
                    coverage_angular_resolution_deg: self.coverage_settings.angular_resolution_deg,
                    ..NodeProfile::default()
                }
                .resolve(Some(&system))
            })
            .collect()
    }
}

fn format_analysis_duration(seconds: f64) -> String {
    if seconds < 60.0 {
        format!("about {:.0} seconds", seconds.max(1.0))
    } else if seconds < 3600.0 {
        format!("about {:.1} minutes", seconds / 60.0)
    } else {
        format!("about {:.1} hours", seconds / 3600.0)
    }
}
