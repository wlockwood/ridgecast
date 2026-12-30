use super::antenna_controls::directional_antenna_ui;
use super::clipboard::ClipboardPasteRequest;
use super::{DIRECTIONAL_TOOLTIP, PUBLISHER_ONLY_CATALOG, TILT_TOOLTIP, node_attributes};
use crate::app::ui::window_layout;
use crate::app::units::MAX_ANTENNA_HEIGHT_M;
use crate::app::{NetworkCommand, RidgeCastApp};
use crate::graph::models::HeightReference;
use eframe::egui;

const OVERRIDE_COLUMN_WIDTH: f32 = 86.0;

fn setting_row(
    ui: &mut egui::Ui,
    label: &str,
    value: impl FnOnce(&mut egui::Ui),
    source: impl FnOnce(&mut egui::Ui),
) {
    let label_width = 130.0;
    let value_width = (ui.available_width()
        - label_width
        - OVERRIDE_COLUMN_WIDTH
        - 2.0 * ui.spacing().item_spacing.x)
        .clamp(0.0, 192.0);
    let row_height = ui.spacing().interact_size.y;
    let layout = egui::Layout::left_to_right(egui::Align::Center);
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(egui::vec2(label_width, row_height), layout, |ui| {
            ui.set_min_width(label_width);
            ui.add(egui::Label::new(label).truncate());
        });
        ui.allocate_ui_with_layout(egui::vec2(value_width, row_height), layout, |ui| {
            ui.set_min_width(value_width);
            ui.spacing_mut().slider_width = 66.0;
            ui.spacing_mut().interact_size.x = 76.0;
            value(ui);
        });
        source(ui);
    });
}

fn override_checkbox(ui: &mut egui::Ui, custom: &mut bool, inherited: &str) {
    ui.checkbox(custom, "Override").on_hover_text(format!(
        "Set a value for this node. Clear to use {inherited}."
    ));
}

fn simulation_frequency(
    ui: &mut egui::Ui,
    radio: &mut crate::graph::radio::Radio,
    network: f64,
    online: bool,
) {
    let was_custom = radio.frequency_hz.is_some();
    let mut custom = was_custom;
    let help = "Home frequency used for coverage and links. A radio set to follow peers can tune away from it for a link.";
    setting_row(
        ui,
        "Simulation frequency",
        |ui| {
            if let Some(hz) = radio.frequency_hz.as_mut().filter(|_| !online) {
                crate::app::ui::channels::mhz_field(ui, hz, help);
                ui.label("MHz");
            } else {
                let mhz = format!("{:.6}", radio.mhz(network));
                ui.label(format!(
                    "{} MHz",
                    mhz.trim_end_matches('0').trim_end_matches('.')
                ))
                .on_hover_text(help);
            }
        },
        |ui| {
            if online {
                ui.weak(if was_custom { "This radio" } else { "Network" })
                    .on_hover_text("Frequency is read-only in the online site editor.");
            } else {
                override_checkbox(ui, &mut custom, "the network frequency");
            }
        },
    );
    if custom != was_custom {
        let center = ((network * 1e6).round() as u64).clamp(20_000_000, 6_000_000_000);
        radio.frequency_hz = custom.then_some(center);
    }
    if radio.follow_peer {
        ui.weak("Links can tune to a peer. Coverage uses the home frequency.");
    }
}

pub(super) fn edit_range_circle_distances(
    ui: &mut egui::Ui,
    units: crate::app::units::UnitSystem,
    cfg: &mut crate::graph::models::RangeCirclesConfig,
) {
    crate::app::units::distance_input(
        ui,
        units,
        &mut cfg.spacing_m,
        100.0..=50_000.0,
        "Spacing",
        "Distance between concentric map circles.",
    );
    crate::app::units::distance_input(
        ui,
        units,
        &mut cfg.max_distance_m,
        100.0..=200_000.0,
        "Outer radius limit",
        "Draw only complete spacing intervals up to this distance.",
    );
    let count = crate::app::range_rings::range_circle_count(cfg.spacing_m, cfg.max_distance_m);
    if count == 0 {
        ui.small("No circles fit. Increase the outer radius limit or reduce spacing.");
    } else {
        ui.small(format!(
            "{count} requested {} · outermost at {}",
            if count == 1 { "circle" } else { "circles" },
            units.distance(cfg.spacing_m * count as f64),
        ))
        .on_hover_text("RidgeCast may thin dense sets of circles to fit the map's drawing limit.");
    }
}

fn height_reference_caption(reference: HeightReference) -> &'static str {
    match reference {
        HeightReference::Ground => "Above ground",
        HeightReference::Surface => "Above surface",
    }
}

