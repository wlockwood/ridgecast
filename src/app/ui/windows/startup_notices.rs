use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    /// First-launch prompt for the display unit system. Closing it without choosing keeps the
    /// default and still records that the prompt was shown.
    pub(crate) fn show_unit_choice_dialog(&mut self, ui: &mut egui::Ui) {
        let mut open = true;
        window_layout::fit_to_contents(
            egui::Window::new("Choose display units")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.label("Choose the units you want to use in RidgeCast.");
                ui.label("Both units will be shown, with your choice first.");
                ui.horizontal(|ui| {
                    for units in [
                        crate::app::units::UnitSystem::Metric,
                        crate::app::units::UnitSystem::UsCustomary,
                    ] {
                        if ui
                            .button(units.label())
                            .on_hover_text(format!(
                                "Use {} for distance and height controls.",
                                units.label()
                            ))
                            .clicked()
                        {
                            self.apply_unit_system(units);
                        }
                    }
                });
            })
        });
        if !open {
            self.show_first_launch_units = false;
            self.save_unit_system();
            self.save_interface_preferences();
        }
    }

    /// Notice shown once to existing users when the interface defaults to Basic mode.
    pub(crate) fn show_basic_mode_notice_dialog(&mut self, ui: &mut egui::Ui) {
        if !self.show_basic_mode_notice {
            return;
        }
        let mut open = true;
        let mut switch_to_advanced = false;
        let mut continue_basic = false;
        window_layout::fit_to_contents(
            egui::Window::new("RidgeCast now starts in Basic mode")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .default_width(440.0)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.label(
                    "RidgeCast now starts in Basic mode to keep the workspace focused on placing sites, checking links, and mapping coverage.",
                );
                ui.add_space(4.0);
                ui.label(
                    "Your saved networks, settings, and RF calculation accuracy are unchanged. All advanced tools — Network Analysis, Site Finder, LiDAR surfaces, FCC Amateur Licenses, and detailed RF and geodata controls — remain available.",
                );
                ui.add_space(4.0);
                ui.label(
                    "Use the Basic | Advanced toggle at the top-right of the menu bar (or in Settings → Application Preferences) to switch at any time.",
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .button("Continue in Basic mode")
                        .on_hover_text(
                            "Stay in Basic mode and dismiss this notice. You can switch to Advanced mode at any time from the menu bar.",
                        )
                        .clicked()
                    {
                        continue_basic = true;
                    }
                    if ui
                        .button("Switch to Advanced mode")
                        .on_hover_text(
                            "Switch immediately to Advanced mode with all menus, overlays, and detailed settings visible.",
                        )
                        .clicked()
                    {
                        switch_to_advanced = true;
                    }
                });
            });
        });
        if switch_to_advanced {
            self.set_interface_mode(crate::app::InterfaceMode::Advanced, ui.ctx());
        } else if continue_basic || !open {
            self.show_basic_mode_notice = false;
            self.save_interface_preferences();
        }
    }
}
