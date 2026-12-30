use super::DIRECTIONAL_TOOLTIP;
use super::antenna_controls::directional_antenna_ui;
use crate::app::ui::window_layout;
use crate::app::{NetworkCommand, RidgeCastApp};
use eframe::egui;

impl RidgeCastApp {
    /// Bank both editors before a catalog action (the Systems Manager and the node editor). Temporarily detach the
    /// Systems Manager baseline so banking a node cannot discard its gesture.
    pub(crate) fn flush_system_selection_edits(&mut self) {
        let systems_baseline = self.node_edit.systems_edit_baseline.take();
        self.flush_open_node_edit();
        self.node_edit.systems_edit_baseline = systems_baseline;
        self.commit_systems_edit();
    }

    /// Captures only an actual built-in insertion. Callers combine this with
    /// their node command so one undo restores both the node and catalog.
    pub(crate) fn materialize_system_command(&mut self, id: &str) -> Option<NetworkCommand> {
        if !self.can_edit_shared_catalog() {
            return None;
        }
        let before = self.mesh.systems.clone();
        (self.mesh.materialize_builtin_system(id) == Some(true)).then(|| {
            NetworkCommand::SystemsChanged {
                before,
                after: self.mesh.systems.clone(),
            }
        })
    }

    /// Radio Systems Manager. Edits write straight through to the mesh; `systems_edit_baseline`
    /// is the table the window opened with, and one undo entry is recorded when a gesture
    /// settles (or immediately for add/copy/delete). Live RF edits invalidate analysis at once.
    pub fn show_systems_manager(&mut self, ui: &mut egui::Ui) {
        if !self.can_edit_shared_catalog() {
            self.show_systems_manager = false;
            self.node_edit.systems_edit_baseline = None;
            return;
        }
        crate::app::ui::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::SystemsManager),
            || {
                let advanced =
                    crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                let feet_first = self.unit_system.prefers_feet();
                if self.show_systems_manager {
                    let ctx = ui.ctx().clone();
                    let mut is_open = true;
                    // This window writes straight through to the mesh, so the table it
                    // started from is what its undo entry is measured against.
                    if self.node_edit.systems_edit_baseline.is_none() {
                        self.node_edit.systems_edit_baseline = Some(self.mesh.systems.clone());
                    }
                    // Set by the buttons that add, copy or delete a system: those are
                    // discrete actions rather than a gesture, so they are recorded the
                    // moment they happen instead of waiting for the fields to settle.
                    let mut structural_change = false;
                    // Live RF inputs must invalidate analysis before a drag/text edit
                    // settles into one history entry. Read-only widget access is neutral.
                    let mut live_field_change = false;
                    // Collected before the loop takes a mutable borrow of the systems map.
                    let azimuth_targets = self.azimuth_target_choices(None, ui.ctx());
                    window_layout::fit_to_contents(
                egui::Window::new("Radio Systems Manager")
                .open(&mut is_open)
                .default_width(520.0)
                .min_width(420.0),
                &ctx,
            )
                .show(&ctx, |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Systems);
                    let mut to_remove = None;
                    let mut to_duplicate: Option<crate::graph::models::SystemProfile> = None;
                    let assigned_systems: std::collections::HashSet<_> = if self.is_online_network() {
                        self.mesh.nodes().filter_map(|node| node.system_id.clone()).collect()
                    } else {
                        Default::default()
                    };

                    let mut sorted_sys_ids: Vec<_> = self.mesh.systems.keys().cloned().collect();
                    sorted_sys_ids.sort();

                    for id in sorted_sys_ids {
                        let frequency=self.mesh.frequency_mhz;
                        let Some(sys)=self.mesh.systems.get(&id) else {continue;};
                        let heading=sys.short_string_with(feet_first);
                        let id_salt = ui.make_persistent_id(&sys.id);
                        egui::collapsing_header::CollapsingState::load_with_default_open(
                            ui.ctx(),
                            id_salt,
                            false,
                        )
                        .show_header(ui, |ui| {
                            ui.strong(heading).on_hover_text("Expand the system to edit its radio settings, duplicate it or remove it.");
                        })
                        .body(|ui| {
                            // Detaching the shared catalog here would copy every system on
                            // idle frames and defeat the history baseline pointer check.
                            let Some(mut sys)=self.mesh.systems.get(&id).cloned() else {return;};
                            let mut changed=false;
                            ui.horizontal(|ui| {
                                ui.label("Name:");
                                changed |= ui.text_edit_singleline(&mut sys.name)
                                    .on_hover_text("Descriptive name for this radio system profile.")
                                    .changed();
                            });
                            if advanced {
                                ui.horizontal(|ui| {
                                    ui.label("System Loss (dB)");
                                    changed |= ui.add(crate::app::ui::drag_value(&mut sys.system_loss_db).speed(0.1))
                                        .on_hover_text("Feedline, connector, and insertion losses between transmitter and antenna in decibels.")
                                        .changed();
                                });
                            }
                            ui.horizontal(|ui| {
                                ui.label("TX Power:");
                                changed |= ui.add(crate::app::ui::drag_value(&mut sys.tx_power_dbm).speed(0.1))
                                    .on_hover_text("Transmitter output power in decibels relative to one milliwatt (dBm).")
                                    .changed();
                                ui.label("dBm");
                                let w = 10.0_f64.powf((sys.tx_power_dbm - 30.0) / 10.0);
                                if w < 1.0 {
                                    ui.label(format!("({:.0} mW)", w * 1000.0));
                                } else {
                                    ui.label(format!("({:.1} W)", w));
                                }
                            });
                            if advanced {
                                ui.horizontal(|ui| {
                                    ui.label("RX Sensitivity (dBm)");
                                    changed |= ui.add(
                                        crate::app::ui::drag_value(&mut sys.rx_sensitivity_dbm).speed(0.1),
                                    )
                                    .on_hover_text("The receiver's rated sensitivity in dBm for its stated radio settings. RidgeCast's noise-floor margin does not automatically use this as a pass/fail threshold; check the required decoding margin too.")
                                    .changed();
                                });
                            }
                            ui.horizontal(|ui| {
                                ui.label("Antenna Gain (dBi)");
                                changed |= ui.add(crate::app::ui::drag_value(&mut sys.antenna_gain_dbi).speed(0.1))
                                    .on_hover_text("Peak antenna gain in isotropic decibels (dBi).")
                                    .changed();
                            });
                            if advanced {
                                let directional_changed = ui
                                    .checkbox(&mut sys.antenna_directional, "Directional antenna")
                                    .on_hover_text(DIRECTIONAL_TOOLTIP)
                                    .changed();
                                changed |= directional_changed;
                                if directional_changed && !sys.antenna_directional {
                                    sys.antenna_azimuth_target_id = None;
                                }
                                if sys.antenna_directional {
                                    ui.indent(&id, |ui| {
                                        // A system is shared by many nodes, so a
                                        // target lock has no single bearing to show.
                                        changed |= directional_antenna_ui(
                                            ui,
                                            &id,
                                            &mut sys.antenna_azimuth_deg,
                                            &mut sys.antenna_azimuth_target_id,
                                            &mut sys.antenna_front_to_back_db,
                                            azimuth_targets.as_deref().map(Vec::as_slice),
                                            None,
                                        );
                                    });
                                }
                            }
                            ui.horizontal(|ui| {
                                ui.label(if advanced {
                                    format!(
                                        "Antenna Height {}:",
                                        sys.antenna_height_reference.suffix()
                                    )
                                } else {
                                    "Antenna Height:".to_string()
                                });
                                changed |= crate::app::units::height_input(
                                    ui,
                                    self.unit_system,
                                    &mut sys.antenna_height_agl,
                                    0.1..=crate::app::units::MAX_ANTENNA_HEIGHT_M,
                                    "Antenna Height",
                                    1.0,
                                    "Default antenna height for this system.",
                                ).changed();
                            });
                            if advanced {
                                ui.horizontal(|ui| {
                                    ui.label("Measured from:").on_hover_text(
                                        crate::graph::models::HeightReference::Surface.description(),
                                    );
                                    egui::ComboBox::from_id_salt(format!("sys_height_reference_{id}"))
                                        .selected_text(sys.antenna_height_reference.label())
                                        .show_ui(ui, |ui| {
                                            for option in crate::graph::models::HeightReference::ALL {
                                                changed |= ui.selectable_value(
                                                    &mut sys.antenna_height_reference,
                                                    option,
                                                    option.label(),
                                                )
                                                .on_hover_text(option.description())
                                                .changed();
                                            }
                                        }).response.on_hover_text("Set the height reference inherited by sites using this radio system.");
                                });

                                ui.push_id(("system_rf_response", &id, self.network_document.epoch), |ui| {
                                    changed |= crate::app::ui::rf_settings::antenna_response_ui(
                                        ui,
                                        &mut sys.antenna_vertical_response,
                                        &mut sys.antenna_pattern,
                                        crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Experimental),
                                    );
                                });
                            }
                            if let Some(offset) = sys.calibration {
                                ui.horizontal(|ui| {
                                    ui.label(format!("Drive-test correction {:+.2} dB", offset.value())).on_hover_text("Added to predicted signal from this system. Transmitter power and EIRP stay unchanged.");
                                    if ui.button("Clear correction").on_hover_text("Return this entire system to the uncorrected prediction model. Undo restores the fitted offset.").clicked() {
                                        sys.calibration = None;
                                        changed = true;
                                    }
                                });
                            }
                            ui.push_id(("lora", &id), |ui| {
                                if crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Experimental) {
                                    changed |= crate::app::ui::repeaters::editor(ui,&mut sys.repeater,None,frequency);
                                }
                                changed |= crate::app::ui::radio::lora_ui(ui,&mut sys.lora);
                            });
                            ui.horizontal(|ui| {
                                let assigned_online = assigned_systems.contains(&id);
                                if ui
                                    .add_enabled(!assigned_online, egui::Button::new("Delete System"))
                                    .on_hover_text("Remove this radio system from the network. On local networks, sites still using it fall back to their default settings.")
                                    .on_disabled_hover_text("Reassign the sites using this radio system before deleting it from the shared network.")
                                    .clicked()
                                {
                                    to_remove = Some(id.clone());
                                }
                                if ui
                                    .button("Duplicate System")
                                    .on_hover_text(
                                        "Adds an unused copy; no nodes are reassigned to it.",
                                    )
                                    .clicked()
                                {
                                    to_duplicate = Some(sys.clone());
                                }
                            });
                            if changed {
                                self.mesh.systems_mut().insert(id.clone(),sys);
                                live_field_change=true;
                            }
                        });
                    }

