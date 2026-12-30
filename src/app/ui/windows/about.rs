use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    pub fn show_about_window(&mut self, ui: &mut egui::Ui) {
        if !self.show_about_window {
            return;
        }
        let mut open = self.show_about_window;
        window_layout::fit_to_contents(
            egui::Window::new("About RidgeCast")
                .open(&mut open)
                .collapsible(false)
                .resizable(false),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.heading("RidgeCast");
                ui.label(env!("CARGO_PKG_DESCRIPTION"));
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                egui::Grid::new("about_build_grid")
                    .num_columns(2)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("Version:");
                        ui.monospace(crate::version::PKG_VERSION);
                        ui.end_row();

                        ui.label("Commit:");
                        ui.monospace(crate::version::GIT_HASH);
                        ui.end_row();

                        ui.label("Commit date:");
                        ui.monospace(crate::version::COMMIT_DATE);
                        ui.end_row();

                        ui.label("Built:");
                        ui.monospace(crate::version::BUILD_DATE);
                        ui.end_row();

                        ui.label("Target:");
                        ui.monospace(format!(
                            "{}/{}",
                            std::env::consts::OS,
                            std::env::consts::ARCH
                        ));
                        ui.end_row();
                    });

                ui.add_space(8.0);
                if ui
                    .add_enabled(
                        self.clipboard_tasks.copy.is_none(),
                        egui::Button::new("Copy build info"),
                    )
                    .on_disabled_hover_text("A clipboard copy is already in progress.")
                    .on_hover_text("Copy these details for a bug report.")
                    .clicked()
                {
                    self.clipboard_tasks
                        .copy(crate::version::details(), ui.ctx());
                }
            })
        });
        self.show_about_window = open;
    }
}
