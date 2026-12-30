use super::*;

impl RidgeCastApp {
    /// The bottom status bar: save state, link and coverage progress with ETAs, LiDAR storage
    /// warning, and a right-aligned downloads summary. Only reads shared progress state, so it is
    /// cheap; it requests a timed repaint while downloads are active so counts keep updating.
    pub(crate) fn show_status_bar(&mut self, ui: &mut egui::Ui) {
        let hidden_settings = !self.experimental_enabled() && self.uses_experimental_settings();
        let mut enable_experimental = false;
        crate::app::ui::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::StatusBar),
            || {
                let advanced =
                    crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                egui::Panel::bottom("status_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                let ham_links_active = advanced && self.amateur.is_calculating_candidate_links();
                if self.link_run.is_calculating {
                    let hover = format!("{}\n\n{}", self.link_run.status, step_hover(&self.link_run.link_phases));
                    let link_label = ui.link(egui::RichText::new("Links").underline()).on_hover_text(&hover);
                    let bar = status_progress(
                        ui,
                        self.link_run.progress,
                        crate::app::ui::calculation_dialog::overall_text(
                            self.link_run.progress,
                            self.link_run.start_time,
                        ),
                    );
                    if link_label.clicked() | progress_link(bar, hover) {
                        self.show_calculation_dialog = true;
                    }
                } else {
                    ui.label("Links");
                    let count = self.mesh.links().count();
                    let status = if self.link_run.links_superseded {
                        format!("Incomplete ({count})")
                    } else {
                        format!("Calculated ({count})")
                    };
                    status_readout(ui, &status).on_hover_text(status);
                }

                let coverage = self.current_full_coverage();
                if self.coverage_run.is_calculating_coverage || ham_links_active || coverage.is_some()
                    || self.coverage_run.display_preview || self.coverage_run.canceled || self.coverage_run.pending_coverage_request.is_some() {
                    ui.separator();
                    if self.coverage_run.is_calculating_coverage {
                        let (progress, text) = self.coverage_run.coverage_progress_meter();
                        let mut hover = step_hover(&self.coverage_run.phases);
                        let work = self.node_work.coverage_summary(self.coverage_run.active_coverage_version);
                        if let Some(activity) = work.activity_text(self.coverage_engine_name()) {
                            hover = format!("{activity}\n\n{hover}");
                        }
                        let label = ui.link(egui::RichText::new("Coverage").underline()).on_hover_text(&hover);
                        let bar = status_progress(ui, progress, text);
                        if label.clicked() | progress_link(bar, hover) {
                            self.show_calculation_dialog = true;
                        }
                    } else {
                        ui.label("Coverage");
                        let status = if let Some(coverage) = coverage {
                            if coverage.outcome.unavailable_paths > 0 { "Terrain gaps" }
                            else if coverage.outcome.visible_cells == 0 { "No coverage" }
                            else { "Complete" }
                        } else if self.coverage_run.pending_coverage_request.is_some() {
                            "Awaiting approval"
                        } else if self.coverage_run.canceled {
                            "Canceled"
                        } else if self.coverage_run.display_preview {
                            "Drag preview"
                        } else {
                            "Idle"
                        };
                        status_readout(ui, status);
                    }
                }

                if ham_links_active {
                    ui.separator();
                    let hover = format!(
                        "{}\n\nClick to open Calculation Progress.",
                        self.amateur.operation_message
                    );
                    let label = ui.link(egui::RichText::new("Ham links").underline()).on_hover_text(&hover);
                    let progress = self.amateur.operation_progress;
                    let bar = status_progress(
                        ui,
                        progress,
                        crate::app::ui::calculation_dialog::overall_text(
                            progress,
                            self.amateur.analysis_started_at,
                        ),
                    );
                    if label.clicked() | progress_link(bar, hover) {
                        self.show_calculation_dialog = true;
                    }
                }

                if !self.is_online_network() {
                    ui.separator();
                    self.show_document_save_status(ui);
                }

                if hidden_settings {
                    ui.separator();
                    enable_experimental = ui
                        .button("Experimental settings in use")
                        .on_hover_text("Results include custom frequencies, co-located radios, channel settings or drive-test corrections from this project. Click to switch to Experimental mode and see them.")
                        .clicked();
                }

                if advanced && self.amateur.is_loading_viewport() {
                    ui.separator();
                    ui.label("Amateur licenses");
                    ui.add(
                        egui::ProgressBar::new(0.0)
                            .animate(true)
                            .text("Loading…")
                            .desired_width(130.0),
                    )
                    .on_hover_text("Loading amateur licenses for the visible map");
                } else if advanced && self.amateur.is_viewport_too_broad() {
                    ui.separator();
                    ui.label(
                        egui::RichText::new("Amateur licenses: zoom in to display")
                            .color(ui.visuals().weak_text_color()),
                    );
                }

                if self.height_study.show_impact
                    && ui.button("Height impact map")
                        .on_hover_text("Green cells gained coverage and red cells lost it in the last height comparison. Click to reopen the study or hide the impact layer.")
                        .clicked()
                {
                    self.open_height_study();
                }
                if !self.height_study.show_impact
                    && self.packet_delivery.active_overlay(self.packet_delivery_context()).is_some()
                    && ui.button("Show RF coverage")
                        .on_hover_text("The map is showing Packet Delivery probabilities. Click to restore the normal RF coverage layer.")
                        .clicked()
                {
                    self.packet_delivery.hide_probability_overlay();
                    ui.ctx().request_repaint();
                }

                // The shared notice is "<headline>\n<warning>"; only the warning part is surfaced,
                // and only for the run that is actually active.
                let lidar_warning = [
                    (self.link_run.is_calculating, &self.link_run.link_lidar_storage),
                    (self.coverage_run.is_calculating_coverage, &self.coverage_run.lidar_storage),
                ]
                .into_iter()
                .filter(|(active, _)| *active)
                .find_map(|(_, storage)| {
                    storage
                        .try_lock().ok()?
                        .as_ref()
                        .and_then(|notice| {
                            notice
                                .split_once('\n')
                                .map(|(_, warning)| warning.to_string())
                        })
                });
                if advanced
                    && let Some(warning) = lidar_warning
                    && ui
                        .button(egui::RichText::new("⚠ LiDAR storage").color(egui::Color32::YELLOW))
                        .on_hover_text(warning)
                        .clicked()
                {
                    self.show_calculation_dialog = true;
                }

                // Right-aligned background downloads/decodes indicator
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    use crate::engine::download_tracker::DownloadStatus;
                    let downloads = self.downloads.snapshot.clone();
                    let running = downloads
                        .iter()
                        .filter(|d| d.status == DownloadStatus::Running)
                        .count();
                    let running_batches = downloads
                        .iter()
                        .filter(|d| d.status == DownloadStatus::Running)
                        .filter_map(|d| d.work);
                    let batch_count = running_batches.clone().count();
                    let pending: usize = running_batches.map(|work| work.pending()).sum();
                    let failed = downloads
                        .iter()
                        .filter(|d| d.status == DownloadStatus::Failed)
                        .count();
                    let paused = downloads
                        .iter()
                        .filter(|d| d.status == DownloadStatus::Paused)
                        .count();
                    let control_state = self.terrain_manager.download_control_state();
                    let cooling = crate::engine::source_health::cooldown_count();

                    // Prefetch progress is only worth showing here while the Downloads window
                    // has something to show for it; otherwise the click opens an empty list.
                    let prefetch_active = self.terrain_manager.prefetch_progress().is_some();
                    let prefetch = self
                        .terrain_manager
                        .prefetch_progress()
                        .filter(|_| !downloads.is_empty());
                    if running > 0 || prefetch.is_some() {
                        ui.spinner();
                    }

                    let mut parts = Vec::new();
                    if let Some((done, total)) = prefetch {
                        parts.push(format!("prefetching terrain {}/{}", done, total));
                    }
                    if batch_count > 0 {
                        parts.push(format!("LiDAR {pending} pending"));
                    }
                    let other_downloads = running - batch_count;
                    if other_downloads > 0 {
                        parts.push(format!(
                            "{} download{} active",
                            other_downloads,
                            if other_downloads == 1 { "" } else { "s" }
                        ));
                    }
                    if failed > 0 {
                        parts.push(format!("{} failed", failed));
                    }
                    match control_state {
                        crate::engine::download_tracker::DownloadControlState::Offline => {
                            parts.push("offline".to_string());
                        }
                        crate::engine::download_tracker::DownloadControlState::Paused => {
                            parts.push(format!("{} paused", paused));
                        }
                        crate::engine::download_tracker::DownloadControlState::Running => {}
                    }
                    if cooling > 0 {
                        parts.push(format!("{cooling} source{} cooling down", if cooling == 1 { "" } else { "s" }));
                    }
                    let (label_text, color) = if parts.is_empty() {
                        (
                            "Downloads: idle".to_string(),
                            ui.visuals().text_color(),
                        )
                    } else if failed > 0
                        || cooling > 0
                        || control_state
                            != crate::engine::download_tracker::DownloadControlState::Running
                    {
                        (parts.join("  |  "), egui::Color32::from_rgb(220, 90, 60))
                    } else {
                        (parts.join("  |  "), ui.visuals().text_color())
                    };

                    let response = ui
                        .add(egui::Button::new(egui::RichText::new(label_text).color(color)).small().frame(true))
                        .on_hover_text("Click to open the downloads window");
                    if response.clicked() {
                        self.downloads.show_downloads_dialog = !self.downloads.show_downloads_dialog;
                    }

                    if running > 0
                        || prefetch_active
                        || cooling > 0
                        || control_state
                            != crate::engine::download_tracker::DownloadControlState::Running
                    {
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(500));
                    }
                });
            });
            if self.is_online_network() {
                ui.separator();
                ui.horizontal_wrapped(|ui| self.show_document_save_status(ui));
            }
        });
            },
        );
        if enable_experimental {
            self.set_interface_mode(crate::app::InterfaceMode::Experimental, ui.ctx());
        }
    }
}
