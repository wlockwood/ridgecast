use super::show_import_group_picker_ui;
use crate::app::ui::window_layout;
use crate::app::{NodeSource, NodeSourceType, RidgeCastApp};
use eframe::egui;

impl RidgeCastApp {
    /// Node Sources editor and import launcher.
    ///
    /// Choosing an import resets the shared import flags/channels, then fetches and filters on
    /// a worker thread; results land in `fetched_nodes` and progress in `import_status_logs`.
    /// Nothing replaces the open network until the user accepts them in the Importing Nodes
    /// window.
    pub fn show_node_sources_window(&mut self, ui: &mut egui::Ui) {
        if self.is_online_network() {
            self.node_import.show_node_sources_window = false;
            return;
        }
        let feet_first = self.unit_system.prefers_feet();
        if self.node_import.show_node_sources_window {
            let mut open = self.node_import.show_node_sources_window;
            let mut close_requested = false;
            let mut sources_changed = false;
            window_layout::fit_to_contents(
                egui::Window::new("Node Sources")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(400.0)
                .min_width(360.0),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::NodeSources);
                    let mut to_remove = None;
                    for (i, source) in self.node_import.node_sources.iter_mut().enumerate() {
                        ui.group(|ui| {
                            ui.horizontal(|ui| {
                                ui.label("Name:");
                                if ui
                                    .text_edit_singleline(&mut source.name)
                                    .on_hover_text("Descriptive name for this node source feed.")
                                    .changed()
                                {
                                    sources_changed = true;
                                }

                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui
                                        .button("X")
                                        .on_hover_text("Remove this node source")
                                        .clicked()
                                    {
                                        to_remove = Some(i);
                                    }
                                    if ui
                                        .checkbox(&mut source.enabled, "Enabled")
                                        .on_hover_text("Enable or disable importing nodes from this source.")
                                        .changed()
                                    {
                                        sources_changed = true;
                                    }
                                });
                            });
                            ui.horizontal(|ui| {
                                ui.label("URL:");
                                if ui
                                    .text_edit_singleline(&mut source.url)
                                    .on_hover_text("URL endpoint for the node source API.")
                                    .changed()
                                {
                                    sources_changed = true;
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.label("Type:");
                                egui::ComboBox::from_id_salt(format!("source_type_{}", i))
                                    .selected_text(match source.source_type {
                                        NodeSourceType::LetsMeshApi => "LetsMesh API",
                                        NodeSourceType::CoreScopeApi => "CoreScope API",
                                    })
                                    .show_ui(ui, |ui| {
                                        if ui
                                            .selectable_value(
                                                &mut source.source_type,
                                                NodeSourceType::LetsMeshApi,
                                                "LetsMesh API",
                                            )
                                            .on_hover_text("LetsMesh REST API format returning node locations and telemetry.")
                                            .changed()
                                        {
                                            sources_changed = true;
                                        }
                                        if ui
                                            .selectable_value(
                                                &mut source.source_type,
                                                NodeSourceType::CoreScopeApi,
                                                "CoreScope API",
                                            )
                                            .on_hover_text("CoreScope network API format for managed sensor and repeater nodes.")
                                            .changed()
                                        {
                                            sources_changed = true;
                                        }
                                    })
                                    .response
                                    .on_hover_text("Protocol and schema format used by this node source endpoint.");
                            });
                        });
                    }
                    if let Some(idx) = to_remove {
                        self.node_import.node_sources.remove(idx);
                        sources_changed = true;
                    }

                    ui.separator();
                    ui.label(egui::RichText::new("Import Filters (OR)").strong());
                    ui.horizontal(|ui| {
                        ui.label("Regions:");
                        ui.text_edit_singleline(&mut self.node_import.filter_regions)
                            .on_hover_text("Comma-delimited list of regions (e.g., PNW, TRG)");
                    });
                    ui.checkbox(&mut self.node_import.filter_viewport, "In Viewport")
                        .on_hover_text("Include nodes inside the visible map. Nodes can also qualify through another enabled filter.");
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.node_import.filter_distance, "Within")
                            .on_hover_text("Include nodes within the distance below. Nodes can also qualify through another enabled filter.");
                        let mut distance_m = self.node_import.filter_distance_km * 1000.0;
                        if crate::app::units::distance_input(
                            ui,
                            self.unit_system,
                            &mut distance_m,
                            0.0..=500_000.0,
                            "of map center",
                            "Maximum distance from the map center for importing nodes.",
                        )
                        .changed()
                        {
                            self.node_import.filter_distance_km = distance_m / 1000.0;
                        }
                    });

                    ui.separator();
                    ui.label(egui::RichText::new("Role Assignment").strong());

                    egui::Grid::new("role_assignment_grid").show(ui, |ui| {
                        let mut draw_role_dropdown = |label: &str, var: &mut String| {
                            ui.label(label);
                            egui::ComboBox::from_id_salt(format!("role_{}", label))
                                .selected_text(if var == "IGNORE" {
                                    "IGNORE"
                                } else if var.is_empty() {
                                    "Default"
                                } else {
                                    self.mesh
                                        .system_for_selection(var)
                                        .map(|s| s.name.as_str())
                                        .unwrap_or("Default System")
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(var, "IGNORE".to_string(), "IGNORE")
                                        .on_hover_text(format!("Ignore imported nodes with role '{label}'."));
                                    ui.selectable_value(var, "".to_string(), "Default")
                                        .on_hover_text(format!(
                                            "Assign imported nodes with role '{label}' to the default system profile."
                                        ));
                                    for sys in self.mesh.available_systems() {
                                        ui.selectable_value(var, sys.id.clone(), sys.short_string_with(feet_first))
                                            .on_hover_text(format!(
                                                "Assign nodes with role '{label}' to the '{}' system profile.",
                                                sys.name
                                            ));
                                    }
                                })
                                .response
                                .on_hover_text(format!("System profile assigned to imported nodes with role '{label}'."));
                            ui.end_row();
                        };
                        draw_role_dropdown("Repeater", &mut self.node_import.role_system_repeater);
                        draw_role_dropdown("Room", &mut self.node_import.role_system_room);
                        draw_role_dropdown("Companion", &mut self.node_import.role_system_companion);
                        draw_role_dropdown("Sensor", &mut self.node_import.role_system_sensor);
                    });

                    ui.add_space(5.0);
                    ui.horizontal(|ui| {
                        ui.label("Region-less Nodes:")
                            .on_hover_text("If regions are specified above, determines how to handle nodes that don't report any region.");
                        let has_regions = !self.node_import.filter_regions.trim().is_empty();
                        crate::app::ui::enabled_group(ui,has_regions,"Enter a region filter to choose how to handle sites without a region.", |ui| {
                            egui::ComboBox::from_id_salt("regionless_dropdown")
                                .selected_text(if self.node_import.keep_regionless {
                                    "Always Keep"
                                } else {
                                    "Always Drop"
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.node_import.keep_regionless, true, "Always Keep")
                                        .on_hover_text("Keep and import nodes even if they do not specify a region.");
                                    ui.selectable_value(&mut self.node_import.keep_regionless, false, "Always Drop")
                                        .on_hover_text("Drop nodes that do not specify a region when region filtering is active.");
                                })
                                .response
                                .on_hover_text("How to handle nodes that lack regional metadata when region filtering is active.");
                        });
                    });

                    ui.separator();

                    if ui
                        .button("+ Add Source")
                        .on_hover_text("Add a new node source URL")
                        .clicked()
                    {
                        self.node_import.node_sources.push(NodeSource {
                            name: "New Source".to_string(),
                            url: "https://".to_string(),
                            source_type: NodeSourceType::LetsMeshApi,
                            enabled: true,
                        });
                        sources_changed = true;
                    }

                    ui.separator();
                    show_import_group_picker_ui(
                        ui,
                        "node_sources_group_picker",
                        &self.mesh,
                        &mut self.imports.online_import_group_target,
                        None,
                    );

                    ui.separator();
                    ui.label(egui::RichText::new("WARNING!").color(egui::Color32::RED).strong());
                    ui.label("Importing fetches data first. Your current network stays open until you accept the fetched nodes.");
                    ui.label("Downloaded data will be cached locally to speed up future imports.");
                    ui.label("Before replacing unsaved work, you can save it, choose not to save, or cancel.");

                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button("Close")
                            .on_hover_text("Close without importing")
                            .clicked()
                        {
                            close_requested = true;
                        }

                        let mut force_fetch = false;
                        let mut start_import = false;

                        let busy = self.node_import.importing_nodes.load(std::sync::atomic::Ordering::Relaxed);
                        if ui.add_enabled(!busy, egui::Button::new("Import (Use Cache)"))
                            .on_hover_text("Import with the filters shown here. Reuse cached source data when available.")
                            .on_disabled_hover_text("Finish or cancel the current import first.")
                            .clicked() {
                            close_requested = true;
                            force_fetch = false;
                            start_import = true;
                        }

                        if ui.add_enabled(!busy, egui::Button::new("Import (Force Fresh)"))
                            .on_hover_text("Fetch fresh source data, then import with the filters shown here.")
                            .on_disabled_hover_text("Finish or cancel the current import first.")
                            .clicked() {
                            close_requested = true;
                            force_fetch = true;
                            start_import = true;
                        }

                        if start_import {
                            self.document_save.source_import_epoch = Some(self.network_document.epoch);
                            // Cancel any previous job, then give this one a fresh cancellation
                            // flag and fresh result slots so a late finisher cannot write into them.
                            self.node_import.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                            self.node_import.cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                            self.node_import.importing_nodes.store(true, std::sync::atomic::Ordering::Relaxed);
                            self.node_import.fetched_nodes = std::sync::Arc::new(std::sync::Mutex::new(None));
                            self.node_import.fetch_error = std::sync::Arc::new(std::sync::Mutex::new(None));
                            self.node_import.status_logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

                            let job = ridgecast_engine::node_sources::NodeSourceImportJob {
                                sources: self.node_import.node_sources.clone(),
                                cache_dir: crate::app::config::CacheLayout::resolve(Some(
                                    &self.active_cache_root,
                                ))
                                .node_sources,
                                force_fetch,
                                download_generation: crate::engine::download_tracker::current_download_generation(),
                                filters: ridgecast_engine::node_sources::NodeImportFilters {
                                    regions: self.node_import.filter_regions.clone(),
                                    viewport: self.node_import.filter_viewport,
                                    distance: self.node_import.filter_distance,
                                    distance_km: self.node_import.filter_distance_km,
                                    keep_regionless: self.node_import.keep_regionless,
                                    visible_bounds: self.visible_bounds,
                                    system_repeater: self.node_import.role_system_repeater.clone(),
                                    system_room: self.node_import.role_system_room.clone(),
                                    system_companion: self.node_import.role_system_companion.clone(),
                                    system_sensor: self.node_import.role_system_sensor.clone(),
                                },
                                cancel: self.node_import.cancel.clone(),
                                logs: self.node_import.status_logs.clone(),
                                fetched_nodes: self.node_import.fetched_nodes.clone(),
                            };
                            std::thread::spawn(move || ridgecast_engine::node_sources::run(job));
                        }
                    });
                }));

            self.node_import.show_node_sources_window = open && !close_requested;
            if sources_changed {
                self.save_node_sources();
            }
        }
    }
}
