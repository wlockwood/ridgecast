use super::download_row;
use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    /// Downloads window: global offline/pause/cancel controls, circuit-breaker notices, and a
    /// per-transfer list. Reads the shared download tracker each frame and repaints on a timer
    /// while transfers are active.
    pub fn show_downloads_dialog(&mut self, ui: &mut egui::Ui) {
        if self.downloads.show_downloads_dialog {
            let mut open = self.downloads.show_downloads_dialog;
            window_layout::fit_to_contents(
                egui::Window::new("Downloads")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(580.0)
                .min_width(500.0),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Downloads);
                    use crate::engine::download_tracker::{
                        DownloadControlState, DownloadRecovery, DownloadStatus, DownloadTrigger,
                    };

                    let control_state = self.terrain_manager.download_control_state();
                    let mut offline = control_state == DownloadControlState::Offline;
                    if ui
                        .add_enabled(self.starter.is_none(),egui::Checkbox::new(&mut offline, "Work offline")).on_disabled_hover_text("Starter scenarios stay offline. Choose New Network or open another project to leave.")
                        .on_hover_text(
                            "Prevents new data requests, including basemap tiles and geocoding. \
                             Tracked downloads pause at their next checkpoint. Requests already \
                             sent may finish. Cached data stays available.",
                        )
                        .changed()
                    {
                        self.set_work_offline(offline);
                    }

                    let downloads = self.downloads.snapshot.clone();
                    let total_network_mib_per_s: f64 = downloads.iter().map(|d| d.rate_mib_per_s()).sum();
                    let has_in_progress = downloads
                        .iter()
                        .any(|d| d.status != DownloadStatus::Failed);
                    ui.horizontal(|ui| {
                        match control_state {
                            DownloadControlState::Running => {
                                if ui
                                    .button("⏸ Pause all")
                                    .on_hover_text(
                                        "Momentarily pause active downloads and queued work. \
                                         Downloads can resume where they left off.",
                                    )
                                    .clicked()
                                {
                                    self.terrain_manager.pause_downloads();
                                }
                            }
                            DownloadControlState::Paused => {
                                if ui.button("▶ Resume all")
                                    .on_hover_text("Resume all paused downloads")
                                    .clicked() {
                                    self.terrain_manager.resume_downloads();
                                }
                            }
                            DownloadControlState::Offline => {
                                ui.add_enabled(false, egui::Button::new("⏸ Paused (offline)")).on_disabled_hover_text("Turn off Work Offline to allow new requests and resume downloads.").on_hover_text("Downloads are paused while Work Offline is on.");
                            }
                        }
                        if ui
                            .add_enabled(
                                has_in_progress || self.terrain_manager.prefetch_progress().is_some(),
                                egui::Button::new("✖ Cancel all"),
                            ).on_disabled_hover_text("There are no active or queued downloads to cancel.")
                            .on_hover_text(
                                "Cancel active downloads and discard queued terrain-prefetch work.",
                            )
                            .clicked()
                        {
                            self.terrain_manager.cancel_downloads();
                            self.downloads.selected_download_id = None;
                            self.downloads.selected_download_bounds = None;
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.colored_label(
                                if total_network_mib_per_s > 0.0 {
                                    egui::Color32::from_rgb(100, 210, 100)
                                } else {
                                    egui::Color32::GRAY
                                },
                                format!("{:.2} MiB/s", total_network_mib_per_s),
                            )
                            .on_hover_text("Combined network download bandwidth across all active files");
                            ui.label(egui::RichText::new("Total Speed:").strong())
                                .on_hover_text("Total network download bandwidth currently in use");
                        });
                    });
                    ui.separator();

                    self.show_point_data_check(ui);
                    self.node_import.source_results.show(ui, &mut self.clipboard_tasks, &mut self.layers.show_terrain_settings_window);
                    ui.separator();

                    let any_running = downloads.iter().any(|d| d.status == DownloadStatus::Running);
                    let failed_count = downloads.iter().filter(|d| d.status == DownloadStatus::Failed).count();
                    let retry_config = (failed_count > 0).then(|| self.terrain_manager.config());
                    let retry_available = |item: &crate::engine::download_tracker::ActiveDownload| {
                        item.status == DownloadStatus::Failed
                            && retry_config.as_ref().is_some_and(|config| item.recovery.enabled(config))
                    };
                    let retry_count = downloads.iter().filter(|item| retry_available(item)).count();
                    let running = self.terrain_manager.download_control_state() == DownloadControlState::Running;
                    let retry_disabled_reason = match self.terrain_manager.download_control_state() {
                        DownloadControlState::Offline => "Turn off Work Offline to retry downloads.",
                        DownloadControlState::Paused => "Resume downloads before retrying.",
                        DownloadControlState::Running => "Enable the download's source in Terrain & Geodata Settings first.",
                    };
                    if any_running {
                        ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
                    }

                    if failed_count > 1 {
                        ui.horizontal(|ui| {
                            if ui.button("Clear all failed")
                                .on_hover_text("Remove all failed downloads from the list")
                                .clicked() {
                                for dl in downloads.iter().filter(|d| d.status == DownloadStatus::Failed) {
                                    crate::engine::download_tracker::unregister_download(&dl.id);
                                }
                            }
                            if ui.add_enabled(running && retry_count > 0, egui::Button::new("Retry supported failures"))
                                .on_hover_text("Retry failed terrain and land-cover transfers from enabled sources. Other failures have their own recovery actions.")
                                .on_disabled_hover_text(if running { "No failed rows can be retried from enabled sources here." } else { retry_disabled_reason })
                                .clicked() {
                                for dl in downloads.iter().filter(|item| retry_available(item)) {
                                    self.retry_tracked_download(dl);
                                }
                            }
                        });
                        ui.separator();
                    }

                    let downloads_advanced = self
                        .surface_level(crate::app::UiSurface::StatusBar)
                        .allows(crate::app::InterfaceLevel::Advanced);
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        if downloads.is_empty() {
                            ui.vertical_centered(|ui| {
                                ui.add_space(20.0);
                                ui.label(egui::RichText::new("No active downloads").italics().weak());
                                ui.add_space(20.0);
                            });
                        } else {
                            for dl in downloads.iter() {
                                let is_selected = self.downloads.selected_download_id.as_ref() == Some(&dl.id);
                                let response = ui.push_id(&dl.id, |ui| {
                                    ui.group(|ui| {
                                        download_row::columns(ui, |ui, column| match column {
                                            download_row::Column::Details => {
                                                let is_lidar = dl.download_type.starts_with("LiDAR");
                                                let label_text = if !downloads_advanced && is_lidar {
                                                    "Type: Surface elevation data".to_string()
                                                } else {
                                                    format!("Type: {}", dl.download_type)
                                                };
                                                let type_label = download_row::line(ui, egui::RichText::new(label_text).strong());
                                                if downloads_advanced && dl.download_type.starts_with("LiDAR point cloud") {
                                                    type_label.on_hover_text("This row groups whole compressed EPT point-cloud files. Files include points outside the corridor that are discarded during processing. The byte count is data transferred so far, not the finished LiDAR grid size; the batch has no known total byte count for an ETA.");
                                                }
                                                download_row::line(ui, format!("Resolution: {}", dl.resolution));
                                                download_row::activity(ui, dl.activity.as_deref(), dl.last_update_time.elapsed().as_secs());
                                                download_row::line(ui, format!(
                                                    "Triggered by: {}",
                                                    dl.request_context
                                                        .as_ref()
                                                        .map(crate::engine::download_tracker::DownloadContext::label)
                                                        .unwrap_or_else(|| dl.trigger.label().to_string())
                                                ));
                                                // An explicit button rather than a whole-row click:
                                                // an overlay interact over the row would sit on
                                                // top of the buttons and swallow their clicks.
                                                if ui
                                                    .small_button("Show on map")
                                                    .on_hover_text(
                                                        "Center and zoom the map on what this download is for — \
                                                         the two nodes of a link, every link of a node, or the \
                                                         tile itself — and outline the downloaded area",
                                                    )
                                                    .clicked()
                                                {
                                                    self.downloads.selected_download_id = Some(dl.id.clone());
                                                    self.downloads.selected_download_bounds = Some(dl.bounds);
                                                    let framed = self.download_focus_bounds(dl);
                                                    self.fit_bounds(
                                                        framed.west,
                                                        framed.east,
                                                        framed.south,
                                                        framed.north,
                                                    );
                                                }
                                            }
                                            download_row::Column::Timing => {
                                                let (lat, lon) = dl.upper_left_point();
                                                download_row::line(ui, format!("UL Point: {:.2}°, {:.2}°", lat, lon));
                                                let eta_str = match dl.status {
                                                    DownloadStatus::Failed => "Failed".to_string(),
                                                    DownloadStatus::Paused => "Paused".to_string(),
                                                    DownloadStatus::Running => match dl.eta() {
                                                        Some(d) => format!("{:.1}s remaining", d.as_secs_f64()),
                                                        None if dl.total_bytes.is_none() => "ETA unavailable".to_string(),
                                                        None => "Estimating ETA...".to_string(),
                                                    },
                                                };
                                                download_row::line(ui, eta_str);
                                                download_row::line(ui, format!("Rate: {:.2} MiB/s", dl.rate_mib_per_s()))
                                                    .on_hover_text("Current transfer speed for this download in MiB/s");
                                            }
                                            download_row::Column::Progress => {
                                                if let Some(work) = dl.work {
                                                    download_row::work_counts(ui, work);
                                                }
                                                let size_str = match dl.total_bytes {
                                                    Some(total) => format!("{:.2} / {:.2} MB", dl.bytes_downloaded as f64 / 1_048_576.0, total as f64 / 1_048_576.0),
                                                    None => format!("{:.2} MB", dl.bytes_downloaded as f64 / 1_048_576.0),
                                                };

                                                if dl.status == DownloadStatus::Failed {
                                                    download_row::line(ui, egui::RichText::new("Download Failed").color(egui::Color32::from_rgb(220, 50, 50)))
                                                        .on_hover_text(dl.failure_detail.as_deref().unwrap_or("The provider did not complete the transfer."));
                                                    download_row::line(ui, size_str);
                                                    ui.horizontal_wrapped(|ui| {
                                                        if dl.recovery.supports_direct_retry() {
                                                            if ui.add_enabled(running && retry_available(dl), egui::Button::new("Retry"))
                                                                .on_hover_text("Retry this tile download using the current source settings.")
                                                                .on_disabled_hover_text(retry_disabled_reason)
                                                                .clicked()
                                                            {
                                                                self.retry_tracked_download(dl);
                                                            }
                                                        } else {
                                                            match dl.recovery {
                                                                DownloadRecovery::Amateur => {
                                                                    if ui.button("Open Amateur Radio").on_hover_text("Open the FCC catalog controls to refresh the database again.").clicked() {
                                                                        self.amateur.show_window = true;
                                                                    }
                                                                }
                                                                DownloadRecovery::Population | DownloadRecovery::Lidar => {
                                                                    if ui.button("Open source settings").on_hover_text("Check the configured source and then rerun the original calculation.").clicked() {
                                                                        if dl.recovery == DownloadRecovery::Population {
                                                                            self.population_manager.clear_failed(&dl.id);
                                                                        }
                                                                        self.layers.show_terrain_settings_window = true;
                                                                    }
                                                                }
                                                                DownloadRecovery::Water => {
                                                                    if dl.trigger == DownloadTrigger::SiteFinderWater
                                                                        && ui.button("Open Site Finder").on_hover_text("Open Site Finder to revisit the scan that requested water data.").clicked()
                                                                    {
                                                                        self.site_scan.show_site_finder_window = true;
                                                                    }
                                                                }
                                                                _ => {
                                                                    ui.small("Restart the original operation.");
                                                                }
                                                            }
                                                        }
                                                        if ui.button("Dismiss")
                                                            .on_hover_text("Remove this item from the list")
                                                            .clicked() {
                                                            crate::engine::download_tracker::unregister_download(&dl.id);
                                                            if is_selected {
                                                                self.downloads.selected_download_id = None;
                                                                self.downloads.selected_download_bounds = None;
                                                            }
                                                        }
                                                    });
                                                } else if dl.status == DownloadStatus::Paused {
                                                    download_row::line(ui, egui::RichText::new("Paused").color(egui::Color32::from_rgb(230, 160, 30)));
                                                    download_row::line(ui, size_str);
                                                    if let Some(pct) = dl.percent_complete() {
                                                        ui.add(egui::ProgressBar::new(pct).desired_width(ui.available_width()).show_percentage());
                                                    }
                                                } else {
                                                    download_row::line(ui, size_str);
                                                    if let Some(pct) = dl.percent_complete() {
                                                        ui.add(egui::ProgressBar::new(pct).desired_width(ui.available_width()).show_percentage());
                                                    } else {
                                                        ui.spinner();
                                                    }
                                                }
                                            }
                                        });

                                        if let Some(uri) = &dl.uri {
                                            ui.add_space(2.0);
                                            ui.collapsing("URI", |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.hyperlink_to("🔗 Open link", uri)
                                                        .on_hover_text("Open download URI in default browser");
                                                    ui.add_space(8.0);
                                                    if ui
                                                        .add_enabled(self.clipboard_tasks.copy.is_none(), egui::Button::new("📋 Copy").small()).on_disabled_hover_text("Wait for the current clipboard copy to finish.")
                                                        .on_hover_text("Copy full download URI to clipboard")
                                                        .clicked()
                                                    {
                                                        self.clipboard_tasks.copy(uri.clone(), ui.ctx());
                                                    }
                                                });
                                                let mut uri_text = uri.as_str();
                                                ui.add(
                                                    egui::TextEdit::multiline(&mut uri_text)
                                                        .font(egui::TextStyle::Monospace)
                                                        .desired_rows(1)
                                                        .desired_width(f32::INFINITY),
                                                ).on_hover_text("Select text to copy part of the download address.");
                                            }).header_response.on_hover_text("Inspect, open or copy the address used for this download.");
                                        }
                                    }).response
                                }).inner;

                                if is_selected {
                                    ui.painter().rect(
                                        response.rect,
                                        4.0,
                                        egui::Color32::TRANSPARENT,
                                        egui::Stroke::new(2.0, ui.visuals().selection.stroke.color),
                                        egui::StrokeKind::Inside,
                                    );
                                }
                            }
                        }
                    });
                }));
            if !open {
                self.downloads.show_downloads_dialog = false;
                self.downloads.selected_download_id = None;
                self.downloads.selected_download_bounds = None;
            }
        }
    }

    fn retry_tracked_download(&self, download: &crate::engine::download_tracker::ActiveDownload) {
        use crate::engine::download_tracker::{DownloadControlState, DownloadRecovery};
        if self.terrain_manager.download_control_state() != DownloadControlState::Running {
            return;
        }
        match download.recovery {
            DownloadRecovery::Terrain(source) => self
                .terrain_manager
                .restart_download(download.bounds, source),
            DownloadRecovery::LandCover => {
                self.land_cover_manager.restart_download(download.bounds)
            }
            _ => {}
        }
    }
}
