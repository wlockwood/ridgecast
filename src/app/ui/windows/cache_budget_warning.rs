use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    /// One-time notice that the saved cache budgets could not be read, so automatic eviction is
    /// off until the user saves valid limits (see `CacheBudgetActivation`).
    pub(crate) fn show_cache_budget_warning(&mut self, ui: &mut egui::Ui) {
        if !self.cache_budget_state.show_warning {
            return;
        }
        let Some(warning) = self.cache_budget_state.warning.clone() else {
            return;
        };
        let mut is_open = true;
        let mut open_settings = false;
        let mut dismiss = false;
        window_layout::fit_to_contents(
            egui::Window::new("Cache limits are disabled")
            .open(&mut is_open)
            .default_width(520.0)
            .min_width(320.0),
            ui.ctx(),
        )
            .show(ui.ctx(), |ui| {
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                        ui.label(&warning);
                    },
                    |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .button("Open cache settings")
                                .on_hover_text(
                                    "Choose and save valid cache limits in Terrain & Geodata Settings",
                                )
                                .clicked()
                            {
                                open_settings = true;
                            }
                            if ui
                                .button("Dismiss")
                                .on_hover_text(
                                    "Close this warning; the cache settings still show the load failure",
                                )
                                .clicked()
                            {
                                dismiss = true;
                            }
                        });
                    },
                );
            });
        if open_settings {
            self.layers.show_terrain_settings_window = true;
        }
        if open_settings || dismiss || !is_open {
            self.cache_budget_state.show_warning = false;
        }
    }
}
