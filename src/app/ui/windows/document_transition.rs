use crate::app::RidgeCastApp;
use eframe::egui;

impl RidgeCastApp {
    /// Modal unsaved-changes prompt shared by every document transition (new, open, import,
    /// install update). Stays up as a "checking" modal while the close check runs.
    pub fn show_new_network_confirm(&mut self, ui: &mut egui::Ui) {
        if !self.show_new_network_confirm && self.network_close_rx.is_none() {
            return;
        }
        let ctx = ui.ctx().clone();
        let busy = self.network_close_rx.is_some()
            || self.document_save.is_saving()
            || self.online_networks.is_saving();
        let dialog = egui::Modal::new(egui::Id::new("new_network_confirm"))
            .show(&ctx, |ui| {
                ui.set_width(440.0_f32.min(ctx.content_rect().width() - 32.0).max(160.0));
                crate::app::ui::window_layout::scrolling_body(ui, |ui| {
                    if !self.show_new_network_confirm {
                        ui.label("Checking for unsaved changes…");
                        return;
                    }
                    let online = self.is_online_network();
                    if online {
                        ui.heading("Couldn’t Save the Working File");
                        ui.label("Your latest changes are still open in RidgeCast. Try saving again, or cancel and keep the network open.");
                    } else {
                        ui.heading("Unsaved Network Changes");
                        ui.label("The current network has unsaved changes. Save them before continuing?");
                    }
                    if busy {
                        ui.label("Please wait…");
                    }
                    if let Some(error) = &self.network_document.close_error {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                    let wait = "Wait for the current operation to finish.";
                    let save_blocked = if busy { Some(wait) } else if online { self.online_save_blocker() } else { None };
                    if ui.add_enabled(save_blocked.is_none(), egui::Button::new(if online { "Retry Saving" } else { "Save" }))
                        .on_hover_text(if online {
                            "Save to this network's existing file and continue after it is written."
                        } else {
                            "Save the current network and continue after the file is written."
                        })
                        .on_disabled_hover_text(save_blocked.unwrap_or(wait))
                        .clicked()
                    {
                        self.save_and_new_network(&ctx);
                    }
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        let wait = "Wait for the current operation to finish.";
                        if ui.add_enabled(!busy, egui::Button::new("Cancel"))
                            .on_hover_text("Keep working on the current network.")
                            .on_disabled_hover_text(wait)
                            .clicked()
                        {
                            self.cancel_document_transition();
                        }
                        if ui.add_enabled(!busy, egui::Button::new(egui::RichText::new("Discard Changes").color(ui.visuals().error_fg_color)))
                            .on_hover_text("Continue without saving the remaining changes.")
                            .on_disabled_hover_text(wait)
                            .clicked()
                        {
                            self.continue_document_transition(&ctx);
                        }
                    });
                });
            });
        if !busy && dialog.should_close() {
            self.cancel_document_transition();
        }
    }
}
