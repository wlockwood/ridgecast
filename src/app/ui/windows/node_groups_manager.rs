use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    /// Node Groups Manager. Lets users create, rename, color, filter, batch-toggle, and delete groups.
    pub fn show_node_groups_manager(&mut self, ui: &mut egui::Ui) {
        if !self.can_edit_shared_catalog() {
            self.groups.show_node_groups_window = false;
            self.groups.groups_edit_baseline = None;
            return;
        }
        if !self.groups.show_node_groups_window {
            return;
        }
        let ctx = ui.ctx().clone();
        let mut is_open = true;
        if self.groups.groups_edit_baseline.is_none() {
            self.groups.groups_edit_baseline = Some(self.mesh.groups.clone());
        }

        enum ManagerAction {
            Create { assign_selected: bool },
            Delete(String),
            Select(Vec<crate::graph::models::NodeId>, bool),
            AddSelected(String),
            RemoveSelected(String),
            SetEnabled(Vec<crate::graph::models::NodeId>, bool),
            SetHidden(Vec<crate::graph::models::NodeId>, bool),
            Filter(String),
        }

        struct GroupRowInfo {
            id: String,
            member_ids: Vec<crate::graph::models::NodeId>,
            enabled_count: usize,
            visible_count: usize,
        }

        let mut members = std::collections::HashMap::<&str, Vec<_>>::new();
        for node in self.mesh.nodes() {
            for id in &node.groups {
                members.entry(id.as_str()).or_default().push(node);
            }
        }
        let rows: Vec<GroupRowInfo> = self
            .mesh
            .available_groups()
            .into_iter()
            .map(|group| {
                let nodes = members.remove(group.id.as_str()).unwrap_or_default();
                GroupRowInfo {
                    id: group.id,
                    member_ids: nodes.iter().map(|node| node.id).collect(),
                    enabled_count: nodes.iter().filter(|node| node.enabled).count(),
                    visible_count: nodes.iter().filter(|node| !node.hidden).count(),
                }
            })
            .collect();

        let mut live_field_change = false;
        let mut action: Option<ManagerAction> = None;
        let selected_count = self.selection.selected_nodes.len();

        window_layout::fit_to_contents(
            egui::Window::new("Node Groups Manager")
                .open(&mut is_open)
                .default_width(640.0)
                .min_width(480.0),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.strong("Create Group");
                ui.horizontal_wrapped(|ui| {
                    let draft_resp = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.groups.new_group_name_draft)
                                .desired_width(200.0)
                                .hint_text("New group name…"),
                        )
                        .on_hover_text("Enter a display name for the new node group.");

                    ui.checkbox(&mut self.groups.new_group_color_enabled, "Color")
                        .on_hover_text("Attach an optional badge color to this group for list and map markers.");
                    if self.groups.new_group_color_enabled {
                        let mut color = egui::Color32::from_rgba_unmultiplied(
                            self.groups.new_group_color_draft[0],
                            self.groups.new_group_color_draft[1],
                            self.groups.new_group_color_draft[2],
                            self.groups.new_group_color_draft[3],
                        );
                        if ui
                            .color_edit_button_srgba(&mut color)
                            .on_hover_text("Pick the badge color for this new group.")
                            .changed()
                        {
                            self.groups.new_group_color_draft = color.to_srgba_unmultiplied();
                        }
                    }
                    let has_name = !self.groups.new_group_name_draft.trim().is_empty();
                    if has_name
                        && draft_resp.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    {
                        action = Some(ManagerAction::Create {
                            assign_selected: false,
                        });
                    }
                    if ui
                        .add_enabled(has_name, egui::Button::new("Create Group"))
                        .on_hover_text("Create the node group.")
                        .on_disabled_hover_text("Enter a group name first.")
                        .clicked()
                    {
                        action = Some(ManagerAction::Create {
                            assign_selected: false,
                        });
                    }
                    if selected_count > 0
                        && ui
                            .add_enabled(
                                has_name,
                                egui::Button::new(format!("Create & Assign ({selected_count})")),
                            )
                            .on_hover_text("Create the node group and immediately add all currently selected nodes.")
                            .on_disabled_hover_text("Enter a group name first.")
                            .clicked()
                    {
                        action = Some(ManagerAction::Create {
                            assign_selected: true,
                        });
                    }
                });
                let draft_trimmed = self.groups.new_group_name_draft.trim();
                if !draft_trimmed.is_empty()
                    && self.mesh.groups.values().any(|group| {
                        group.name.trim().to_lowercase() == draft_trimmed.to_lowercase()
                    })
                {
                    ui.weak("Matches existing group — will reuse it.");
                }

                ui.separator();
                if rows.is_empty() {
                    ui.weak("No node groups defined yet. Create one above to organize nodes.");
                } else {
                    ui.strong(format!("Groups ({})", rows.len()));
                    for (row_idx, row) in rows.into_iter().enumerate() {
                        ui.push_id(&row.id, |ui| {
                            ui.group(|ui| {
                                ui.horizontal(|ui| {
                                    if let Some(mut group) = self.mesh.get_group(&row.id).cloned() {
                                        let mut group_changed = false;
                                        let mut has_color = group.color.is_some();
                                        if ui
                                            .checkbox(&mut has_color, "")
                                            .on_hover_text("Toggle optional badge color for this group.")
                                            .changed()
                                        {
                                            group.color = if has_color {
                                                let palette =
                                                    crate::graph::models::NodeGroup::DEFAULT_COLORS;
                                                Some(palette[row_idx % palette.len()])
                                            } else {
                                                None
                                            };
                                            group_changed = true;
                                        }
                                        if let Some(rgba) = &mut group.color {
                                            let mut color = egui::Color32::from_rgba_unmultiplied(
                                                rgba[0], rgba[1], rgba[2], rgba[3],
                                            );
                                            if ui
                                                .color_edit_button_srgba(&mut color)
                                                .on_hover_text("Change the badge color for this group.")
                                                .changed()
                                            {
                                                *rgba = color.to_srgba_unmultiplied();
                                                group_changed = true;
                                            }
                                        }
                                        let draft_id = ui.make_persistent_id(("group_name", self.network_document.epoch));
                                        let mut name = ui.data_mut(|data| data.get_temp::<String>(draft_id))
                                            .unwrap_or_else(|| group.name.clone());
                                        let name_edit = ui.add(
                                            egui::TextEdit::singleline(&mut name).desired_width(180.0),
                                        ).on_hover_text("Rename the group. Press Enter or leave the field to apply.");
                                        if name_edit.changed() {
                                            ui.data_mut(|data| data.insert_temp(draft_id, name.clone()));
                                        }
                                        let name = name.trim();
                                        if name_edit.lost_focus() {
                                            ui.data_mut(|data| data.remove::<String>(draft_id));
                                            let canceled =
                                                ui.input(|i| i.key_pressed(egui::Key::Escape));
                                            if !canceled && name != group.name {
                                                if name.is_empty() || self.mesh.groups.values().any(|other| {
                                                    other.id != group.id && other.name.trim().to_lowercase() == name.to_lowercase()
                                                }) {
                                                    self.error_dialog = Some("Enter a unique, non-empty group name.".to_owned());
                                                } else {
                                                    group.name = name.to_owned();
                                                    group_changed = true;
                                                }
                                            }
                                        }
                                        if group_changed {
                                            self.mesh.add_group(group);
                                            live_field_change = true;
                                        }
                                    }

                                    ui.label(format!(
                                        "{} node{}",
                                        row.member_ids.len(),
                                        if row.member_ids.len() == 1 { "" } else { "s" }
                                    ))
                                    .on_hover_text(format!(
                                        "{} enabled, {} visible on map",
                                        row.enabled_count, row.visible_count
                                    ));
                                });

                                ui.horizontal_wrapped(|ui| {
                                    let any_members = !row.member_ids.is_empty();
                                    let any_enabled = row.enabled_count > 0;
                                    let any_visible = row.visible_count > 0;
                                    if ui
                                        .add_enabled(any_members, egui::Button::new("Select").small())
                                        .on_hover_text("Select every node in this group (hold Shift to append).")
                                        .on_disabled_hover_text("This group has no member nodes.")
                                        .clicked()
                                    {
                                        let append = ui.input(|i| i.modifiers.shift);
                                        action = Some(ManagerAction::Select(
                                            row.member_ids.clone(),
                                            append,
                                        ));
                                    }
                                    if ui
                                        .add_enabled(
                                            selected_count > 0,
                                            egui::Button::new("+ Selected").small(),
                                        )
                                        .on_hover_text("Add currently selected nodes to this group.")
                                        .on_disabled_hover_text("Select nodes first to add them to this group.")
                                        .clicked()
                                    {
                                        action = Some(ManagerAction::AddSelected(row.id.clone()));
                                    }
                                    if ui
                                        .add_enabled(
                                            selected_count > 0 && any_members,
                                            egui::Button::new("- Selected").small(),
                                        )
                                        .on_hover_text("Remove currently selected nodes from this group.")
                                        .on_disabled_hover_text("Select member nodes first to remove them from this group.")
                                        .clicked()
                                    {
                                        action = Some(ManagerAction::RemoveSelected(row.id.clone()));
                                    }
                                    if ui
                                        .add_enabled(
                                            any_members,
                                            egui::Button::new(if any_enabled {
                                                "Disable"
                                            } else {
                                                "Enable"
                                            })
                                            .small(),
                                        )
                                        .on_hover_text(if any_enabled {
                                            "Exclude every node in this group from network calculations."
                                        } else {
                                            "Enable every node in this group for network calculations."
                                        })
                                        .on_disabled_hover_text("This group has no member nodes.")
                                        .clicked()
                                    {
                                        action = Some(ManagerAction::SetEnabled(
                                            row.member_ids.clone(),
                                            !any_enabled,
                                        ));
                                    }
                                    if ui
                                        .add_enabled(
                                            any_members,
                                            egui::Button::new(if any_visible {
                                                "Hide"
                                            } else {
                                                "Show"
                                            })
                                            .small(),
                                        )
                                        .on_hover_text(if any_visible {
                                            "Hide this group's nodes on the map and exclude them from coverage."
                                        } else {
                                            "Show this group's nodes on the map. Enabled radios can contribute to coverage."
                                        })
                                        .on_disabled_hover_text("This group has no member nodes.")
                                        .clicked()
                                    {
                                        action = Some(ManagerAction::SetHidden(
                                            row.member_ids.clone(),
                                            any_visible,
                                        ));
                                    }
                                    if ui
                                        .small_button("Filter")
                                        .on_hover_text("Filter the left Network panel to show only this group.")
                                        .clicked()
                                    {
                                        action = Some(ManagerAction::Filter(row.id.clone()));
                                    }
                                    if ui
                                        .small_button("Delete")
                                        .on_hover_text("Delete this group (nodes are kept and unlinked from this group).")
                                        .clicked()
                                    {
                                        action = Some(ManagerAction::Delete(row.id.clone()));
                                    }
                                });
                            });
                        });
                    }
                }
            });
        });

        if live_field_change {
            self.save_network();
        }

        let settled = !ctx.egui_is_using_pointer() && !ctx.text_edit_focused();
        if (action.is_some() || settled || !is_open) && self.commit_groups_edit() {
            self.save_network();
        }

        if let Some(action) = action {
            match action {
                ManagerAction::Create { assign_selected } => {
                    let name = self.groups.new_group_name_draft.trim().to_string();
                    let color = self
                        .groups
                        .new_group_color_enabled
                        .then_some(self.groups.new_group_color_draft);
                    let members: Vec<_> = if assign_selected {
                        self.selection.selected_nodes.iter().copied().collect()
                    } else {
                        Vec::new()
                    };
                    if self.create_node_group(&name, color, &members).is_some() {
                        self.groups.new_group_name_draft.clear();
                    }
                }
                ManagerAction::Delete(id) => {
                    self.delete_node_group(&id);
                }
                ManagerAction::Select(ids, append) => {
                    if !append {
                        self.selection.selected_nodes.clear();
                    }
                    for id in ids {
                        self.selection.selected_nodes.insert(id);
                    }
                }
                ManagerAction::AddSelected(id) => {
                    let ids: Vec<_> = self.selection.selected_nodes.iter().copied().collect();
                    self.add_nodes_to_groups(&ids, &[id]);
                }
                ManagerAction::RemoveSelected(id) => {
                    let ids: Vec<_> = self.selection.selected_nodes.iter().copied().collect();
                    self.remove_nodes_from_groups(&ids, &[id]);
                }
                ManagerAction::SetEnabled(ids, enabled) => {
                    self.set_nodes_enabled(&ctx, &ids, enabled);
                }
                ManagerAction::SetHidden(ids, hidden) => {
                    self.set_nodes_hidden(&ids, hidden);
                }
                ManagerAction::Filter(id) => {
                    self.groups.node_group_filter = crate::app::NodeGroupFilter::Group(id);
                }
            }
        }

        if !is_open {
            self.groups.show_node_groups_window = false;
            self.groups.groups_edit_baseline = None;
        }
    }
}