                    ui.separator();
                    ui.menu_button("Add Built-in System…", |ui| {
                        for template in crate::graph::models::SystemProfile::builtin_catalog() {
                            let present = self.mesh.get_system(&template.id).is_some();
                            if ui.add_enabled(!present, egui::Button::new(template.short_string_with(feet_first))).on_disabled_hover_text("This template is already present in the system list.")
                                .on_hover_text(if present {
                                    "This built-in already has an editable network copy. Existing values are preserved."
                                } else {
                                    "Add an editable copy of this built-in profile to the network. This can be undone."
                                })
                                .clicked()
                            {
                                structural_change |= self.mesh.materialize_builtin_system(&template.id) == Some(true);
                                ui.close();
                            }
                        }
                    }).response.on_hover_text("Add a built-in radio profile, including Pocket Node, without replacing an existing profile.");
                    if ui
                        .button("Add New System")
                        .on_hover_text("Create a new system profile with default parameters.")
                        .clicked()
                    {
                        let new_id = self.mesh.unused_system_id();
                        let new_sys = crate::graph::models::SystemProfile {
                            id: new_id,
                            ..Default::default()
                        };
                        self.mesh.add_system(new_sys);
                        structural_change = true;
                    }

                    if let Some(source) = to_duplicate {
                        let new_id = self.mesh.unused_system_id();
                        let base_name = if source.name.is_empty() {
                            source.id.clone()
                        } else {
                            source.name.clone()
                        };
                        self.mesh.add_system(crate::graph::models::SystemProfile {
                            id: new_id,
                            name: format!("{} (copy)", base_name),
                            ..source
                        });
                        structural_change = true;
                    }

                    if let Some(id) = to_remove {
                        self.mesh.systems_mut().remove(&id);
                        structural_change = true;
                    }
                }));

                    if live_field_change || structural_change {
                        self.mesh.mark_systems_changed();
                        self.save_network();
                    }

                    // Field edits write through on every frame of a drag, so recording
                    // them only once the pointer is free and no text field has focus is
                    // what makes one gesture one undo entry -- and keeps a drag from
                    // starting a whole-network solve per frame.
                    let settled = !ctx.egui_is_using_pointer() && !ctx.text_edit_focused();
                    if structural_change || settled || !is_open {
                        self.flush_open_node_edit();
                        if self.commit_systems_edit() {
                            self.save_network();
                            self.trigger_recalculation(&ctx, None);
                            self.trigger_coverage_for_selection(&ctx, false);
                        }
                    }
                    if !is_open {
                        self.show_systems_manager = false;
                        self.node_edit.systems_edit_baseline = None;
                    }
                }
            },
        );
    }
}
