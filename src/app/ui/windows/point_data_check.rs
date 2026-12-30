use crate::engine::download_tracker::with_cached_downloads_only;
use crate::engine::itm_dsm::{self, MeasuredSurface, SupportDiagnostic};
use crate::engine::landcover::LandCoverClass;
use crate::engine::source_health::{self, SourceEvent};
use crate::engine::terrain::{ElevationSample, ElevationSource};
use eframe::egui;
use std::sync::{Arc, mpsc};

use super::RidgeCastApp;

type Point = (f64, f64);

#[derive(Default)]
pub(crate) struct PointDataCheck {
    point: Option<Point>,
    running: Option<(Point, mpsc::Receiver<PointData>)>,
    result: Option<Result<PointData, String>>,
}

struct PointData {
    elevation: ElevationSample,
    cover: Option<LandCoverClass>,
    surface: Option<MeasuredSurface>,
    support: Option<SupportDiagnostic>,
    recent: Vec<(&'static str, String, SourceEvent)>,
}

impl PointDataCheck {
    pub(crate) fn inspect(&mut self, point: Point) {
        self.point = Some(point);
        self.result = None;
    }

    fn poll(&mut self) {
        let Some((point, receiver)) = &self.running else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(data) => Ok(data),
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("The point check ended before returning data.".into())
            }
        };
        if self.point == Some(*point) {
            self.result = Some(result);
        }
        self.running = None;
    }
}

impl RidgeCastApp {
    pub(super) fn show_point_data_check(&mut self, ui: &mut egui::Ui) {
        self.downloads.point_data_check.poll();
        let Some((lat, lon)) = self.downloads.point_data_check.point else {
            return;
        };
        if self.downloads.point_data_check.result.is_none()
            && self.downloads.point_data_check.running.is_none()
        {
            let terrain = Arc::clone(&self.terrain_manager);
            let land_cover = Arc::clone(&self.land_cover_manager);
            let settings = self.radio_settings.propagation_settings.clone();
            let repaint = ui.ctx().clone();
            let (sender, receiver) = mpsc::channel();
            match std::thread::Builder::new()
                .name("point-data-check".into())
                .spawn(move || {
                    let data = with_cached_downloads_only(|| {
                        let elevation = terrain.get_elevation_sample_cached_only(lat, lon);
                        let cover = land_cover
                            .load_cached_tile_for_point_arc(lat, lon)
                            .map(|tile| LandCoverClass::from_value(tile.get_pixel(lat, lon)));
                        let surface = itm_dsm::cached_surface_at_with_settings(lat, lon, &settings);
                        let support = if surface.is_none() {
                            itm_dsm::cached_support_at_with_settings(lat, lon, &settings)
                        } else {
                            None
                        };
                        PointData {
                            elevation,
                            cover,
                            surface,
                            support,
                            recent: source_health::recent_at_point(lat, lon),
                        }
                    });
                    let _ = sender.send(data);
                    repaint.request_repaint();
                }) {
                Ok(_) => self.downloads.point_data_check.running = Some(((lat, lon), receiver)),
                Err(_) => {
                    self.downloads.point_data_check.result =
                        Some(Err("Could not start the point check.".into()))
                }
            }
        }

        ui.group(|ui| {
            ui.heading("Data at point");
            ui.label(format!("{lat:.5}, {lon:.5}"));
            ui.small("Checks this point against cached terrain and land cover and surfaces already loaded in memory.");
            match &self.downloads.point_data_check.result {
                Some(Ok(data)) => {
                    if data.elevation.source == ElevationSource::Fallback {
                        ui.label("Ground elevation · No usable cached sample");
                    } else {
                        ui.label(format!("Ground elevation · {} ({})", self.unit_system.height(data.elevation.elevation_m), data.elevation.source.label()));
                    }
                    ui.label(match &data.cover {
                        Some(cover) => format!("Land cover · {}", cover.label()),
                        None => "Land cover · No usable cached class".into(),
                    });
                    if let Some(surface) = &data.surface {
                        let height = self.unit_system.height(surface.obstruction_height_m);
                        let label = if surface.policy_usable() {
                            format!("Surface height above ground · {height}")
                        } else {
                            format!("Surface height above ground · {height} (rejected by ground policy)")
                        };
                        ui.label(label).on_hover_text(surface.evidence_description());
                    } else if let Some(support) = &data.support {
                        ui.label("Surface height above ground · No usable value").on_hover_text(support.to_string());
                    } else {
                        ui.label("Surface height above ground · No surface loaded at this point");
                    }
                    egui::CollapsingHeader::new("Recent transfers that cover this point")
                        .show(ui, |ui| {
                            if data.recent.is_empty() {
                                ui.small("No recent transfers with a recorded area covering this point.");
                            }
                            for (dataset, endpoint, event) in &data.recent {
                                ui.small(format!("{dataset} · {endpoint} · {}", event.description));
                            }
                        })
                        .header_response
                        .on_hover_text("Show transfer outcomes whose recorded area contains this point. A successful transfer can still leave gaps.");
                }
                Some(Err(error)) => {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Checking cached data…");
                    });
                }
            }

            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(self.downloads.point_data_check.result.is_some(), egui::Button::new("Check cache again")).on_disabled_hover_text("Wait for the point data check to return a result.")
                    .on_hover_text("Read the cache again after data or settings change. This makes no network requests.")
                    .clicked()
                {
                    self.downloads.point_data_check.inspect((lat, lon));
                }
                if ui.button("Close point check").on_hover_text("Hide this location's cache results.").clicked() {
                    self.downloads.point_data_check.point = None;
                    self.downloads.point_data_check.result = None;
                }
            });
        });
    }
}
