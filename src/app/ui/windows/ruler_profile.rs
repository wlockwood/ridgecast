use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;
use egui_plot::{Line, Plot, PlotPoints};

impl RidgeCastApp {
    /// Terrain profile along the measured ruler path. Shows a spinner while the worker-sampled
    /// profile is pending; closing the window only hides it.
    pub fn show_ruler_profile_window(&mut self, ui: &mut egui::Ui) {
        if !self.ruler.profile_visible {
            return;
        }

        let mut is_open = true;
        window_layout::fit_to_contents(
            egui::Window::new("Ruler Terrain Profile")
                .open(&mut is_open)
                .default_width(600.0)
                .resizable(true),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                crate::app::ui::tool_guides::button(
                    ui,
                    crate::app::ui::tool_guides::ToolGuide::Ruler,
                );
                if let Some(profile) = &self.ruler.profile {
                    let measured = profile.samples.iter().filter_map(|&(_, value)| value);
                    let missing = profile.samples.len() - measured.clone().count();
                    let (min_elevation_m, max_elevation_m) = measured.fold(
                        (f64::INFINITY, f64::NEG_INFINITY),
                        |(min, max), elevation_m| {
                            (min.min(elevation_m), max.max(elevation_m))
                        },
                    );
                    ui.label(format!(
                        "Path: {}",
                        crate::app::format_ruler_distance(
                            profile.total_distance_m,
                            self.unit_system
                        ),
                    ));
                    if min_elevation_m.is_finite() {
                        ui.label(format!("Sampled terrain: {}–{}", self.unit_system.height(min_elevation_m), self.unit_system.height(max_elevation_m)));
                    }
                    if missing > 0 {
                        ui.weak(format!("Terrain source unavailable for {missing} of {} samples. Gaps are shown in the profile.", profile.samples.len()));
                    }
                    // Capped the same way as the link profile: without this the
                    // chart's height follows the window's width and runs off the
                    // bottom of a wide window.
                    let plot_height = (ui.available_width() / 2.0).min(ui.available_height());
                    let plot = Plot::new("ruler_terrain_profile_plot")
                        .allow_zoom(true)
                        .allow_drag(true)
                        .view_aspect(2.0)
                        .x_axis_formatter({
                            let units = self.unit_system;
                            move |mark, _| units.distance(mark.value)
                        })
                        .y_axis_formatter({
                            let units = self.unit_system;
                            move |mark, _| units.stacked_elevation(mark.value)
                        })
                        .height(plot_height);
                    if min_elevation_m.is_finite() {
                        plot.show(ui, |plot_ui| {
                            for (index, chunk) in profile.samples.split(|(_, elevation)| elevation.is_none()).filter(|chunk| !chunk.is_empty()).enumerate() {
                                let points: PlotPoints = chunk.iter().filter_map(|(distance, elevation)| elevation.map(|z| [*distance, z])).collect();
                                plot_ui.line(Line::new("Terrain", points).id(egui::Id::new(("ruler_terrain_segment", index))).color(egui::Color32::from_rgb(139, 69, 19)));
                            }
                        });
                    }
                } else if self.ruler.profile_pending_revision.is_some() {
                    ui.spinner();
                    ui.label("Sampling terrain along the measured path...");
                } else {
                    ui.label("Add at least two ruler points to view a terrain profile.");
                }
            })
        });
        if !is_open {
            self.ruler.profile_visible = false;
        }
    }
}
