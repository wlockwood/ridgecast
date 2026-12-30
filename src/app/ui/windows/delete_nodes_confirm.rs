use crate::app::{NetworkCommand, RidgeCastApp};
use eframe::egui;

impl RidgeCastApp {
    /// Confirms deletion of several nodes. The target ids were captured when the prompt opened
    /// and are dropped if the document epoch has since changed; one undo entry restores all.
    pub fn show_delete_nodes_confirm(&mut self, ui: &mut egui::Ui) {
        if !self.can_edit_shared_nodes() {
            self.show_delete_nodes_confirm = None;
            return;
        }
        if let Some(pending) = self.show_delete_nodes_confirm.clone() {
            let Some(ids) = pending.targets(self.network_document.epoch) else {
                self.show_delete_nodes_confirm = None;
                return;
            };
            let ctx = ui.ctx().clone();
            let mut close = false;
            let mut delete = false;
            let dialog =
                egui::Modal::new(egui::Id::new("confirm_node_deletion")).show(&ctx, |ui| {
                    ui.heading("Confirm Deletion");
                    ui.label(format!(
                        "Delete {} nodes from this network? You can undo this change.",
                        ids.len()
                    ));
                    ui.horizontal(|ui| {
                        if ui
                            .button("Delete")
                            .on_hover_text(
                                "Delete the nodes captured when this confirmation opened.",
                            )
                            .clicked()
                        {
                            delete = true;
                            close = true;
                        }
                        if ui
                            .button("Cancel")
                            .on_hover_text("Keep the selected nodes.")
                            .clicked()
                        {
                            close = true;
                        }
                    });
                });
            if delete {
                let removed_items = crate::app::actions::capture_removed_nodes(&self.mesh, ids);
                crate::app::actions::remove_nodes_again(&mut self.mesh, &removed_items);
                if !removed_items.is_empty() {
                    self.push_command(NetworkCommand::MultipleNodesRemoved(removed_items));
                }
                for id in ids {
                    self.selection.selected_nodes.remove(id);
                }
                self.forget_missing_nodes();
                self.save_network();
            }
            if close || dialog.should_close() {
                self.show_delete_nodes_confirm = None;
            }
        }
    }
}
