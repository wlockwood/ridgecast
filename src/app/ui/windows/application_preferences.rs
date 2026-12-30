use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    /// Application Preferences window: units, propagation model, and shortnames.
    ///
    /// A propagation change is applied process-wide, saved, and drops cached link evaluations;
    /// it triggers a full recalculation (and invalidates Site Finder rankings) only if the model
    /// or one of its inputs actually differs from before the frame.
    pub fn show_settings_window(&mut self, ui: &mut egui::Ui) {
        crate::app::ui::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::Preferences),
            || {
                if self.show_settings_window {
                    let advanced = crate::app::ui::interface_level::shows(
                        crate::app::InterfaceLevel::Advanced,
                    );
                    let mut requested_interface_preferences = None;
                    let mut is_open = true;
                    window_layout::fit_to_contents(
                egui::Window::new("Application Preferences")
                .open(&mut is_open)
                .default_width(540.0)
                .min_width(440.0),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Preferences);
                    ui.heading("General Settings");

                    let mut mode = self.interface_preferences.mode;
                    egui::ComboBox::from_label("Interface mode")
                        .selected_text(mode.label())
                        .show_ui(ui, |ui| {
                            for choice in [crate::app::InterfaceMode::Basic, crate::app::InterfaceMode::Advanced, crate::app::InterfaceMode::Experimental, crate::app::InterfaceMode::Custom] {
                                ui.selectable_value(&mut mode, choice, choice.label())
                                    .on_hover_text(match choice {
                                        crate::app::InterfaceMode::Basic => "Show common planning controls.",
                                        crate::app::InterfaceMode::Advanced => "Show all planning, propagation, and analysis controls.",
                                        crate::app::InterfaceMode::Experimental => "Add unproven tools to everything in Advanced. Verify their results.",
                                        crate::app::InterfaceMode::Custom => "Choose a level for each window and panel.",
                                    });
                            }
                        }).response.on_hover_text("Choose how much detail RidgeCast shows.");
                    if mode != self.interface_preferences.mode {
                        let mut preferences = self.interface_preferences.clone();
                        preferences.set_mode(mode);
                        requested_interface_preferences = Some(preferences);
                    }
                    if mode == crate::app::InterfaceMode::Custom {
                        ui.collapsing("Window and panel levels", |ui| {
                            for surface in crate::app::UiSurface::ALL {
                                let mut level = requested_interface_preferences.as_ref().unwrap_or(&self.interface_preferences).level_for(surface);
                                let before = level;
                                egui::ComboBox::from_id_salt(surface)
                                    .selected_text(level.label())
                                    .show_ui(ui, |ui| {
                                        for choice in crate::app::InterfaceLevel::ALL {
                                            ui.selectable_value(&mut level, choice, choice.label())
                                                .on_hover_text("Set how much detail this window or panel displays.");
                                        }
                                    })
                                    .response.on_hover_text(surface.label());
                                ui.label(surface.label());
                                if level != before {
                                    requested_interface_preferences.get_or_insert_with(|| self.interface_preferences.clone())
                                        .set_surface_override(surface, level);
                                }
                            }
                        }).header_response.on_hover_text("Choose a level separately for each window and panel.");
                    }

                    let mut selected_units = self.unit_system;
                    egui::ComboBox::from_label("Distance and height units")
                        .selected_text(self.unit_system.label())
                        .show_ui(ui, |ui| {
                            for units in [
                                crate::app::units::UnitSystem::Metric,
                                crate::app::units::UnitSystem::UsCustomary,
                            ] {
                                ui.selectable_value(&mut selected_units, units, units.label())
                                    .on_hover_text(format!("Show {} values first, with the equivalent in parentheses.", units.label()));
                            }
                        })
                        .response
                        .on_hover_text("Choose the units used by distance and height controls throughout RidgeCast.");
                    if selected_units != self.unit_system {
                        self.apply_unit_system(selected_units);
                    }

                    if advanced {
                    if ui
                        .button("Open performance log folder")
                        .on_hover_text("Show the folder holding performance-log.jsonl, a record of how long link, coverage and Site Finder runs took and what each reused from caches.")
                        .clicked()
                        && let Some(folder) = crate::perf_log::log_path().parent()
                        && let Err(error) = crate::app::ui::open_path::open_file_async(ui.ctx(), folder)
                    {
                        self.error_dialog = Some(error);
                    }

                    ui.separator();
                    ui.heading("Propagation");
                    ui.label(
                        "This application-wide selection is used by network links, coverage, \
                         Site Finder, previews, amateur links, and link diagnostics.",
                    );
                    use crate::engine::propagation::PropagationModel;
                    let previous_propagation = self.radio_settings.propagation_settings.clone();
                    let draft_changed = crate::app::ui::rf_settings::p1812_settings_ui(ui, &mut self.radio_settings.p1812_draft, self.unit_system);
                    let mut draft_readiness = self.radio_settings.p1812_draft.as_ref().map_or_else(
                        || Err("Configure DN, N0, and a radio-climatic zone.".to_owned()),
                        |draft| draft.validate(),
                    );
                    if self.radio_settings.p1812_recovery
                        || (self.radio_settings.propagation_settings.model == PropagationModel::ItuRP1812Complete
                            && draft_readiness.is_err())
                    {
                        if let Err(reason) = &draft_readiness {
                            ui.colored_label(egui::Color32::YELLOW, reason);
                        }
                        if self.radio_settings.p1812_recovery {
                            ui.small("Saved Complete P.1812 assumptions need attention. Select Complete P.1812 again after supplying the required inputs.");
                        } else {
                            ui.small("Calculations are using the last applied Complete P.1812 assumptions.");
                            if ui.button("Restore applied assumptions").on_hover_text("Replace the draft with the assumptions currently used by calculations.").clicked() {
                                self.radio_settings.p1812_draft = self.radio_settings.propagation_settings.p1812_complete.clone();
                                draft_readiness = self.radio_settings.propagation_settings.complete_p1812_readiness();
                            }
                        }
                    }
                    let mut propagation_changed = false;
                    let mut selected_model = self.radio_settings.propagation_settings.model;
                    egui::ComboBox::from_label("Propagation model")
                        .selected_text(self.radio_settings.propagation_settings.model.label())
                        .show_ui(ui, |ui| {
                            for model in PropagationModel::ALL {
                                crate::app::ui::enabled_group(ui,model != PropagationModel::ItuRP1812Complete || draft_readiness.is_ok(),"Complete the required outdoor P.1812 inputs above before selecting this model.", |ui| {
                                ui
                                    .selectable_value(
                                        &mut selected_model,
                                        model,
                                        model.label(),
                                    )
                                    .on_hover_text(model.description());
                                });
                            }
                        }).response.on_hover_text("Select the propagation backend. Complete outdoor P.1812 requires explicit validated inputs above.");
                    if selected_model != self.radio_settings.propagation_settings.model {
                        self.radio_settings.propagation_settings.model = selected_model;
                        self.radio_settings.p1812_recovery = false;
                        propagation_changed = true;
                    }
                    if (draft_changed || propagation_changed)
                        && (draft_readiness.is_ok() || selected_model != PropagationModel::ItuRP1812Complete)
                    {
                        self.radio_settings.propagation_settings.p1812_complete = self.radio_settings.p1812_draft.clone();
                        propagation_changed = true;
                    }

                    if self.radio_settings.propagation_settings.model
                        == crate::engine::propagation::PropagationModel::ItuRP1812
                    {
                        ui.horizontal(|ui| {
                            ui.label("Time percentage").on_hover_text(
                                "The terrain-diffraction approximation evaluates only a fixed \
                                 median path. ITU-R P.1812 time-variability mechanisms are not implemented.",
                            );
                            ui.label("50% (median)");
                        });
                    }

                    if self.radio_settings.propagation_settings.model
                        == crate::engine::propagation::PropagationModel::ItmLongleyRice
                    {
                        propagation_changed |= crate::app::ui::rf_settings::itm_settings_ui(
                            ui,
                            &mut self.radio_settings.propagation_settings.itm,
                        );

                    }

                    if propagation_changed {
                        self.commit_propagation_settings(ui.ctx(), &previous_propagation);
                    }

                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label("Ambient Noise:").on_hover_text(
                            "Environmental noise floors, unlicensed in-band traffic seeds, receiver desensitization, \
                             and population density weighting are configured per network.",
                        );
                        if ui
                            .button("Configure Ambient Noise…")
                            .on_hover_text(
                                "Open the Ambient Noise Settings window to fine-tune environmental noise floor modeling, \
                                 unlicensed ISM/SRD band congestion, receiver front-end desensitization, and urban density blending.",
                            )
                            .clicked()
                        {
                            self.radio_settings.show_ambient_noise_window = true;
                        }
                    });

                    ui.separator();
                    let shortname_before = self.shortname.clone();
                    crate::app::ui::integer_stepper(
                        ui,
                        "Target Shortname Length",
                        &mut self.shortname.max_len,
                        2..=20,
                        "Aim for this many characters in generated shortnames. Names can stay longer if the selected fallback cannot shorten them enough. Hand-entered shortnames are kept.",
                    );
                    egui::ComboBox::from_label("Shortname Fallback")
                        .selected_text(match self.shortname.fallback {
                            crate::shortname::FallbackMode::Off => "None (show longer name)",
                            crate::shortname::FallbackMode::Prefix => "Clip Word Endings",
                            crate::shortname::FallbackMode::InternalVowelsThenPrefix => {
                                "Drop Vowels, Then Clip"
                            }
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.shortname.fallback,
                                crate::shortname::FallbackMode::Off,
                                "None (show longer name)",
                            )
                            .on_hover_text(
                                "Only approved abbreviations are used. A name they cannot shorten \
                                 enough is shown longer than the target.",
                            );
                            ui.selectable_value(
                                &mut self.shortname.fallback,
                                crate::shortname::FallbackMode::Prefix,
                                "Clip Word Endings",
                            )
                            .on_hover_text(
                                "Then trims letters off the end of the longest ordinary word, \
                                 one at a time, never below three letters. Experimental.",
                            );
                            ui.selectable_value(
                                &mut self.shortname.fallback,
                                crate::shortname::FallbackMode::InternalVowelsThenPrefix,
                                "Drop Vowels, Then Clip",
                            )
                            .on_hover_text(
                                "Then removes inner vowels from the longest ordinary word before \
                                 clipping its end, never below three letters. Experimental.",
                            );
                        })
                        .response
                        .on_hover_text(
                            "What to do when approved abbreviations cannot shorten a name to the \
                             target. Numbers, call signs, abbreviations and directions are never \
                             shortened this way.",
                        );
                    let regions = crate::graph::models::shortname_alias_regions();
                    let region_name = |code: &Option<String>| match code {
                        None => "None".to_string(),
                        Some(code) => regions
                            .iter()
                            .find(|(c, _)| c == code)
                            .map_or_else(|| code.clone(), |(_, name)| name.clone()),
                    };
                    egui::ComboBox::from_label("Shortname Region")
                        .selected_text(region_name(&self.shortname.region))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.shortname.region, None, "None")
                                .on_hover_text("Use no place aliases.");
                            for (code, name) in &regions {
                                ui.selectable_value(
                                    &mut self.shortname.region,
                                    Some(code.clone()),
                                    name,
                                )
                                .on_hover_text(format!(
                                    "Use reviewed place aliases for {name}."
                                ));
                            }
                        })
                        .response
                        .on_hover_text(
                            "Enables reviewed local place aliases for one region, such as \
                             Olympia → Oly in Washington or Portland → PDX in Oregon. Aliases never \
                             apply outside their region.",
                        );
                    if self.shortname != shortname_before {
                        self.save_map_settings();
                    }
                    }
                }));
                    if let Some(preferences) = requested_interface_preferences {
                        self.apply_interface_preferences(preferences, ui.ctx());
                    }
                    if !is_open {
                        self.show_settings_window = false;
                    }
                }
            },
        );
    }
}
