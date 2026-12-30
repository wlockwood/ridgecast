use eframe::egui;

/// Display names of groups shared by all existing nodes in `node_ids`, sorted alphabetically.
pub(super) fn common_group_names(
    mesh: &crate::graph::routing::MeshNetwork,
    node_ids: &[crate::graph::models::NodeId],
) -> Vec<String> {
    let mut iter = node_ids.iter().filter_map(|id| mesh.get_node(*id));
    let Some(first) = iter.next() else {
        return Vec::new();
    };
    let mut shared: std::collections::BTreeSet<&str> =
        first.groups.iter().map(String::as_str).collect();
    for node in iter {
        shared.retain(|gid| node.in_group(gid));
        if shared.is_empty() {
            return Vec::new();
        }
    }
    let mut names: Vec<String> = shared
        .into_iter()
        .map(|gid| {
            mesh.get_group(gid)
                .map(|g| g.name.clone())
                .unwrap_or_else(|| gid.to_owned())
        })
        .collect();
    names.sort_by_cached_key(|name| name.to_lowercase());
    names
}

/// Reusable multi-group picker + inline new-group field for import and merge dialogs.
pub(crate) fn show_import_group_picker_ui(
    ui: &mut egui::Ui,
    id_salt: &str,
    mesh: &crate::graph::routing::MeshNetwork,
    target: &mut crate::graph::models::ImportGroupTarget,
    suggested_name: Option<&str>,
) {
    target
        .group_ids
        .retain(|group_id| mesh.groups.contains_key(group_id));
    let available = mesh.available_groups();
    let selected_summary = if target.group_ids.is_empty() {
        "None".to_string()
    } else {
        target
            .group_ids
            .iter()
            .filter_map(|gid| mesh.get_group(gid).map(|g| g.name.clone()))
            .collect::<Vec<_>>()
            .join(", ")
    };

    ui.horizontal_wrapped(|ui| {
        ui.label("Assign Group(s):")
            .on_hover_text("Optional node group(s) to assign to the resulting nodes.");
        if !available.is_empty() {
            ui.push_id((id_salt, "existing_menu"), |ui| {
                ui.menu_button(format!("Existing: {selected_summary}"), |ui| {
                    for group in &available {
                        let mut is_selected = target.group_ids.iter().any(|id| id == &group.id);
                        ui.horizontal(|ui| {
                            if let Some(color) = group.color {
                                let (rect, resp) = ui.allocate_exact_size(
                                    egui::vec2(10.0, 10.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_filled(
                                    rect.center(),
                                    4.0,
                                    egui::Color32::from_rgba_unmultiplied(
                                        color[0], color[1], color[2], color[3],
                                    ),
                                );
                                resp.on_hover_text(format!("Group color for \"{}\".", group.name));
                            }
                            if ui
                                .checkbox(&mut is_selected, &group.name)
                                .on_hover_text(format!("Assign imported nodes to \"{}\".", group.name))
                                .changed()
                            {
                                if is_selected {
                                    if !target.group_ids.contains(&group.id) {
                                        target.group_ids.push(group.id.clone());
                                    }
                                } else {
                                    target.group_ids.retain(|id| id != &group.id);
                                }
                            }
                        });
                    }
                })
                .response
                .on_hover_text("Choose existing node group(s) for the imported nodes.");
            });
        }
        ui.add(
            egui::TextEdit::singleline(&mut target.new_group_name)
                .desired_width(170.0)
                .hint_text("New group (; for multiple)"),
        )
        .on_hover_text("Create and assign new node group(s) on import. Separate multiple group names with ';'.");

        if let Some(stem) = suggested_name.map(str::trim).filter(|s| !s.is_empty())
            && target.new_group_name.trim() != stem
            && ui
                .button("Use File Name")
                .on_hover_text(format!("Create or match a group named \"{stem}\"."))
                .clicked()
        {
            target.new_group_name = stem.to_string();
        }
        if !target.is_empty()
            && ui
                .button("Clear")
                .on_hover_text("Clear the target group assignment.")
                .clicked()
        {
            target.clear();
        }
    });
}
