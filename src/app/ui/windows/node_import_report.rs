use super::import_groups::common_group_names;
use super::show_import_group_picker_ui;
use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    /// Post-import dialog for Radio Mobile and Legacy Site List imports, allowing
    /// the imported nodes to be placed into existing or newly created groups.
    pub fn show_node_import_report(&mut self, ui: &mut egui::Ui) {
        let Some(mut report) = self.imports.node_import_report.take() else {
            return;
        };
        let mut is_open = true;
        let mut close_clicked = false;
        let group_target_empty = std::cell::Cell::new(report.group_target.is_empty());
        let ctx = ui.ctx().clone();
        window_layout::fit_to_contents(
            egui::Window::new(&report.title)
                .open(&mut is_open)
                .resizable(true)
                .default_width(500.0)
                .min_width(380.0),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body_with_footer(
                ui,
                |ui| {
                    ui.label(&report.summary);
                    if !report.node_ids.is_empty() {
                        ui.separator();
                        let common = common_group_names(&self.mesh, &report.node_ids);
                        if !common.is_empty() {
                            ui.weak(format!("Already in group(s): {}", common.join(", ")));
                        }
                        show_import_group_picker_ui(
                            ui,
                            "node_import_report_group_picker",
                            &self.mesh,
                            &mut report.group_target,
                            Some(&report.default_group_suggestion),
                        );
                        group_target_empty.set(report.group_target.is_empty());
                    }
                },
                |ui| {
                    let ok_label = if group_target_empty.get() {
                        "OK"
                    } else {
                        "Assign Groups & OK"
                    };
                    if ui
                        .button(ok_label)
                        .on_hover_text(if group_target_empty.get() {
                            "Dismiss this import report"
                        } else {
                            "Assign the selected node group(s) to the imported nodes and close"
                        })
                        .clicked()
                    {
                        close_clicked = true;
                    }
                },
            );
        });

        if close_clicked {
            if !report.group_target.is_empty() && !report.node_ids.is_empty() {
                self.apply_import_group_target_to_nodes(&report.node_ids, &report.group_target);
            }
        } else if is_open {
            self.imports.node_import_report = Some(report);
        }
    }
}