impl RidgeCastApp {
    /// Reconciles the single-node editor's undo baseline with the editor itself.
    ///
    /// The map panel draws before this window and can close or retarget the
    /// editor, so the baseline is kept beside `editing_node` rather than inside
    /// it. A session that has ended commits one [`NetworkCommand::NodeEdited`]
    /// covering everything the window wrote through; a session that has just
    /// started records the profile it found.
    fn settle_node_edit(&mut self, ctx: &egui::Context) {
        let open_id = self.node_edit.editing_node.as_ref().map(|(id, ..)| *id);
        self.track_online_node_editor(open_id);
        if self
            .node_edit
            .node_edit_baseline
            .as_ref()
            .map(|(id, _)| *id)
            == open_id
        {
            return;
        }
        self.node_edit.node_attribute_edit = None;
        self.groups.node_group_editor = Default::default();
        self.node_edit.node_editor_new_group_draft.clear();

        if let Some((id, before)) = self.node_edit.node_edit_baseline.take()
            && let Some(after) = self.mesh.get_node(id).cloned()
            && after != before
        {
            let rf_changed = before.rf_properties_changed(&after);
            self.push_command(NetworkCommand::NodeEdited { before, after });
            self.save_network();
            if rf_changed {
                self.trigger_recalculation(ctx, Some(id));
                self.trigger_coverage_for_selection(ctx, false);
            }
        }

        self.node_edit.node_edit_baseline =
            open_id.and_then(|id| self.mesh.get_node(id).map(|node| (id, node.clone())));
    }

    fn poll_clipboard_tasks(&mut self) {
        self.clipboard_tasks.sync_editor(
            self.network_document.epoch,
            self.node_edit.editing_node.as_ref().map(|(id, ..)| *id),
        );
        if let Some(Err(error)) = self.clipboard_tasks.poll_copy() {
            self.error_dialog = Some(error);
        }
        if let Some((request, result)) = self.clipboard_tasks.poll_paste()
            && request.accepts(
                self.network_document.epoch,
                self.clipboard_tasks.session,
                self.node_edit.editing_node.as_ref(),
                self.mesh.get_node(request.before.id),
            )
        {
            match result {
                Ok((lat, lon)) => {
                    if let Some((_, node, _)) = self.node_edit.editing_node.as_mut() {
                        node.lat = lat;
                        node.lon = lon;
                    }
                }
                Err(error) => self.error_dialog = Some(error),
            }
        }
    }

