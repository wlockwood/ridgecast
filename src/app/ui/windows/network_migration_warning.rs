use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    pub fn show_migration_warning(&mut self, ui: &mut egui::Ui) {
        if let Some(warning) = self.imports.migration_warning.clone() {
            let mut is_open = true;
            let mut close_clicked = false;
            let ctx = ui.ctx().clone();
            window_layout::fit_to_contents(
                egui::Window::new("Network Migration")
                    .open(&mut is_open)
                    .default_width(480.0)
                    .min_width(320.0),
                &ctx,
            )
            .show(&ctx, |ui| {
                // A migration notice lists every change the file needed, so
                // it scrolls rather than pushing OK off screen.
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                        ui.label(&warning);
                    },
                    |ui| {
                        if ui
                            .button("OK")
                            .on_hover_text("Dismiss this migration notice")
                            .clicked()
                        {
                            close_clicked = true;
                        }
                    },
                );
            });
            if !is_open || close_clicked {
                self.imports.migration_warning = None;
            }
        }
    }
}
