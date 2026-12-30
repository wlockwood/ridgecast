use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

// `prefetch_area` visits each one-degree cell, including the integer upper
// boundary. Count the same cells here, including cached ones: a cached fallback
// does not mean that the preferred source will not also be downloaded.
fn visible_land_cover_area_too_large(bounds: crate::engine::terrain::RasterBounds) -> bool {
    let west = bounds.west.min(bounds.east).clamp(-180.0, 180.0).floor() as i32;
    let east = bounds.west.max(bounds.east).clamp(-180.0, 180.0).floor() as i32;
    let south = bounds.south.min(bounds.north).clamp(-90.0, 90.0).floor() as i32;
    let north = bounds.south.max(bounds.north).clamp(-90.0, 90.0).floor() as i32;
    (east - west + 1) * (north - south + 1) > 64
}

impl RidgeCastApp {
    /// Confirms a visible-area terrain download. The state is `(bounds, tile count, capped)`;
    /// `capped` means the request was cut to the tiles nearest the center.
    pub fn show_download_area_confirm(&mut self, ui: &mut egui::Ui) {
        let Some(estimate) = &self.downloads.show_download_area_confirm else {
            return;
        };
        let count = estimate.missing;
        let capped = estimate.capped;
        let applicable = estimate.applicable;
        let ctx = ui.ctx().clone();
        let mut open = true;
        window_layout::fit_to_contents(
            egui::Window::new("Download Visible Terrain")
                .open(&mut open)
                .collapsible(false)
                .resizable(false),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body(ui, |ui| {
                if count == 0 {
                    ui.label(if applicable {
                        "All tiles offered by the enabled elevation providers are already cached for this view."
                    } else {
                        "No enabled elevation provider offers downloads for this view."
                    });
                    if ui
                        .button("Terrain Settings…")
                        .on_hover_text("Review the enabled elevation providers and registered local elevation files.")
                        .clicked()
                    {
                        self.downloads.show_download_area_confirm = None;
                        self.layers.show_terrain_settings_window = true;
                    }
                    if ui
                        .button("OK")
                        .on_hover_text("Dismiss this dialog")
                        .clicked()
                    {
                        self.downloads.show_download_area_confirm = None;
                    }
                    return;
                }

                if capped {
                    ui.colored_label(
                        egui::Color32::from_rgb(230, 160, 30),
                        format!(
                            "The visible area is very large. Only the {} tiles nearest the \
                             center will download — zoom in to grab the rest in parts.",
                            count
                        ),
                    );
                } else {
                    ui.label(format!(
                        "Download {} terrain tile{} for the visible area?",
                        count,
                        if count == 1 { "" } else { "s" }
                    ));
                }
                ui.label(
                    egui::RichText::new(
                        "Full-detail tiles can be large (10m mirror tiles are ~400 MB each).",
                    )
                    .weak()
                    .small(),
                );

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .button("Download")
                        .on_hover_text("Start downloading terrain tiles in the background.")
                        .clicked()
                    {
                        if let Some(estimate) = self.downloads.show_download_area_confirm.take() {
                            self.terrain_manager.prefetch_areas(estimate.areas);
                        }
                        self.downloads.show_downloads_dialog = true;
                    }
                    if ui
                        .button("Cancel")
                        .on_hover_text("Close this dialog without downloading.")
                        .clicked()
                    {
                        self.downloads.show_download_area_confirm = None;
                    }
                });
            })
        });
        if !open {
            self.downloads.show_download_area_confirm = None;
        }
    }

    /// Land-cover counterpart of `show_download_area_confirm`.
    pub fn show_land_cover_download_area_confirm(&mut self, ui: &mut egui::Ui) {
        let Some(crate::app::VisibleLandCoverAvailability {
            bounds,
            missing: count,
            capped,
            applicable,
        }) = self.downloads.show_land_cover_download_area_confirm
        else {
            return;
        };
        let ctx = ui.ctx().clone();
        let mut open = true;
        window_layout::fit_to_contents(
            egui::Window::new("Download Visible Land Cover")
                .open(&mut open)
                .collapsible(false)
                .resizable(false),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body(ui, |ui| {
                if count == 0 {
                    ui.label(if applicable {
                        "The quick check found no missing land-cover files for the visible area. Some locations may still lack a category or higher-priority data."
                    } else {
                        "No automatic land-cover source applies to the visible area."
                    });
                    if ui
                        .button("OK")
                        .on_hover_text("Dismiss this dialog")
                        .clicked()
                    {
                        self.downloads.show_land_cover_download_area_confirm = None;
                    }
                    return;
                }

                if capped || visible_land_cover_area_too_large(bounds) {
                    ui.colored_label(
                        egui::Color32::from_rgb(230, 160, 30),
                        "The visible area covers more than 64 one-degree cells. Zoom in and download smaller areas in parts.",
                    );
                    if ui
                        .button("OK")
                        .on_hover_text("Close this dialog so you can zoom in.")
                        .clicked()
                    {
                        self.downloads.show_land_cover_download_area_confirm = None;
                    }
                    return;
                }
                ui.label(format!(
                    "Check and download land cover for the visible area? {} one-degree cell{} may need data. Other sources may also be downloaded to fill gaps.",
                    count,
                    if count == 1 { "" } else { "s" }
                ));
                ui.label(
                    egui::RichText::new("Land cover tiles can be large.")
                        .weak()
                        .small(),
                );

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .button("Download")
                        .on_hover_text("Start downloading land cover tiles in the background.")
                        .clicked()
                    {
                        self.land_cover_manager.prefetch_area(bounds);
                        self.downloads.show_land_cover_download_area_confirm = None;
                        self.downloads.show_downloads_dialog = true;
                    }
                    if ui
                        .button("Cancel")
                        .on_hover_text("Close this dialog without downloading.")
                        .clicked()
                    {
                        self.downloads.show_land_cover_download_area_confirm = None;
                    }
                });
            })
        });
        if !open {
            self.downloads.show_land_cover_download_area_confirm = None;
        }
    }
}

#[cfg(test)]
mod visible_land_cover_limit_tests {
    use super::*;

    #[test]
    fn visible_download_limit_counts_all_visited_cells_including_edges() {
        use crate::engine::terrain::RasterBounds;
        let bounds = |west, south, east, north| RasterBounds {
            west,
            south,
            east,
            north,
        };
        assert!(!visible_land_cover_area_too_large(bounds(
            0.0, 0.0, 7.9, 7.9
        )));
        assert!(visible_land_cover_area_too_large(bounds(
            0.0, 0.0, 8.0, 7.9
        )));
        assert!(visible_land_cover_area_too_large(bounds(
            8.0, 7.9, 0.0, 0.0
        )));
    }
}
