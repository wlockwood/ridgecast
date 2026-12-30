use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    /// "Prepare Offline Area": checks which terrain and land-cover tiles a region still lacks
    /// (on a worker, no download) and can then start the downloads. Polled every frame, even
    /// when closed, so a running preparation keeps updating its progress.
    pub fn show_offline_area_window(&mut self, ui: &mut egui::Ui) {
        self.offline_area
            .poll(&self.terrain_manager, &self.land_cover_manager);
        self.offline_area.poll_samples(
            &self.terrain_manager,
            &self.land_cover_manager,
            &self.population_manager,
            &self.radio_settings.propagation_settings,
        );
        if self.offline_area.needs_progress_check() {
            self.offline_area.check(
                self.terrain_manager.clone(),
                self.land_cover_manager.clone(),
                crate::app::repaint_wake(ui.ctx()),
            );
        }
        if !self.offline_area.open {
            if self.offline_area.preparing {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs(2));
            }
            return;
        }

        let mut open = self.offline_area.open;
        window_layout::fit_to_contents(
            egui::Window::new("Prepare Offline Area")
            .open(&mut open)
            .default_width(400.0)
            .min_width(360.0),
            ui.ctx(),
        )
            .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::OfflineArea);
                ui.label("Choose the geographic region to have available before disconnecting.")
                    .on_hover_text("Coordinates are decimal degrees. The region is independent of the current map viewport after selection.");
                let editing = !self.offline_area.preparing && !self.offline_area.checking();
                let map_area = self.map_area_bounds();
                if ui.add_enabled(editing && map_area.is_some(), egui::Button::new("Use Visible Map"))
                    .on_hover_text("Copy the current map extent into the editable region coordinates.")
                    .on_disabled_hover_text("Wait for an active area within the date line or enter coordinates directly.")
                    .clicked()
                    && let Some((west, south, east, north)) = map_area
                {
                    self.offline_area.select(crate::engine::terrain::RasterBounds { west, south, east, north });
                }

                let mut changed = false;
                crate::app::ui::enabled_group(ui,editing,"Wait for the current check or preparation to finish before changing the area.", |ui| {
                    ui.horizontal(|ui| {
                        changed |= ui.add(crate::app::ui::drag_value(&mut self.offline_area.west).speed(0.01).prefix("West "))
                            .on_hover_text("Western longitude in degrees, from -180 to 180.").changed();
                        changed |= ui.add(crate::app::ui::drag_value(&mut self.offline_area.east).speed(0.01).prefix("East "))
                            .on_hover_text("Eastern longitude in degrees, greater than west.").changed();
                    });
                    ui.horizontal(|ui| {
                        changed |= ui.add(crate::app::ui::drag_value(&mut self.offline_area.south).speed(0.01).prefix("South "))
                            .on_hover_text("Southern latitude in degrees, from -90 to 90.").changed();
                        changed |= ui.add(crate::app::ui::drag_value(&mut self.offline_area.north).speed(0.01).prefix("North "))
                            .on_hover_text("Northern latitude in degrees, greater than south.").changed();
                    });
                });
                if changed {
                    self.offline_area.changed();
                }
                if self.offline_area.bounds().is_none() {
                    ui.colored_label(egui::Color32::YELLOW, "Enter west < east and south < north within valid longitude and latitude ranges.");
                }

                let offline = self.terrain_manager.download_control_state()
                    == crate::engine::download_tracker::DownloadControlState::Offline;
                let checking = self.offline_area.checking();
                if ui.add_enabled(editing && self.offline_area.bounds().is_some(), egui::Button::new("Check Availability")).on_disabled_hover_text("Select an area and finish any active download before checking it.")
                    .on_hover_text("Inspect terrain and land-cover tile files for these coordinates on a background worker. No download starts.")
                    .clicked()
                {
                    self.offline_area.check(self.terrain_manager.clone(), self.land_cover_manager.clone(), crate::app::repaint_wake(ui.ctx()));
                }
                if sample_button(ui,editing && self.offline_area.bounds().is_some()).clicked() {
                    self.offline_area.sample_sources(self.terrain_manager.clone(),self.land_cover_manager.clone(),self.population_manager.clone(),self.radio_settings.propagation_settings.clone(),crate::app::repaint_wake(ui.ctx()));
                }
                if self.offline_area.sampling() && ui.button("Cancel sampling").on_hover_text("Stop the disk check without canceling other downloads.").clicked() {
                    self.offline_area.cancel_sampling();
                }
                if !self.offline_area.samples.is_empty(){
                    show_samples(ui,&self.offline_area.samples);
                }
                if checking {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Checking local cache…");
                    });
                }

                if let Some(report) = self.offline_area.report {
                    ui.separator();
                    ui.small(format!("Cache snapshot checked {}s ago", report.checked_at.elapsed().as_secs()));
                    if report.terrain_applicable {
                        ui.label(format!("Terrain: {} tile{} missing{}", report.terrain_missing,
                        if report.terrain_missing == 1 { "" } else { "s" },
                        if report.terrain_capped { " (count capped)" } else { "" }))
                        .on_hover_text("The worker checked the terrain tiles selected by the current terrain source configuration.");
                    } else {
                        ui.label("Terrain: no downloadable provider tiles apply to these bounds.");
                    }
                    if report.land_cover_applicable {
                        ui.label(format!("Land cover: {} tile{} missing{}", report.land_cover_missing,
                        if report.land_cover_missing == 1 { "" } else { "s" },
                        if report.land_cover_capped { " (count capped)" } else { "" }))
                        .on_hover_text("The check counts missing files from the automatic land-cover sources for this region. Use offline task readiness to check whether the samples you need have valid categories.");
                    } else {
                        ui.label("Land cover: no automatic land-cover source covers these bounds.");
                    }
                    if report.capped() {
                        ui.colored_label(egui::Color32::YELLOW,
                            "This region exceeds a per-request tile limit. Choose a smaller region and prepare it in parts.");
                    } else if self.offline_area.preparing {
                        ui.label("Preparing area… remaining counts update as files arrive.");
                    } else if report.ready() {
                        ui.colored_label(egui::Color32::LIGHT_GREEN,
                            "Checked terrain and land-cover files decoded from disk. Check your task for local gaps.");
                    } else if self.offline_area.cancelled {
                        ui.label("Preparation stopped. Check availability again before disconnecting.");
                    } else if report.has_missing_tiles() {
                        ui.label("Some tiles are missing or unreadable. Restore damaged files or download missing tiles online.");
                    }
                }
                if let Some(error) = &self.offline_area.error {
                    ui.colored_label(egui::Color32::RED, error);
                }
                if offline {
                    ui.label("Work Offline is enabled. Disable it in Downloads to fetch missing files.");
                }
                ui.label(egui::RichText::new(
                    "Checks downloadable terrain and land-cover tile files. Use Task Readiness to sample registered local rasters and other calculation inputs."
                ).small().weak());

                ui.separator();
                ui.horizontal(|ui| {
                    let can_prepare = !offline && !checking && !self.offline_area.preparing
                        && self.offline_area.report.is_some_and(|report| report.has_missing_tiles() && !report.capped());
                    if ui.add_enabled(can_prepare, egui::Button::new("Download Missing Tiles")).on_disabled_hover_text("Check an area for missing tiles and turn off Work Offline before starting downloads.")
                        .on_hover_text("Start background downloads for the selected terrain and land-cover region. Counts refresh from disk while preparation runs; check Downloads if tiles remain missing.")
                        .clicked()
                        && let Some(bounds) = self.offline_area.bounds()
                    {
                        self.offline_area.preparing = true;
                        self.offline_area.cancelled = false;
                        self.offline_area.error = None;
                        self.offline_area.last_progress = Some(std::time::Instant::now());
                        self.offline_area.download_generation = Some(
                            crate::engine::download_tracker::cancel_all_generation(),
                        );
                        self.terrain_manager.prefetch_area(bounds);
                        self.land_cover_manager.prefetch_area(bounds);
                        self.downloads.show_downloads_dialog = true;
                    }
                    if ui.add_enabled(self.offline_area.preparing, egui::Button::new("Cancel Downloads")).on_disabled_hover_text("There are no offline-area downloads to cancel.")
                        .on_hover_text("Cancel all active downloads, including work started outside this area, then leave the partial cache available.")
                        .clicked()
                    {
                        self.terrain_manager.cancel_downloads();
                        self.offline_area.preparing = false;
                        self.offline_area.cancelled = true;
                        self.offline_area.download_generation = None;
                        self.offline_area.check(self.terrain_manager.clone(), self.land_cover_manager.clone(), crate::app::repaint_wake(ui.ctx()));
                    }
                    if ui.button("Open Downloads")
                        .on_hover_text("Inspect transfer progress, failures, and the Work Offline switch.")
                        .clicked()
                    {
                        self.downloads.show_downloads_dialog = true;
                    }
                });
            }));
        self.offline_area.open = open;
        if self.offline_area.checking() || self.offline_area.preparing {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs(2));
        }
    }
}

