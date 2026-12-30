use crate::app::ui::window_layout;
use crate::app::{NetworkCommand, RidgeCastApp};
use eframe::egui;

impl RidgeCastApp {
    /// Lists Radio Mobile units that were assigned to several systems; only the first mapping
    /// was kept.
    pub fn show_import_warnings(&mut self, ui: &mut egui::Ui) {
        if let Some(warnings) = self.imports.show_rm_warnings.clone() {
            let ctx = ui.ctx().clone();
            let mut is_open = true;
            let mut close_clicked = false;
            window_layout::fit_to_contents(
                egui::Window::new("Import Warnings")
                .open(&mut is_open)
                .default_width(520.0)
                .min_width(360.0),
                &ctx,
            )
                .show(&ctx, |ui| {
                    // However many units collided, the list takes the room the
                    // window has and OK stays under it.
                    window_layout::scrolling_body_with_footer(
                        ui,
                        |ui| {
                            ui.label("The following units were assigned to multiple systems in the Radio Mobile network.");
                            ui.label("Only the first mapped system was retained to preserve detail:");
                            ui.add_space(8.0);
                            for w in warnings {
                                ui.label(format!("- {}", w));
                            }
                        },
                        |ui| {
                            if ui.button("OK")
                                .on_hover_text("Dismiss this dialog")
                                .clicked() {
                                close_clicked = true;
                            }
                        },
                    );
                });
            if !is_open || close_clicked {
                self.imports.show_rm_warnings = None;
            }
        }
    }

    /// Per-node "keep ours / use theirs" chooser for Radio Mobile import collisions. Closing
    /// the window discards pending choices.
    pub fn show_rm_import_collisions(&mut self, ui: &mut egui::Ui) {
        if self.is_online_network() {
            self.imports.rm_import_collisions = None;
            return;
        }
        let Some(conflicts) = self.imports.rm_import_collisions.as_mut() else {
            return;
        };

        let collisions = &mut conflicts.collisions;
        let mut is_open = true;
        let mut apply = false;
        let mut keep_ours = false;
        let ctx = ui.ctx().clone();
        window_layout::fit_to_contents(
            egui::Window::new("Radio Mobile Import Conflicts")
            .open(&mut is_open)
            .resizable(true)
            .default_width(560.0)
            .min_width(440.0),
            &ctx,
        )
            .show(&ctx, |ui| {
                // However many nodes collided, the two ways out of this dialog
                // stay below the list rather than off the end of it.
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                        ui.label("Matching node names and coordinates have different settings. Choose which version to keep for each node.");
                        ui.add_space(8.0);
                        for collision in collisions.iter_mut() {
                            ui.strong(&collision.ours.name);
                            ui.label(format!("{:.6}, {:.6}", collision.ours.lat, collision.ours.lon));
                            ui.horizontal(|ui| {
                                ui.radio_value(&mut collision.use_theirs, false, "Keep ours")
                                    .on_hover_text("Keep the node currently in this network");
                                ui.radio_value(&mut collision.use_theirs, true, "Use theirs")
                                    .on_hover_text("Replace this node with the Radio Mobile version");
                            });
                            ui.separator();
                        }
                    },
                    |ui| {
                        ui.horizontal(|ui| {
                            if ui.button("Keep All Ours")
                                .on_hover_text("Discard every conflicting Radio Mobile node")
                                .clicked()
                            {
                                keep_ours = true;
                            }
                            if ui.button("Apply Selections")
                                .on_hover_text("Apply the chosen Radio Mobile node replacements")
                                .clicked()
                            {
                                apply = true;
                            }
                        });
                    },
                );
            });

        if !is_open || keep_ours {
            self.imports.rm_import_collisions = None;
        } else if apply && let Some(conflicts) = self.imports.rm_import_collisions.take() {
            self.flush_open_node_edit();
            self.commit_groups_edit();
            let mut pairs = Vec::new();
            let mut stale = 0;
            for collision in conflicts
                .collisions
                .into_iter()
                .filter(|collision| collision.use_theirs)
            {
                if self.mesh.get_node(collision.ours.id) == Some(&collision.ours) {
                    pairs.push((collision.ours, collision.theirs));
                } else {
                    stale += 1;
                }
            }
            if !pairs.is_empty() {
                let before = self.mesh.groups.clone();
                let group_ids = self
                    .mesh
                    .resolve_import_group_target(&conflicts.group_target);
                for (_, after) in &mut pairs {
                    for id in &group_ids {
                        after.add_group(id.as_str());
                    }
                    self.mesh.update_node(after.id, after.clone());
                }
                let edit = NetworkCommand::MultipleNodesEdited(pairs);
                let after = self.mesh.groups.clone();
                let command = if before == after {
                    edit
                } else {
                    self.groups.new_group_color_draft = self.mesh.next_default_group_color();
                    NetworkCommand::Compound(vec![
                        NetworkCommand::GroupsChanged { before, after },
                        edit,
                    ])
                };
                self.push_command(command);
                self.save_network();
                self.trigger_recalculation(ui.ctx(), None);
            }
            if stale != 0 {
                self.error_dialog = Some(format!(
                    "Skipped {stale} conflicting sites that changed after the import. Import again to review their current settings."
                ));
            }
        }
    }

    pub fn show_rm_import_no_changes(&mut self, ui: &mut egui::Ui) {
        let Some(node_count) = self.imports.rm_import_no_changes else {
            return;
        };

        let mut is_open = true;
        let mut close_clicked = false;
        let ctx = ui.ctx().clone();
        window_layout::fit_to_contents(
            egui::Window::new("Radio Mobile Import")
            .open(&mut is_open)
            .default_width(420.0),
            &ctx,
        )
            .show(&ctx, |ui| window_layout::scrolling_body(ui, |ui| {
                ui.label(format!(
                    "This file had {node_count} node{} already in the network, but it contains no changes.",
                    if node_count == 1 { "" } else { "s" }
                ));
                if ui.button("OK")
                    .on_hover_text("Dismiss this import result")
                    .clicked()
                {
                    close_clicked = true;
                }
            }));
        if !is_open || close_clicked {
            self.imports.rm_import_no_changes = None;
        }
    }
}
