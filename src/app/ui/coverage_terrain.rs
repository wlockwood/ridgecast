//! Offers additional terrain without discarding the available coverage.

use super::window_layout;
use crate::app::{InterfaceLevel, RidgeCastApp, UiSurface};
use crate::coverage_terrain::CoverageTerrainNotice;
use crate::graph::models::{NodeId, ResolvedNodeProfile};
use eframe::egui;
use std::collections::HashSet;

pub(crate) const PROMPT_CONTROL: &str = "Ask to enable missing terrain datasets";
pub(crate) const PROMPT_LOCATION: &str =
    "Settings → Terrain & Geodata Settings → Terrain Data Sources";

pub(super) fn missing_cell_help(menu_level: InterfaceLevel) -> &'static str {
    if menu_level.is_basic() {
        "Terrain data is missing along this path. If you're offline, turn off Work Offline in Settings and recalculate. To change terrain datasets, switch to Advanced and open Settings → Terrain & Geodata Settings."
    } else {
        "Required elevation data is missing along this path. Enable terrain datasets in Settings → Terrain & Geodata Settings, or return online to obtain missing tiles, then recalculate."
    }
}

/// A finished coverage run's inputs, kept so it can be rerun if the user enables the missing
/// terrain dataset. `target_nodes` is `None` when the run was not limited to a node subset.
pub(crate) struct PendingCoverageTerrainRequest {
    pub nodes: Vec<ResolvedNodeProfile>,
    pub target_nodes: Option<HashSet<NodeId>>,
    pub notice: CoverageTerrainNotice,
    pub dont_ask_again: bool,
}

impl RidgeCastApp {
    /// Shows the "enable missing terrain" prompt for `pending_coverage_terrain`, if one is set.
    /// The request stays pending across frames until the user answers. Closing the window counts
    /// as "continue without"; enabling saves the config and reruns the same coverage.
    pub(crate) fn show_missing_coverage_terrain(&mut self, ui: &mut egui::Ui) {
        let Some(mut pending) = self.coverage_run.pending_coverage_terrain.take() else {
            return;
        };
        let config = self.terrain_manager.config();
        if !config.ask_to_enable_missing_terrain || pending.notice.dataset.is_enabled(&config) {
            return;
        }
        // Wait until the UI has consumed the completed run's final batch.
        if self.coverage_run.is_calculating_coverage {
            self.coverage_run.pending_coverage_terrain = Some(pending);
            return;
        }
        let ctx = ui.ctx().clone();
        let dataset = pending.notice.dataset;
        let advanced_coverage = self.surface_level(UiSurface::CoveragePanel).is_advanced();
        let terrain_settings_visible = self.surface_level(UiSurface::MenuBar).is_advanced();
        // The offer does not block benchmarking, but Coverage refuses to start
        // during one and would discard this request along with the prompt.
        let benchmarking = self.performance.is_running();
        let mut open = true;
        let mut enable = None;
        window_layout::fit_to_contents(
            egui::Window::new("Additional Terrain for Coverage")
                .collapsible(false)
                .resizable(true)
                .default_width(520.0)
                .open(&mut open),
            &ctx,
        )
        .show(&ctx, |ui| {
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                        ui.label(format!(
                            "Coverage uses the terrain data available. Some paths to {} map cells could not be checked because terrain data is missing.",
                            pending.notice.unavailable_cells,
                        ));
                        if advanced_coverage {
                            ui.label("Another site may still cover those cells. Serving-site and redundancy results can be incomplete.");
                        }
                        ui.add_space(6.0);
                        ui.label(format!(
                            "The {} dataset is disabled and may provide the missing terrain. Enabling it allows RidgeCast to use its cached tiles and download any additional tiles needed for this coverage.",
                            dataset.name(),
                        ));
                        if config.downloads_offline {
                            ui.colored_label(egui::Color32::YELLOW,
                                "Work Offline is enabled. Only cached tiles can be used until you return online.");
                        }
                        if benchmarking {
                            ui.small("Coverage can be recalculated after the application benchmark finishes or is canceled.");
                        }
                        ui.add_space(6.0);
                        ui.label(if terrain_settings_visible {
                            format!("You can change “{PROMPT_CONTROL}” and enable datasets under {PROMPT_LOCATION}.")
                        } else {
                            format!("To manage terrain datasets or restore these prompts, switch to Advanced, then open {PROMPT_LOCATION}.")
                        });
                        ui.checkbox(&mut pending.dont_ask_again, "Don't ask again")
                            .on_hover_text("Turn off future prompts for missing terrain datasets.");
                    },
                    |ui| {
                        if ui.add_enabled(!benchmarking, egui::Button::new(format!("Enable dataset {} and try again", dataset.name())).wrap())
                            .on_hover_text("Enable this terrain dataset, save the preference, and recalculate the same coverage. Downloads follow your current online/offline setting.")
                            .on_disabled_hover_text("Finish or cancel the application benchmark first. This offer stays open until then.")
                            .clicked()
                        {
                            enable = Some(true);
                        }
                        if ui.add(egui::Button::new(format!("Continue without {}", dataset.name())).wrap())
                            .on_hover_text("Keep the coverage already rendered and leave this dataset disabled. Missing terrain stays marked as unevaluated.")
                            .clicked()
                        {
                            enable = Some(false);
                        }
                    },
                );
            });
        if let Some(enable) = enable.or_else(|| (!open).then_some(false)) {
            let mut config = self.terrain_manager.config();
            if pending.dont_ask_again {
                config.ask_to_enable_missing_terrain = false;
            }
            if enable {
                dataset.enable(&mut config);
            }
            self.terrain_manager.update_config(config);
            if pending.dont_ask_again || enable {
                self.save_terrain_config();
            }
            if enable {
                self.retry_coverage_with_terrain(&ctx, pending);
            }
        } else {
            self.coverage_run.pending_coverage_terrain = Some(pending);
        }
    }
}
