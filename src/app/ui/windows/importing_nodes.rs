use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

use super::show_import_group_picker_ui;

impl RidgeCastApp {
    /// Progress window for a running node-source import. The worker owns the shared result
    /// slots; the UI only `try_lock`s them so a busy worker never stalls a frame.
    /// "Use Imported Network" stages the nodes and goes through the unsaved-work check.
    pub fn show_importing_nodes_window(&mut self, ui: &mut egui::Ui) {
        let is_importing = self
            .node_import
            .importing_nodes
            .load(std::sync::atomic::Ordering::Relaxed);
        if is_importing {
            if self.is_online_network() {
                self.node_import
                    .cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.node_import
                    .importing_nodes
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                self.node_import.fetched_nodes = Default::default();
                return;
            }
            let result_summary =
                self.node_import
                    .fetched_nodes
                    .try_lock()
                    .ok()
                    .and_then(|result| {
                        result.as_ref().map(|result| {
                            (
                                result.nodes.len(),
                                result.loaded_sources,
                                result.failed_sources,
                                result.offline_sources,
                            )
                        })
                    });
            let finished = result_summary.is_some();
            let available = result_summary.is_some_and(|(nodes, _, _, _)| nodes > 0);
            let import_status_logs = self.node_import.status_logs.clone();
            let mut open = true;
            let mut cancel_clicked = false;
            let mut use_imported_clicked = false;
            window_layout::fit_to_contents(
                egui::Window::new("Importing Nodes")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(520.0)
                .min_width(400.0)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body_with_footer(ui, |ui| {
                    ui.horizontal(|ui| {
                        if let Some((nodes, loaded, failed, offline)) = result_summary {
                            let status = match (nodes, loaded, failed, offline) {
                                (0, 0, 0, 0) => "No node sources enabled.".into(),
                                (0, 0, _, _) => "No node source could be loaded.".into(),
                                (0, _, _, _) => "No nodes matched the selected filters.".into(),
                                (_, _, 0, 0) => format!("Loaded {nodes} matching nodes."),
                                _ => format!("Partial import: loaded {nodes} matching nodes."),
                            };
                            ui.label(status);
                            if failed > 0 || offline > 0 {
                                ui.weak(format!("{failed} source(s) failed, {offline} skipped offline."));
                            }
                        } else {
                            ui.spinner();
                            ui.label("Fetching data from node sources...");
                        }
                    });
                    ui.add_space(10.0);
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            if let Ok(logs) = import_status_logs.try_lock() {
                                for log in logs.iter() {
                                    ui.label(log);
                                }
                            }
                        });
                    if available {
                        ui.separator();
                        show_import_group_picker_ui(
                            ui,
                            "importing_nodes_group_picker",
                            &self.mesh,
                            &mut self.imports.online_import_group_target,
                            None,
                        );
                    }
                }, |ui| {
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button(if finished { "Close" } else { "Cancel" })
                            .on_hover_text("Cancel this operation and close dialog")
                            .clicked()
                        {
                            cancel_clicked = true;
                        }
                        if ui
                            .add_enabled(available, egui::Button::new("Use Imported Network"))
                            .on_hover_text("Replace the current network with the fetched nodes after checking for unsaved work. A failed or empty import keeps the current network.")
                            .on_disabled_hover_text(if finished { "There are no matching nodes to use. See source outcomes above." } else { "Wait for the import to finish." })
                            .clicked()
                        {
                            use_imported_clicked = true;
                        }
                    });
                    if !finished {
                        ui.ctx().request_repaint(); // ensure spinner updates
                    }
                }));
            if cancel_clicked {
                self.node_import
                    .cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.node_import
                    .importing_nodes
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                self.node_import.fetched_nodes = Default::default();
            } else if use_imported_clicked {
                let mut nodes_to_add = None;
                if let Ok(mut lock) = self.node_import.fetched_nodes.try_lock()
                    && let Some(result) = lock.take()
                {
                    nodes_to_add = Some(result.nodes);
                }

                if let Some(nodes) = nodes_to_add {
                    if self.document_save.source_import_epoch != Some(self.network_document.epoch) {
                        self.error_dialog = Some("The document changed while downloading nodes. Its work was retained; retry the import.".into());
                    } else if nodes.is_empty() {
                        self.error_dialog = Some("No nodes were imported. Your current network was retained; check the source errors and filters, then retry.".into());
                    } else {
                        self.document_save.staged_nodes = Some(nodes);
                        self.request_document_transition(
                            ui.ctx(),
                            crate::app::network_document::DocumentTransition::SourceImport,
                        );
                    }
                }
                self.node_import
                    .importing_nodes
                    .store(false, std::sync::atomic::Ordering::Relaxed);
            }
            if !open {
                self.node_import
                    .cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.node_import
                    .importing_nodes
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                self.node_import.fetched_nodes = Default::default();
            }
        }
    }
}
