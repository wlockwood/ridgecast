//! Edit the shared clutter assumptions by source class or modeling category.

use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use crate::app::units::UnitSystem;
use crate::engine::landcover::{LandCoverClass, LandCoverConfig, worldcover_crosswalk};
use eframe::egui;

impl RidgeCastApp {
    /// Land Cover settings window. Apply clutter edits after their drag settles.
    pub fn show_land_cover_settings(&mut self, ui: &mut egui::Ui) {
        if self.layers.show_land_cover_settings {
            let mut open = self.layers.show_land_cover_settings;
            let mut propagation_changed = false;
            window_layout::fit_to_contents(
                egui::Window::new("Land Cover Settings")
                .open(&mut open)
                .collapsible(false)
                .default_width(460.0)
                .min_width(380.0),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::LandCover);
                    ui.label("Use land-cover categories to estimate signal loss through trees and buildings.");
                    ui.small("NLCD takes priority in the US. Registered crops and automatic regional data fill available gaps.");
                    ui.add_space(5.0);

                    if ui
                        .checkbox(
                            &mut self.land_cover_config.enabled,
                            "Enable Land Cover in Propagation",
                        )
                        .on_hover_text(
                            "Add class-specific vegetation and building clutter to ITM calculations. The terrain-diffraction approximation uses the selected elevation profile and does not apply an endpoint-clutter correction.",
                        )
                        .changed()
                    {
                        propagation_changed = true;
                    }
                    if ui
                        .checkbox(
                            &mut self.layers.show_land_cover_overlay,
                            "Show Land Cover Overlay on Map",
                        )
                        .on_hover_text(
                            "Show cached land-cover categories from NLCD, registered crops and automatic sources. This changes map visibility only.",
                        )
                        .changed()
                    {
                        self.save_map_settings();
                        ui.ctx().request_repaint();
                    }

                    if self.radio_settings.propagation_settings.model
                        == crate::engine::propagation::PropagationModel::ItmLongleyRice
                        && self.radio_settings.propagation_settings.itm_dsm.enabled()
                    {
                        if ui
                            .checkbox(
                                &mut self.layers.show_dsm_overlay,
                                "Show cached LiDAR hillshade on map",
                            )
                            .on_hover_text(
                                "Draw the actual cached contextual LiDAR areas used by ITM as gray hillshade. Node areas are regular rectangles around bounded land-cover blobs; link areas are oriented rectangles around eligible paths. Transparent areas have not been cached. Viewing the layer never queries a catalog or downloads LiDAR.",
                            )
                            .changed()
                        {
                            self.save_map_settings();
                            ui.ctx().request_repaint();
                        }
                        let status = crate::engine::itm_dsm::cache_status();
                        ui.small(format!(
                            "{} persistent surface(s), {} decoded now",
                            status.indexed_surfaces, status.decoded_surfaces
                        ))
                        .on_hover_text(format!(
                            "Stored origins: {} blob · {} link · {} legacy/unclassified\nAttributed disk: {:.1} MiB blob · {:.1} MiB link · {:.1} MiB context · {:.1} MiB unclassified\nMemory hits: {} · disk hits: {} · covering-area reuses: {} · builds: {} · failures: {}\nLast activity: {}",
                            status.blob_surfaces,
                            status.link_surfaces,
                            status.unclassified_surfaces,
                            status.disk_blob_bytes as f64 / (1024.0 * 1024.0),
                            status.disk_link_bytes as f64 / (1024.0 * 1024.0),
                            status.disk_context_bytes as f64 / (1024.0 * 1024.0),
                            status.disk_unclassified_bytes as f64 / (1024.0 * 1024.0),
                            status.memory_hits,
                            status.disk_hits,
                            status.coverage_reuses,
                            status.builds,
                            status.failures,
                            status.last_event,
                        ));
                    }

                    ui.add_space(5.0);
                    ui.separator();
                    propagation_changed |= self::show(
                        ui, self.unit_system, &mut self.land_cover_config,
                        &mut self.layers.clutter_height_draft, &mut self.layers.clutter_density_draft,
                    );
                }));
            self.layers.show_land_cover_settings = open;
            if !open {
                self.layers.clutter_height_draft = None;
                self.layers.clutter_density_draft = None;
            }
            if propagation_changed {
                self.save_local_sources();
                self.refresh_propagation_results(ui.ctx());
            }
        } else {
            self.layers.clutter_height_draft = None;
            self.layers.clutter_density_draft = None;
        }
    }
}

