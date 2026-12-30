use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    pub(crate) fn show_settings_save_error(&mut self, ui: &mut egui::Ui) {
        let Some((kind, error)) = self
            .settings_save_state
            .errors
            .iter()
            .next()
            .map(|(kind, error)| (*kind, error.clone()))
        else {
            return;
        };
        let mut is_open = true;
        let mut retry = false;
        let mut dismiss = false;
        window_layout::fit_to_contents(
            egui::Window::new("Settings were not saved")
                .open(&mut is_open)
                .default_width(600.0)
                .min_width(320.0),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            // The reason an operating system gives can be long, so it
            // scrolls instead of pushing the two choices off screen.
            window_layout::scrolling_body_with_footer(
                ui,
                |ui| {
                    ui.heading(format!("{} could not be saved", kind.label()));
                    ui.label(if kind == crate::app::SettingsSaveKind::CacheDirectory {
                        "The new cache location was not applied. RidgeCast is still using its previous cache location."
                    } else {
                        "Your current choices remain in this session, but may be lost when RidgeCast closes."
                    });
                    ui.separator();
                    ui.label(&error);
                },
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .button("Retry")
                            .on_hover_text("Save the current settings again and refresh the troubleshooting checks if saving fails")
                            .clicked()
                        {
                            retry = true;
                        }
                        if ui
                            .button("Copy diagnostic details")
                            .on_hover_text("Copy the settings name, destination path, checks, and original error for troubleshooting")
                            .clicked()
                        {
                            ui.ctx().copy_text(format!("RidgeCast {}\n{} could not be saved\n\n{error}", crate::version::short(), kind.label()));
                        }
                        if ui
                            .button("Dismiss")
                            .on_hover_text("Close this message without saving; dismissing does not fix the save failure")
                            .clicked()
                        {
                            dismiss = true;
                        }
                    });
                },
            );
        });
        if retry {
            self.retry_settings_save(kind);
        } else if dismiss || !is_open {
            self.settings_save_state.errors.remove(&kind);
        }
    }
}
