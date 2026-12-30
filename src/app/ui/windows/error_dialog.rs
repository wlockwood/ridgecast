use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    pub fn show_error_dialog(&mut self, ui: &mut egui::Ui) {
        if let Some(err) = self.error_dialog.clone() {
            let mut is_open = true;
            let mut close_clicked = false;
            let ctx = ui.ctx().clone();
            window_layout::fit_to_contents(
                egui::Window::new("Error")
                    .open(&mut is_open)
                    .default_width(480.0)
                    .min_width(320.0),
                &ctx,
            )
            .show(&ctx, |ui| {
                // A long message scrolls rather than pushing OK off screen.
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                        ui.label(&err);
                    },
                    |ui| {
                        if ui
                            .button("OK")
                            .on_hover_text("Dismiss this error message")
                            .clicked()
                        {
                            close_clicked = true;
                        }
                    },
                );
            });
            if !is_open || close_clicked {
                self.error_dialog = None;
            }
        }
    }
}