const WORLDCOVER_LABELS: [(u8, &str); 11] = [
    (10, "Tree cover"),
    (20, "Shrubland"),
    (30, "Grassland"),
    (40, "Cropland"),
    (50, "Built-up"),
    (60, "Bare or sparse vegetation"),
    (70, "Snow and ice"),
    (80, "Permanent water"),
    (90, "Herbaceous wetland"),
    (95, "Mangroves"),
    (100, "Moss and lichen"),
];

#[derive(Clone, Copy, Default, PartialEq)]
enum View {
    #[default]
    WorldCover,
    Categories,
}

pub(super) fn show(
    ui: &mut egui::Ui,
    units: UnitSystem,
    config: &mut LandCoverConfig,
    height_draft: &mut Option<(u8, f64)>,
    density_draft: &mut Option<(u8, f64)>,
) -> bool {
    let id = ui.make_persistent_id("land_cover_class_view");
    let mut view: View = ui.data_mut(|data| data.get_temp(id)).unwrap_or_default();
    ui.horizontal_wrapped(|ui| {
        ui.radio_value(&mut view, View::WorldCover, "ESA WorldCover")
            .on_hover_text("Show the classes in automatic and registered ESA WorldCover 2021 data.");
        ui.radio_value(&mut view, View::Categories, "All modeling categories")
            .on_hover_text("Show the shared categories available to NLCD, WorldCover and other land-cover sources.");
    });
    ui.data_mut(|data| data.insert_temp(id, view));
    ui.small(
        "These are planning assumptions. Edits affect all sources mapped to the same category.",
    );

    let mut editor = ClassEditor {
        previous_height: height_draft.take(),
        previous_density: density_draft.take(),
        height_draft,
        density_draft,
        config,
        units,
        changed: false,
    };
    egui::Grid::new(("land_cover_clutter", view == View::WorldCover))
        .num_columns(3)
        .striped(true)
        .spacing([12.0, 6.0])
        .show(ui, |ui| {
            ui.strong(match view {
                View::WorldCover => "WorldCover class",
                View::Categories => "Modeling category",
            });
            ui.strong("Height")
                .on_hover_text("Assumed height of clutter above ground.");
            ui.strong("Density").on_hover_text(
                "Percentage of the class's full material loss rate used by the model.",
            );
            ui.end_row();
            match view {
                View::WorldCover => {
                    for (code, label) in WORLDCOVER_LABELS {
                        if let Some(class) = worldcover_crosswalk(code) {
                            editor.row(ui, class, Some(label));
                        }
                    }
                }
                View::Categories => {
                    for &class in LandCoverClass::all() {
                        editor.row(ui, class, None);
                    }
                }
            }
        });
    if ui
        .button("Reset All Clutter Defaults")
        .on_hover_text(
            "Restore the default height and density for all modeling categories in both views.",
        )
        .clicked()
    {
        let defaults = LandCoverConfig::default();
        editor.config.clutter_heights = defaults.clutter_heights;
        editor.config.clutter_densities = defaults.clutter_densities;
        *editor.height_draft = None;
        *editor.density_draft = None;
        editor.changed = true;
    }
    editor.changed
}

struct ClassEditor<'a> {
    config: &'a mut LandCoverConfig,
    units: UnitSystem,
    previous_height: Option<(u8, f64)>,
    previous_density: Option<(u8, f64)>,
    height_draft: &'a mut Option<(u8, f64)>,
    density_draft: &'a mut Option<(u8, f64)>,
    changed: bool,
}