    /// Single-node editor. Returns the window rect (for anchoring the companion guide), or
    /// `None` when no editor is open.
    ///
    /// `editing_node` holds `(id, working copy, last copy synced to the mesh)`. Edits write
    /// through to the mesh every frame the copy differs from `last_synced`, and a change made
    /// elsewhere (drag, undo) is adopted rather than overwritten. Attribute changes are
    /// recorded when the edit finishes. Other changes settle with the editor session.
    /// Recalculation is triggered only when RF-relevant properties changed.
    pub fn show_edit_node_window(&mut self, ui: &mut egui::Ui) -> Option<egui::Rect> {
        if !self.can_edit_shared_nodes() {
            self.node_edit.editing_node = None;
            self.track_online_node_editor(None);
            self.node_edit.node_edit_baseline = None;
            self.node_edit.node_attribute_edit = None;
            self.poll_clipboard_tasks();
            return None;
        }
        let edit_catalog = self.can_edit_shared_catalog();
        crate::app::ui::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::NodeEditor),
            || {
                let feet_first = self.unit_system.prefers_feet();
                // Called every frame, including while the editor is closed. Replies
                // only update its working copy after checking session and live state.
                self.poll_clipboard_tasks();
                let node_editor_open = self.node_edit.editing_node.is_some()
                    || self.node_edit.bulk_editing_nodes.is_some();
                self.guides
                    .node_guide
                    .sync(node_editor_open, self.guides.node_guide_auto_show);
                // Once for a session the map ended after this window last drew, and
                // again below for one the close button ends during this frame.
                self.settle_node_edit(ui.ctx());
                let mut window_rect = None;
                if let Some((orig_id, mut node, mut last_synced)) =
                    self.node_edit.editing_node.take()
                {
                    if node == last_synced
                        && let Some(current) = self.mesh.get_node(orig_id)
                        && *current != last_synced
                    {
                        if current.attributes != last_synced.attributes {
                            self.node_edit.node_attribute_edit = None;
                        }
                        node = current.clone();
                        last_synced = node.clone();
                    }
                    let mut is_open = true;
                    let mut finish_edit = false;
                    let mut to_remove = false;
                    let mut add_radio = false;
                    let mut builtin_selection = None;
                    let mut inline_create_group = false;
                    let mut attribute_edit_finished = true;

                    let online = self.is_online_network();
                    let unsynced = self.online_node_detail_dirty(&node);

                    let shown = window_layout::fit_to_contents(
                egui::Window::new(format!(
                "Edit {}",
                node.active_name()
            ))
            .id(egui::Id::new(format!("edit_node_{}", orig_id)))
            .open(&mut is_open)
            .default_width(480.0)
            .min_width(400.0),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body_with_footer(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("Site Parameters").strong());
                    let guide_button = ui.button("Guide").on_hover_text(
                        "Open the Node Editor Companion Guide. It explains radio parameters, antenna overrides, and bulk editing.",
                    );
                    if guide_button.clicked() {
                        self.guides.node_guide.reopen(Some(guide_button.id));
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Name:");
                    ui.text_edit_singleline(&mut node.name)
                        .on_hover_text("Full descriptive name of this site or station.");
                });
                let advanced = crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                if advanced {
                    ui.horizontal(|ui| {
                        ui.label("Shortname:");
                        let generated =
                            crate::graph::models::shortname_outcome(&node.name, &self.shortname);
                        let mut current = node.shortname.clone().unwrap_or_default();

                        let response = ui
                            .add(egui::TextEdit::singleline(&mut current).hint_text(&generated.text))
                            .on_hover_text("Abbreviated node name used in compact views and diagrams (leave empty to use generated shortname).");

                        if response.changed() {
                            if current.trim().is_empty() {
                                node.shortname = None;
                            } else {
                                node.shortname = Some(current);
                            }
                        }
                        if node.shortname.is_none() && !generated.fits {
                            ui.weak(format!(
                                "{} characters, over the target of {}",
                                generated.graphemes, self.shortname.max_len
                            ))
                            .on_hover_text(
                                "No approved abbreviation gets this name down to the Target Shortname \
                                 Length, so the closest version is shown. Type a shortname, or choose \
                                 a fallback in Settings.",
                            );
                        }
                    });
                }

                ui.horizontal(|ui| {
                    ui.label("Node Role:");
                    egui::ComboBox::from_id_salt("node_type_combo")
                        .selected_text(node.node_type.label())
                        .show_ui(ui, |ui| {
                            for role in crate::graph::models::NodeType::ALL {
                                ui.selectable_value(
                                    &mut node.node_type,
                                    role.clone(),
                                    role.label(),
                                ).on_hover_text(role.help());
                            }
                        });
                })
                .response
                .on_hover_text("Users do not link directly to other Users, only to Repeaters.");

                let marker = node.node_type == crate::graph::models::NodeType::Marker;
                ui.horizontal_wrapped(|ui| {
                    if !marker || advanced {
                        let enabled_hint = if marker {
                            "Draw this marker normally or mute it when disabled."
                        } else {
                            "Include this radio in network calculations and coverage."
                        };
                        ui.checkbox(&mut node.enabled, "Enabled").on_hover_text(enabled_hint);
                    }
                    let hidden_hint = if marker {
                        "Hide this annotation on the map."
                    } else {
                        "Hide this radio on the map and exclude it from coverage. It can still appear in link analysis."
                    };
                    ui.checkbox(&mut node.hidden, "Hidden").on_hover_text(hidden_hint);
                });
                if !marker && node.enabled && node.hidden {
                    ui.weak("Hidden from the map and coverage. Still eligible for link analysis.");
                }
                if marker {
                    ui.weak("Map annotation only.");
                    node.radio.site=None;
                    ui.horizontal(|ui| {
                        ui.label("Icon:");
                        let mut icon = node
                            .marker_icon
                            .unwrap_or(crate::graph::models::MarkerIcon::Pin);
                        let mut changed = false;
                        egui::ComboBox::from_id_salt("marker_icon_combo")
                            .selected_text(icon.label())
                            .show_ui(ui, |ui| {
                                for choice in crate::graph::models::MarkerIcon::ALL {
                                    if ui
                                        .selectable_value(&mut icon, *choice, choice.label()).on_hover_text(format!("Use {} as the map symbol for this marker.", choice.label()))
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                }
                            }).response.on_hover_text("Choose the map symbol for this marker. It has no effect on radio calculations.");
                        if changed {
                            node.marker_icon = Some(icon);
                        }
                    });
                }

                ui.horizontal_wrapped(|ui| {
                    ui.label("Latitude:");
                    ui.add(crate::app::ui::drag_value(&mut node.lat).speed(0.0001))
                        .on_hover_text("Node latitude in decimal degrees.");
                    ui.label("Longitude:");
                    ui.add(crate::app::ui::drag_value(&mut node.lon).speed(0.0001))
                        .on_hover_text("Node longitude in decimal degrees.");

                    if ui
                        .add_enabled(self.clipboard_tasks.copy.is_none(), egui::Button::new("Copy")).on_disabled_hover_text("A clipboard copy is already in progress.")
                        .on_hover_text("Copy these coordinates to the clipboard")
                        .clicked()
                    {
                        self.clipboard_tasks.copy(format!("{}, {}", node.lat, node.lon), ui.ctx());
                    }

                    if ui
                        .add_enabled(self.clipboard_tasks.paste.is_none(), egui::Button::new("Paste")).on_disabled_hover_text("Wait for the current paste to finish.")
                        .on_hover_text("Paste coordinates from clipboard (latitude, longitude)")
                        .clicked()
                    {
                        self.clipboard_tasks.paste(ClipboardPasteRequest {
                            epoch: self.network_document.epoch,
                            session: self.clipboard_tasks.session,
                            before: node.clone(),
                        }, ui.ctx());
                    }
                });

                if !marker {
                    ui.separator();
                    ui.heading("Radio & Antenna");
                    let mut selected_system = node.system_id.clone();
                    setting_row(ui, "System profile", |ui| {
                        let display_text = match selected_system.as_deref() {
                            Some(id) => self.mesh.get_system(id)
                                .map(|system| if system.name.is_empty() { system.id.clone() } else { system.name.clone() })
                                .unwrap_or_else(|| format!("{id} (missing; using defaults)")),
                            None => "Default System".to_owned(),
                        };
                        egui::ComboBox::from_id_salt("node_system_combo")
                            .selected_text(display_text)
                            .width(ui.available_width())
                            .truncate()
                            .show_ui(ui, |ui| {
                                for sys in self.mesh.available_systems().into_iter().filter(|sys| edit_catalog || self.mesh.get_system(&sys.id).is_some()) {
                                    if ui
                                        .selectable_value(
                                            &mut selected_system,
                                            Some(sys.id.clone()),
                                            sys.short_string_with(feet_first),
                                        )
                                        .on_hover_text(format!("Use {} (ID: {}).", sys.name, sys.id))
                                        .clicked()
                                    {
                                        node.system_id = Some(sys.id.clone());
                                        if self.mesh.get_system(&sys.id).is_none() {
                                            builtin_selection = Some(sys.id.clone());
                                        }
                                    }
                                }
                            })
                            .response
                            .on_hover_text(if edit_catalog {
                                "Choose shared defaults for the radio and antenna. Selecting a built-in profile adds it to the project when needed."
                            } else {
                                "Choose a shared profile. Ask the publisher to add a profile if it is missing."
                            });
                    }, |_| {});
                    let node_system = node.system_id.as_deref().and_then(|id| {
                        if builtin_selection.as_deref() == Some(id) {
                            self.mesh.system_for_selection(id)
                        } else {
                            self.mesh.get_system(id)
                        }
                    }).cloned().unwrap_or_else(crate::graph::models::SystemProfile::legacy_default);
                    let mut tx_power = node.tx_power_dbm.unwrap_or(node_system.tx_power_dbm);
                    let tx_editable = node.tx_power_dbm.is_some();
                    let mut tx_custom = tx_editable;
                    setting_row(ui, "Transmit power", |ui| {
                        let watts = 10.0_f64.powf((tx_power - 30.0) / 10.0);
                        let power = if watts < 1.0 {
                            format!("{:.0} mW", watts * 1000.0)
                        } else {
                            format!("{watts:.1} W")
                        };
                        let help = "Transmitter output power before antenna gain and losses.";
                        if tx_editable {
                            ui.add(crate::app::ui::number_input(&mut tx_power, crate::app::ui::rf_settings::TX_POWER_DBM, 0.1, "dBm"))
                                .on_hover_text(format!("{help} Equivalent output: {power}."));
                        } else {
                            ui.label(format!("{tx_power:.1} dBm")).on_hover_text(help);
                            ui.weak(power);
                        }
                    }, |ui| override_checkbox(ui, &mut tx_custom, "the system profile"));
                    node.tx_power_dbm = tx_custom.then_some(tx_power);

                    let mut gain = node.antenna_gain_dbi.unwrap_or(node_system.antenna_gain_dbi);
                    let gain_editable = node.antenna_gain_dbi.is_some();
                    let mut gain_custom = gain_editable;
                    setting_row(ui, "Antenna gain", |ui| {
                        let help = "Peak antenna gain relative to an isotropic radiator.";
                        if gain_editable {
                            ui.add(crate::app::ui::number_input(&mut gain, crate::app::ui::rf_settings::ANTENNA_GAIN_DBI, 0.1, "dBi"))
                                .on_hover_text(help);
                        } else {
                            ui.label(format!("{gain:.1} dBi")).on_hover_text(help);
                        }
                    }, |ui| override_checkbox(ui, &mut gain_custom, "the system profile"));
                    node.antenna_gain_dbi = gain_custom.then_some(gain);

                    let mut height = node.antenna_height_agl.unwrap_or(node_system.antenna_height_agl);
                    let height_editable = node.antenna_height_agl.is_some();
                    let mut height_custom = height_editable;
                    let mut reference = node.antenna_height_reference.unwrap_or(node_system.antenna_height_reference);
                    let reference_editable = node.antenna_height_reference.is_some();
                    let mut reference_custom = reference_editable;
                    setting_row(ui, "Antenna height", |ui| {
                        let height_label = self.unit_system.height(height);
                        if height_editable {
                            let help = format!("{} Current height: {height_label}.", reference.description());
                            crate::app::units::height_input(ui, self.unit_system, &mut height,
                                1.0..=MAX_ANTENNA_HEIGHT_M, "", 1.0, help);
                        } else {
                            ui.label(height_label).on_hover_text(reference.description());
                        }
                    }, |ui| override_checkbox(ui, &mut height_custom, "the system profile"));
                    node.antenna_height_agl = height_custom.then_some(height);
                    setting_row(ui, "Measured from", |ui| {
                        if advanced && reference_editable {
                            egui::ComboBox::from_id_salt("node_height_reference")
                                .selected_text(height_reference_caption(reference))
                                .width(ui.available_width())
                                .truncate()
                                .show_ui(ui, |ui| {
                                    for option in HeightReference::ALL {
                                        ui.selectable_value(&mut reference, option, option.label())
                                            .on_hover_text(option.description());
                                    }
                                })
                                .response.on_hover_text(reference.description());
                        } else {
                            ui.label(height_reference_caption(reference)).on_hover_text(reference.description());
                        }
                    }, |ui| {
                        if advanced {
                            override_checkbox(ui, &mut reference_custom, "the system profile");
                        } else {
                            ui.weak(if reference_editable { "This node" } else { "Profile" });
                        }
                    });
                    if advanced {
                        node.antenna_height_reference = reference_custom.then_some(reference);
                    }
                    let experimental = crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Experimental);
                    if experimental {
                        simulation_frequency(ui, &mut node.radio, self.mesh.frequency_mhz, online);
                    } else if !node.radio.is_default() {
                        ui.weak("Uses experimental radio settings.").on_hover_text(
                            "This radio has its own frequency, shares a site, or has channel settings. Calculations still use them. Switch to Experimental to see or change them.",
                        );
                    }
                    let directional = node.antenna_directional.unwrap_or(node_system.antenna_directional);
                    if directional {
                        let target = node.antenna_azimuth_target_id.or(node_system.antenna_azimuth_target_id)
                            .filter(|id| *id != node.id)
                            .and_then(|id| self.mesh.get_node(id));
                        let azimuth = target.map_or_else(
                            || node.antenna_azimuth_deg.unwrap_or(node_system.antenna_azimuth_deg),
                            |target| crate::graph::models::bearing_deg(node.lat, node.lon, target.lat, target.lon),
                        );
                        setting_row(ui, "Directional antenna", |ui| {
                            let bearing = match target {
                                Some(target) => format!("{azimuth:.0}° toward {}", target.active_name()),
                                None => format!("{azimuth:.0}°"),
                            };
                            ui.add(egui::Label::new(&bearing).truncate()).on_hover_text(bearing);
                        }, |ui| {
                            ui.weak(if node.antenna_directional.is_some()
                                || node.antenna_azimuth_deg.is_some()
                                || node.antenna_azimuth_target_id.is_some()
                            { "This node" } else { "Profile" });
                        });
                    }

                    ui.separator();
                    ui.heading("Coverage calculation");
                    let mut range = node.coverage_range_m.unwrap_or(self.coverage_settings.range_m);
                    let range_editable = node.coverage_range_m.is_some();
                    let mut range_custom = range_editable;
                    setting_row(ui, "Calculate out to", |ui| {
                        let distance = self.unit_system.distance(range);
                        let help = "Maximum distance from this node at which RidgeCast evaluates coverage.";
                        if range_editable {
                            crate::app::units::distance_input(ui, self.unit_system, &mut range,
                                crate::app::units::COVERAGE_RANGE_M, "", format!("{help} Current distance: {distance}."));
                        } else {
                            ui.label(distance).on_hover_text(help);
                        }
                    }, |ui| override_checkbox(ui, &mut range_custom, "the network setting"));
                    node.coverage_range_m = range_custom.then_some(range);

                    if advanced {
                        egui::CollapsingHeader::new("Advanced radio settings").show(ui, |ui| {
                            let mut sensitivity = node.rx_sensitivity_dbm.unwrap_or(node_system.rx_sensitivity_dbm);
                            let sensitivity_editable = node.rx_sensitivity_dbm.is_some();
                            let mut sensitivity_custom = sensitivity_editable;
                            setting_row(ui, "Receiver sensitivity", |ui| {
                                let help = "The receiver's rated sensitivity for these settings. Link evaluation also considers the required decoding margin.";
                                if sensitivity_editable {
                                    ui.add(crate::app::ui::number_input(&mut sensitivity, crate::app::ui::rf_settings::RX_SENSITIVITY_DBM, 0.1, "dBm"))
                                        .on_hover_text(help);
                                } else {
                                    ui.label(format!("{sensitivity:.1} dBm")).on_hover_text(help);
                                }
                            }, |ui| override_checkbox(ui, &mut sensitivity_custom, "the system profile"));
                            node.rx_sensitivity_dbm = sensitivity_custom.then_some(sensitivity);

                            // The antenna pattern overrides as a group: the node either
                            // inherits the system's antenna outright or supplies its own
                            // directivity, azimuth and front-to-back ratio.
                            let was_custom = node.antenna_directional.is_some();
                            let mut pattern_override = was_custom;
                            setting_row(ui, "Antenna pattern", |ui| {
                                if was_custom {
                                    let mut directional = node.antenna_directional.unwrap_or(false);
                                    if ui
                                        .checkbox(&mut directional, "Directional antenna")
                                        .on_hover_text(DIRECTIONAL_TOOLTIP)
                                        .changed()
                                    {
                                        node.antenna_directional = Some(directional);
                                        if !directional {
                                            node.antenna_azimuth_target_id = None;
                                        }
                                    }
                                } else {
                                    ui.label(if node_system.antenna_directional { "Directional" } else { "Omnidirectional" });
                                }
                            }, |ui| override_checkbox(ui, &mut pattern_override, "the system profile"));
                            if pattern_override != was_custom {
                                if pattern_override {
                                    node.antenna_directional = Some(node_system.antenna_directional);
                                    node.antenna_azimuth_deg = Some(
                                        node.antenna_azimuth_deg
                                            .unwrap_or(node_system.antenna_azimuth_deg),
                                    );
                                    node.antenna_front_to_back_db =
                                        Some(node_system.antenna_front_to_back_db);
                                    node.antenna_azimuth_target_id =
                                        node_system.antenna_azimuth_target_id;
                                } else {
                                    node.antenna_directional = None;
                                    node.antenna_azimuth_deg = None;
                                    node.antenna_front_to_back_db = None;
                                    node.antenna_azimuth_target_id = None;
                                }
                            }

                            if node.antenna_directional == Some(true) {
                                let mut azimuth = node.antenna_azimuth_deg.unwrap_or(0.0);
                                let mut target = node.antenna_azimuth_target_id;
                                let mut front_to_back = node
                                    .antenna_front_to_back_db
                                    .unwrap_or(crate::graph::models::DEFAULT_FRONT_TO_BACK_DB);
                                let live_bearing = target.filter(|id| *id != node.id)
                                    .and_then(|id| self.mesh.get_node(id))
                                    .map(|target| crate::graph::models::bearing_deg(node.lat, node.lon, target.lat, target.lon));
                                let azimuth_targets = self.azimuth_target_choices(Some(node.id), ui.ctx());

                                let salt = format!("node_directional_antenna_{}", orig_id);
                                ui.indent(&salt, |ui| {
                                    directional_antenna_ui(
                                        ui,
                                        &salt,
                                        &mut azimuth,
                                        &mut target,
                                        &mut front_to_back,
                                        azimuth_targets.as_deref().map(Vec::as_slice),
                                        live_bearing,
                                    );
                                });

                                node.antenna_azimuth_deg = Some(azimuth);
                                node.antenna_azimuth_target_id = target;
                                node.antenna_front_to_back_db = Some(front_to_back);
                            }

                            crate::app::ui::numeric_field(
                                ui,
                                "Antenna tilt",
                                crate::app::ui::number_input(&mut node.antenna_elevation_deg, -90.0..=90.0, 0.5, "°"),
                                TILT_TOOLTIP,
                            );
                            ui.push_id(("node_rf_response", orig_id, self.network_document.epoch), |ui| {
                                crate::app::ui::rf_settings::antenna_response_ui(
                                    ui,
                                    &mut node.antenna_vertical_response,
                                    &mut node.antenna_pattern,
                                    experimental,
                                );
                            });
                            if !online && experimental {
                                ui.separator();
                                add_radio = crate::app::ui::channels::radio_options(ui, &mut node);
                            }
                            ui.separator();
                            crate::app::ui::radio::badge(ui, &node, &node_system, node.radio.mhz(self.mesh.frequency_mhz), experimental);
                        }).header_response.on_hover_text("Expand antenna pattern, receiver, channel planning, and power screening options.");

                        if experimental {
                            let directory = egui::CollapsingHeader::new("Repeater directory (experimental)").show(ui, |ui| {
                                ui.weak("For coordination and export. Simulation frequency is set under Radio & Antenna.");
                                crate::app::ui::repeaters::editor(ui, &mut node.repeater, node_system.repeater, self.mesh.frequency_mhz);
                            });
                            directory.header_response.on_hover_text("Expand repeater frequencies and access details for coordination and export.");
                        }
                    }
                }

                ui.add_space(6.0);
                ui.group(|ui| {
                    ui.set_min_width(ui.available_width());
                    if !self.groups.node_group_editor.show_header(ui, !node.groups.is_empty()) {
                        return;
                    }
                    self.groups.node_group_editor.show_picker(ui, &self.mesh.available_groups(), &mut node);
                    if !edit_catalog {
                        ui.weak("Choose an existing group.").on_hover_text(PUBLISHER_ONLY_CATALOG);
                        return;
                    }
                    ui.horizontal_wrapped(|ui| {
                        let draft_resp = ui
                            .add(
                                egui::TextEdit::singleline(&mut self.node_edit.node_editor_new_group_draft)
                                    .desired_width(160.0)
                                    .hint_text("New group name…"),
                            )
                            .on_hover_text("Enter a name to create a new group and assign this node to it.");
                        let has_draft = !self.node_edit.node_editor_new_group_draft.trim().is_empty();
                        if has_draft
                            && draft_resp.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter))
                        {
                            inline_create_group = true;
                        }
                        if ui
                            .add_enabled(has_draft, egui::Button::new("+ Add Group"))
                            .on_hover_text("Create the new group and add this node to it.")
                            .on_disabled_hover_text("Enter a group name first.")
                            .clicked()
                        {
                            inline_create_group = true;
                        }
                        if ui
                            .button("Manage Groups…")
                            .on_hover_text("Open the Node Groups Manager window.")
                            .clicked()
                        {
                            self.groups.show_node_groups_window = true;
                        }
                    });
                });

                if advanced {
                    attribute_edit_finished = node_attributes::show(
                        ui,
                        orig_id,
                        &mut node.attributes,
                        &mut self.node_edit.node_attribute_edit,
                    );
                }

                if advanced && !marker {
                    egui::CollapsingHeader::new("Network analysis").show(ui, |ui| {
                        ui.checkbox(&mut node.is_backbone, "Backbone Hub")
                            .on_hover_text("Treat this site as a hub when checking which radios can reach the core of your network.");
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Risk Groups")
                                .on_hover_text("Nodes in the same risk group are considered likely to fail together during path analysis.");
                            let mut groups = node.shared_risk_groups.join(", ");
                            if ui.text_edit_singleline(&mut groups)
                                .on_hover_text("Comma-separated names for shared failure risks, such as a power supply or tower.")
                                .changed()
                            {
                                node.shared_risk_groups = groups.split(',')
                                    .map(str::trim)
                                    .filter(|group| !group.is_empty())
                                    .map(str::to_owned)
                                    .collect();
                            }
                        });
                    }).header_response.on_hover_text("Expand options for connectivity and shared-risk analysis.");
                }

                if advanced {
                    egui::CollapsingHeader::new("Map display").show(ui, |ui| {
                        let mut circles_enabled = node.range_circles.is_some();
                        if ui
                            .checkbox(&mut circles_enabled, "Show range circles")
                            .on_hover_text(
                                "Draw concentric distance circles on the map for this node.",
                            )
                            .changed()
                        {
                            if circles_enabled {
                                node.range_circles =
                                    Some(crate::graph::models::RangeCirclesConfig::default());
                            } else {
                                node.range_circles = None;
                            }
                        }

                        if let Some(ref mut cfg) = node.range_circles {
                            ui.weak("Distance guides on the map.");
                            edit_range_circle_distances(ui, self.unit_system, cfg);

                        ui.horizontal_wrapped(|ui| {
                                ui.label("Distance Labels")
                                    .on_hover_text("Choose what distance units to display on range circles in the viewport.");
                                let combo = egui::ComboBox::from_id_salt("node_range_circle_labels")
                                    .selected_text(cfg.distance_labels.label())
                                    .show_ui(ui, |ui| {
                                        for option in crate::graph::models::RangeCircleDistanceLabels::ALL {
                                            ui.selectable_value(
                                                &mut cfg.distance_labels,
                                                option,
                                                option.label(),
                                            )
                                            .on_hover_text(option.description());
                                        }
                                    });
                                combo
                                    .response
                                    .on_hover_text(cfg.distance_labels.description());

                                if cfg.distance_labels != crate::graph::models::RangeCircleDistanceLabels::None {
                                    ui.add(
                                        crate::app::ui::slider(&mut cfg.text_size, 8.0..=32.0)
                                            .step_by(1.0)
                                            .text("Text Size"),
                                    )
                                    .on_hover_text("Font size in points for viewport distance readouts.");
                                }
                            });

                            ui.horizontal_wrapped(|ui| {
                                ui.add(
                                    crate::app::ui::slider(&mut cfg.line_width, 0.5..=10.0)
                                        .step_by(0.5)
                                        .text("Line Weight"),
                                )
                                .on_hover_text("Stroke width of the range circle lines in pixels.");

                                ui.add(
                                    crate::app::ui::slider(&mut cfg.outline_width, 0.0..=10.0)
                                        .step_by(0.5)
                                        .text("Outline Weight"),
                                )
                                .on_hover_text("Stroke width of the contrasting outline in pixels. Set to 0 to disable.");
                            });

                            ui.horizontal_wrapped(|ui| {
                                let mut hsva = egui::ecolor::Hsva::from_srgba_unmultiplied(cfg.color);
                                if ui
                                    .color_edit_button_hsva(&mut hsva)
                                    .on_hover_text("Color for the range circles (including opacity).")
                                    .changed()
                                {
                                    cfg.color = hsva.to_srgba_unmultiplied();
                                }
                                ui.label("Circle Color");

                                let mut outline_hsva =
                                    egui::ecolor::Hsva::from_srgba_unmultiplied(cfg.outline_color);
                                if ui
                                    .color_edit_button_hsva(&mut outline_hsva)
                                    .on_hover_text("Outline color for the range circles (including opacity).")
                                    .changed()
                                {
                                    cfg.outline_color = outline_hsva.to_srgba_unmultiplied();
                                }
                                ui.label("Outline Color");
                            });
                        }
                    }).header_response.on_hover_text("Expand map display options, including range circles.");
                }

                ui.separator();
                if ui
                    .button("Remove Node")
                    .on_hover_text("Remove this node and its links. Use Undo to restore them.")
                    .clicked()
                {
                    to_remove = true;
                }
            }, |ui| {
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    if online {
                        if unsynced {
                            ui.weak("Unsynced changes").on_hover_text(
                                "Your edits stay in the working file if the host is offline.",
                            );
                        } else {
                            ui.weak("Finish to save and sync edits.");
                        }
                        finish_edit = ui.button("Finish Edit")
                            .on_hover_text("Save the site to the working file and close the editor. RidgeCast uploads the edits when it can reach the host.")
                            .clicked();
                    } else {
                        ui.weak("Edits apply now. Use File → Save to keep them.");
                    }
                });
            }));
                    window_rect = shown.map(|r| r.response.rect);
                    is_open &= !finish_edit;

                    if inline_create_group && !to_remove {
                        let draft = self
                            .node_edit
                            .node_editor_new_group_draft
                            .trim()
                            .to_string();
                        let color = self
                            .groups
                            .new_group_color_enabled
                            .then_some(self.groups.new_group_color_draft);
                        self.mesh.update_node(orig_id, node.clone());
                        if self.create_node_group(&draft, color, &[orig_id]).is_some() {
                            self.node_edit.node_editor_new_group_draft.clear();
                        }
                        node = self
                            .mesh
                            .get_node(orig_id)
                            .cloned()
                            .unwrap_or_else(|| node.clone());
                        last_synced = node.clone();
                    }

                    if !to_remove
                        && let Some(system_id) = builtin_selection
                        && let Some(before) = self.mesh.get_node(orig_id).cloned()
                    {
                        // Picking a built-in system copies it into the network; record the catalog change
                        // and the node edit as one compound command so a single undo reverts both.
                        self.flush_system_selection_edits();
                        if let Some(systems) = self.materialize_system_command(&system_id) {
                            self.mesh.update_node(orig_id, node.clone());
                            self.push_command(NetworkCommand::Compound(vec![
                                systems,
                                NetworkCommand::NodeEdited {
                                    before,
                                    after: node.clone(),
                                },
                            ]));
                            self.save_network();
                            self.trigger_recalculation(ui.ctx(), Some(orig_id));
                            self.trigger_coverage_for_selection(ui.ctx(), false);
                            last_synced = node.clone();
                        }
                    }

                    if to_remove {
                        // Whatever this session had already typed into the node is its
                        // own entry, so undoing the removal brings the node back as the
                        // editor left it and a second undo takes it back to how the
                        // session found it.
                        if let Some((_, before)) = self.node_edit.node_edit_baseline.take()
                            && let Some(after) = self.mesh.get_node(orig_id).cloned()
                            && after != before
                        {
                            self.push_command(NetworkCommand::NodeEdited { before, after });
                        }
                        if let Some(removed_node) = self.mesh.get_node(orig_id).cloned() {
                            let links_to_remove: Vec<_> = self
                                .mesh
                                .links()
                                .filter(|l| l.source_id == orig_id || l.target_id == orig_id)
                                .cloned()
                                .collect();
                            self.mesh.remove_node(orig_id);
                            self.push_command(NetworkCommand::NodeRemoved {
                                node: removed_node,
                                links: links_to_remove,
                            });
                            self.save_network();
                        }
                        if self.selection.selected_nodes.contains(&orig_id) {
                            self.selection.selected_nodes.remove(&orig_id);
                        }
                    } else if is_open {
                        let record_attributes =
                            attribute_edit_finished
                                && self.node_edit.node_edit_baseline.as_ref().is_some_and(
                                    |(_, before)| before.attributes != node.attributes,
                                );
                        if node != last_synced {
                            // The user changed something in this window; push it to the mesh.
                            self.mesh.update_node(orig_id, node.clone());
                            self.save_network();

                            if node.rf_properties_changed(&last_synced) {
                                self.trigger_recalculation(ui.ctx(), Some(orig_id));
                                self.trigger_coverage_for_selection(ui.ctx(), false);
                            }

                            last_synced = node.clone();
                        }
                        self.node_edit.editing_node = Some((orig_id, node, last_synced));
                        if add_radio {
                            self.add_site_radio(orig_id, ui.ctx());
                        }
                        if record_attributes {
                            self.flush_open_node_edit();
                        }
                    } else if self.mesh.get_node(orig_id).is_some() {
                        // The window drew one more time before the close took effect,
                        // so write what that last frame captured. The undo entry for
                        // the whole session is recorded when the baseline settles,
                        // which measures against the profile the editor opened on
                        // rather than against these live write-throughs.
                        self.mesh.update_node(orig_id, node);
                    }
                }
                self.settle_node_edit(ui.ctx());
                self.clipboard_tasks.sync_editor(
                    self.network_document.epoch,
                    self.node_edit.editing_node.as_ref().map(|(id, ..)| *id),
                );
                window_rect
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;
    use crate::graph::radio::Radio;

    #[test]
    fn settings_align_with_a_mix_of_inherited_and_custom_values() {
        let ctx = egui::Context::default();
        let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            ui.vertical(|ui| {
                let width = 390.0;
                ui.set_width(width);
                let mut columns = Vec::new();
                for (label, editable) in [("Transmit power", false), ("Antenna height", true)] {
                    let mut custom = editable;
                    let mut entry_x = 0.0;
                    let mut source_x = 0.0;
                    setting_row(
                        ui,
                        label,
                        |ui| {
                            entry_x = ui.next_widget_position().x;
                            if editable {
                                let mut height = 40.0;
                                ui.add(crate::app::ui::number_input(
                                    &mut height,
                                    1.0..=328.0,
                                    1.0,
                                    "ft",
                                ));
                            } else {
                                ui.label("30.0 dBm");
                                ui.weak("1.0 W");
                            }
                        },
                        |ui| {
                            source_x = ui.next_widget_position().x;
                            override_checkbox(ui, &mut custom, "the system profile");
                        },
                    );
                    columns.push((entry_x, source_x));
                }
                assert_eq!(columns[0], columns[1]);
                assert!(columns[0].0 < columns[0].1);
                assert!(ui.min_rect().width() <= width + 1.0);
            });
        });
    }

    #[test]
    fn online_frequency_shows_the_saved_home_channel_and_peer_behavior() {
        let ctx = egui::Context::default();
        let mut radio = Radio {
            frequency_hz: Some(910_525_000),
            follow_peer: true,
            ..Radio::default()
        };
        let before = radio;
        let out = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            simulation_frequency(ui, &mut radio, 915.0, true);
        });
        let labels = out
            .shapes
            .iter()
            .filter_map(|clipped| {
                let egui::Shape::Text(text) = &clipped.shape else {
                    return None;
                };
                Some(text.galley.text())
            })
            .collect::<Vec<_>>();
        assert!(labels.contains(&"910.525 MHz"));
        assert!(labels.contains(&"This radio"));
        assert!(labels.contains(&"Links can tune to a peer. Coverage uses the home frequency."));
        assert_eq!(radio, before);
    }

    #[test]
    fn frequency_override_uses_one_click_to_start_or_clear_a_local_value() {
        let ctx = egui::Context::default();
        let mut radio = Radio::default();
        let network_mhz = 915.525;
        let render = |radio: &mut Radio, events| {
            ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    simulation_frequency(ui, radio, network_mhz, false);
                },
            )
        };
        for expected in [Some(915_525_000), None] {
            let output = render(&mut radio, Vec::new());
            let target = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == "Override" => {
                        Some(text.pos + text.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap();
            for pressed in [true, false] {
                render(
                    &mut radio,
                    vec![
                        egui::Event::PointerMoved(target),
                        egui::Event::PointerButton {
                            pos: target,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
            assert_eq!(radio.frequency_hz, expected);
        }
    }
}
