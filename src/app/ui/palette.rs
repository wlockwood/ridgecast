//! Editor for the Best Unit coverage palette.
//!
//! Edits apply to the coverage already on the map: the last Best Unit run keeps its owner
//! boundary graph, so re-coloring never needs a recalculation.

use super::window_layout;
use eframe::egui;

use crate::app::{CoverageMergeMode, RidgeCastApp};
use crate::coverage_run::BEST_UNIT_PALETTE;

/// Keeps a runaway palette from making the coloring pass or the editor unwieldy. Well beyond
/// the number of colors a legible Best Unit map can carry.
const MAX_PALETTE_ENTRIES: usize = 32;

impl RidgeCastApp {
    /// Draws the palette editor when open. Each edit recolors the map and persists the palette
    /// immediately (no apply button), on the UI thread; recoloring reuses the cached owner graph.
    pub fn show_best_unit_palette_window(&mut self, ui: &mut egui::Ui) {
        if !self.coverage_display.show_best_unit_palette_window {
            return;
        }

        let mut open = self.coverage_display.show_best_unit_palette_window;
        let mut palette_changed = false;
        window_layout::fit_to_contents(
            egui::Window::new("Coverage Owner Colors")
                .default_width(440.0)
                .open(&mut open)
                .collapsible(false)
                .resizable(false),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.label("Best Unit and Unique Coverage use this owner palette.");
                ui.label("Best Unit tries to give neighboring sites different colors.");
                ui.label("More colors reduce forced reuse where sites meet.");
                ui.add_space(5.0);

                ui.small("Set opacity in Layers → Coverage appearance.");

                ui.add_space(5.0);
                ui.separator();

                let mut remove_index = None;
                ui.scope(|ui| {
                    for index in 0..self.coverage_display.best_unit_palette.len() {
                        ui.horizontal(|ui| {
                            let (red, green, blue, entry_alpha) = self.coverage_display.best_unit_palette[index];
                            let mut rgb = [red, green, blue];
                            if ui
                                .color_edit_button_srgb(&mut rgb)
                                .on_hover_text("Pick the color used for units assigned this slot.")
                                .changed()
                            {
                                self.coverage_display.best_unit_palette[index] =
                                    (rgb[0], rgb[1], rgb[2], entry_alpha);
                                palette_changed = true;
                            }
                            ui.label(format!("Color {}", index + 1));
                            let can_remove = self.coverage_display.best_unit_palette.len() > 1;
                            if ui
                                .add_enabled(can_remove, egui::Button::new("Remove"))
                                .on_hover_text("Drop this color from the palette.")
                                .on_disabled_hover_text("The palette needs at least one color.")
                                .clicked()
                            {
                                remove_index = Some(index);
                            }
                        });
                    }
                });
                if let Some(index) = remove_index {
                    self.coverage_display.best_unit_palette.remove(index);
                    palette_changed = true;
                }

                ui.separator();
                ui.horizontal(|ui| {
                    let can_add = self.coverage_display.best_unit_palette.len() < MAX_PALETTE_ENTRIES;
                    if ui
                        .add_enabled(can_add, egui::Button::new("Add Color"))
                        .on_hover_text("Append another color for the coloring pass to use.")
                        .on_disabled_hover_text(format!(
                            "The palette is limited to {MAX_PALETTE_ENTRIES} colors."
                        ))
                        .clicked()
                    {
                        // Seed additions from the built-in palette so a new slot starts on a
                        // hue that is already far from its neighbors.
                        let seed = BEST_UNIT_PALETTE
                            [self.coverage_display.best_unit_palette.len() % BEST_UNIT_PALETTE.len()];
                        self.coverage_display.best_unit_palette.push(seed);
                        palette_changed = true;
                    }
                    if ui
                        .button("Reset to Defaults")
                        .on_hover_text("Restore the twelve built-in Best Unit colors.")
                        .clicked()
                    {
                        self.coverage_display.best_unit_palette = BEST_UNIT_PALETTE.to_vec();
                        palette_changed = true;
                    }
                });

                if self.effective_coverage_merge_mode() != CoverageMergeMode::BestUnit && self.effective_coverage_merge_mode() != CoverageMergeMode::UniqueCoverage {
                    ui.add_space(5.0);
                    ui.small("These colors are used when the coverage merge mode is Best Unit or Unique Coverage.");
                }
            });
        });
        self.coverage_display.show_best_unit_palette_window = open;

        if palette_changed {
            self.apply_best_unit_palette(ui.ctx());
            self.save_best_unit_palette();
        }
    }
}