impl ClassEditor<'_> {
    fn row(&mut self, ui: &mut egui::Ui, class: LandCoverClass, source_label: Option<&str>) {
        let code = class as u8;
        let label = ui
            .horizontal(|ui| {
                let [r, g, b, _] = class.color();
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(rect, 2.0, egui::Color32::from_rgb(r, g, b));
                ui.vertical(|ui| {
                    let label = ui.add(
                        egui::Label::new(source_label.unwrap_or_else(|| class.label()))
                            .wrap_mode(egui::TextWrapMode::Extend),
                    );
                    if source_label.is_some_and(|source| source != class.label()) {
                        ui.add(
                            egui::Label::new(egui::RichText::new(class.label()).weak())
                                .wrap_mode(egui::TextWrapMode::Extend),
                        );
                    }
                    label.id
                })
                .inner
            })
            .inner;

        let default_height = class.default_clutter_height();
        let applied_height = self
            .config
            .clutter_heights
            .get(&code)
            .copied()
            .unwrap_or(default_height);
        let mut height = self
            .previous_height
            .filter(|(id, _)| *id == code)
            .map_or(applied_height, |(_, value)| value);
        let height_response = self.units.height_drag(ui, &mut height, 0.0..=30.0, "")
            .labelled_by(label)
            .on_hover_text(format!(
                "Estimated obstacle height used when the calculation has no usable measured or modeled height. Default: {}.",
                self.units.height(default_height)
            ));
        if height_response.dragged() {
            *self.height_draft = Some((code, height));
        } else if (height_response.drag_stopped() || height_response.changed())
            && height != applied_height
        {
            self.config.clutter_heights.insert(code, height);
            self.changed = true;
        }

        let default_density = class.default_clutter_density();
        let applied_density = self
            .config
            .clutter_densities
            .get(&code)
            .copied()
            .unwrap_or(default_density);
        let mut density = self
            .previous_density
            .filter(|(id, _)| *id == code)
            .map_or(applied_density, |(_, value)| value);
        let has_material_loss = class.attenuation_rate_db_per_m() > 0.0;
        let density_response = ui.add_enabled(
            has_material_loss,
            crate::app::ui::drag_value(&mut density)
                .range(0.0..=100.0)
                .speed(0.5)
                .update_while_editing(false)
                .suffix("%"),
        )
        .labelled_by(label)
        .on_hover_text(format!(
            "Weights the material loss rate for paths through this clutter. Default: {default_density}%."
        ))
        .on_disabled_hover_text("This category has a zero material loss rate, so its density has no effect on signal loss.");
        if density_response.dragged() {
            *self.density_draft = Some((code, density));
        } else if (density_response.drag_stopped() || density_response.changed())
            && density != applied_density
        {
            self.config.clutter_densities.insert(code, density);
            self.changed = true;
        }
        ui.end_row();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn worldcover_labels_are_complete_and_density_edits_the_shared_category() {
        let codes: Vec<_> = (0..=u8::MAX)
            .filter(|&code| worldcover_crosswalk(code).is_some())
            .collect();
        assert_eq!(WORLDCOVER_LABELS.map(|(code, _)| code).as_slice(), codes);

        let context = egui::Context::default();
        let mut config = LandCoverConfig::default();
        let mut heights = None;
        let mut densities = None;
        let mut frame = |events| {
            let mut changed = false;
            let output = context.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(380., 640.),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    changed = show(
                        ui,
                        UnitSystem::Metric,
                        &mut config,
                        &mut heights,
                        &mut densities,
                    )
                },
            );
            let text: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => {
                        Some((text.galley.text().to_owned(), text.visual_bounding_rect()))
                    }
                    _ => None,
                })
                .collect();
            (changed, text)
        };

        frame(vec![]);
        let (_, text) = frame(vec![]);
        for label in [
            "Tree cover",
            "Mixed Forest",
            "Density",
            "Mangroves",
            "Moss and lichen",
        ] {
            assert!(
                text.iter().any(|(painted, _)| painted == label),
                "missing {label}"
            );
        }
        let find = |text: &[(String, egui::Rect)], label: &str| {
            text.iter()
                .find(|(painted, _)| painted == label)
                .unwrap_or_else(|| panic!("missing {label} in {text:?}"))
                .1
                .center()
        };
        // DragValue paints its number and percent sign as separate text shapes.
        let point = find(&text, "75.0");
        assert!(text.iter().any(|(label, rect)| {
            label == "%" && rect.center().y == point.y && rect.left() > point.x
        }));
        assert!(text.iter().all(|(_, rect)| rect.right() <= 380.0));
        let pointer = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![egui::Event::PointerMoved(point), pointer(point, true)]);
        let moved = point + egui::vec2(-18., 0.);
        assert!(
            !frame(vec![egui::Event::PointerMoved(moved)]).0,
            "drag must not commit"
        );
        let (changed, text) = frame(vec![pointer(moved, false)]);
        assert!(changed, "release must commit the density");
        let categories = find(&text, "All modeling categories");
        frame(vec![
            egui::Event::PointerMoved(categories),
            pointer(categories, true),
        ]);
        assert!(
            !frame(vec![pointer(categories, false)]).0,
            "switching views must not change propagation"
        );
        let (_, text) = frame(vec![]);
        assert!(
            text.iter()
                .any(|(painted, _)| painted == "Deciduous Forest")
        );
        assert!(!text.iter().any(|(painted, _)| painted == "Tree cover"));
        let density = config.clutter_density(LandCoverClass::MixedForest as u8);
        assert!((0.0..75.0).contains(&density));
    }
}