fn sample_button(ui: &mut egui::Ui, enabled: bool) -> egui::Response {
    ui.add_enabled(enabled,egui::Button::new("Sample four layers"))
        .on_hover_text("Check terrain, land cover, LiDAR and population along both diagonals from disk. Large country files may take time to verify. No downloads.")
        .on_disabled_hover_text("Enter valid coordinates and wait for the active check or download to finish.")
}

fn show_samples(ui: &mut egui::Ui, samples: &[crate::engine::source_health::LayerAvailability]) {
    use crate::offline_task::Status;
    ui.separator();
    ui.label("Two diagonal paths · check your actual task before disconnecting");
    if let Some(age) = samples
        .first()
        .and_then(|s| s.checked_at)
        .and_then(|t| t.elapsed().ok())
    {
        ui.small(format!(
            "Disk check {} s ago · nominal resolutions",
            age.as_secs()
        ));
    }
    let mut previous = "";
    for item in samples {
        if item.dataset != previous {
            previous = &item.dataset;
            let name = match previous {
                "terrain" => "Terrain",
                "categorical_land_cover" => "Land cover",
                "measured_surfaces" => "LiDAR",
                _ => "Population",
            };
            let state = match item.local {
                Status::Ready => "verified",
                Status::Missing => "missing",
                Status::Partial => "partial",
                Status::Capped => "limit reached",
                Status::Unsupported => "unavailable",
            };
            ui.label(format!(
                "{name} · {state} · {}/{} probes",
                item.valid, item.requested
            ));
            if previous == "population" {
                ui.small("Country boxes are approximate. No sample means unknown population.");
                if item.routes.is_empty() {
                    ui.small("No enabled secure download route.");
                } else {
                    ui.small(format!("Configured routes · {}", item.routes.join(", ")));
                }
            }
        }
        let region = item
            .country
            .map(|code| format!("{code} · "))
            .unwrap_or_default();
        let resolution = item
            .resolution_m
            .map_or_else(|| "resolution unknown".into(), |m| format!("{m} m"));
        let year = item
            .vintage
            .map_or_else(|| "year unknown".into(), |y| y.to_string());
        let origin = if item.downloaded && item.sample_density.is_none() {
            " · downloaded this session · no usable sample"
        } else if item.downloaded {
            " · downloaded this session"
        } else {
            ""
        };
        let fallback = if item.fallback && previous == "measured_surfaces" {
            " · check categorical fallback"
        } else if item.fallback {
            " · fallback"
        } else {
            ""
        };
        ui.small(format!(
            "{region}{} · {resolution} · {year}{origin}{fallback}",
            item.provider
        ));
    }
    ui.separator();
}

#[test]
fn international_source_controls() {
    use crate::app::test_frame::RunTestFrame;
    let ctx = egui::Context::default();
    ctx.set_pixels_per_point(2.);
    let frame = |events, enabled, focus| {
        let mut position = egui::Pos2::ZERO;
        let mut clicked = false;
        let _ = ctx.run_test_frame(
            egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(420., 300.),
                )),
                ..Default::default()
            },
            |ui| {
                let response = sample_button(ui, enabled);
                if focus {
                    response.request_focus();
                }
                position = response.rect.center();
                clicked |= response.clicked();
            },
        );
        (position, clicked)
    };
    let pos = frame(vec![], true, false).0;
    let click = |pressed| {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    };
    frame(click(true), true, false);
    assert!(frame(click(false), true, false).1);
    frame(click(true), false, false);
    assert!(!frame(click(false), false, false).1);
    frame(vec![], true, true);
    assert!(
        frame(
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE
            }],
            true,
            false
        )
        .1
    );
}
