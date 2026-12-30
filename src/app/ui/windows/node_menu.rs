use super::{BulkNodeEdit, node_action_label};
use crate::app::{NetworkCommand, RidgeCastApp};
use crate::graph::models::NodeProfile;
use eframe::egui;

/// A node action picked from a right-click menu.
pub(crate) enum NodeMenuRequest {
    /// Open the single-node editor (one id) or the bulk editor (several).
    Edit(Vec<crate::graph::models::NodeId>),
    /// Copy the named node; the caller decides where the copy lands.
    Duplicate(crate::graph::models::NodeId),
    SetHidden(Vec<crate::graph::models::NodeId>, bool),
    SetEnabled(Vec<crate::graph::models::NodeId>, bool),
    Convert(
        Vec<crate::graph::models::NodeId>,
        crate::graph::models::NodeType,
    ),
    ToggleGroup(Vec<crate::graph::models::NodeId>, String),
    RemoveFromAllGroups(Vec<crate::graph::models::NodeId>),
    OpenGroupsManager,
    Delete(Vec<crate::graph::models::NodeId>),
    /// Pin the independent-paths overlay to these two nodes.
    ShowIndependentPaths(crate::graph::models::NodeId, crate::graph::models::NodeId),
}

#[derive(Clone, Copy)]
pub(crate) struct NodeMenuAccess {
    pub(crate) edit_nodes: bool,
    pub(crate) edit_catalog: bool,
}

pub(crate) const VIEW_ONLY_NETWORK: &str =
    "This network is read-only. Ask the publisher for an edit link to change nodes.";
pub(crate) const PUBLISHER_ONLY_CATALOG: &str = "Open the shared network as its administrator or publisher to change shared systems and group definitions.";

/// Draws the target header (and view-only notice if applicable) for a node context menu.
pub(crate) fn node_context_menu_header(
    ui: &mut egui::Ui,
    mesh: &crate::graph::routing::MeshNetwork,
    ids: &[crate::graph::models::NodeId],
    access: NodeMenuAccess,
) {
    if ids.is_empty() {
        return;
    }
    if ids.len() > 1 {
        crate::app::ui::menu_header(ui, &format!("{} Nodes Selected", ids.len()), 28);
    } else {
        let name = mesh
            .get_node(ids[0])
            .map(|node| node.active_name().to_string())
            .filter(|name| !name.is_empty());
        crate::app::ui::menu_header(ui, name.as_deref().unwrap_or("Unnamed Node"), 28);
    }
    if !access.edit_nodes {
        crate::app::ui::menu_note(ui, "View-only network", ui.visuals().warn_fg_color)
            .on_hover_text(VIEW_ONLY_NETWORK);
    }
}

/// Draws the non-destructive edit/visibility/group actions for a node context menu.
/// Uses counted labels such as "Disable 5 Nodes" for batches, which cannot be duplicated.
/// A mixed batch can be hidden if any node is visible and disabled if any node is enabled.
pub(crate) fn node_context_menu_edit_items(
    ui: &mut egui::Ui,
    mesh: &crate::graph::routing::MeshNetwork,
    ids: &[crate::graph::models::NodeId],
    access: NodeMenuAccess,
) -> Option<NodeMenuRequest> {
    if ids.is_empty() {
        return None;
    }
    let count = ids.len();
    let multi = count > 1;
    let any_visible = ids
        .iter()
        .filter_map(|id| mesh.get_node(*id))
        .any(|node| !node.hidden);
    let any_radio = ids
        .iter()
        .filter_map(|id| mesh.get_node(*id))
        .any(|node| node.node_type != crate::graph::models::NodeType::Marker);
    let any_marker = ids
        .iter()
        .filter_map(|id| mesh.get_node(*id))
        .any(|node| node.node_type == crate::graph::models::NodeType::Marker);
    let any_enabled = ids
        .iter()
        .filter_map(|id| mesh.get_node(*id))
        .any(|node| node.enabled);

    let mut request = None;

    if ui
        .add_enabled(
            access.edit_nodes,
            egui::Button::new(node_action_label("Edit", count, true)),
        )
        .on_disabled_hover_text(VIEW_ONLY_NETWORK)
        .on_hover_text(if multi {
            "Open the bulk editor for the selected nodes."
        } else {
            "Open the node properties editor."
        })
        .clicked()
    {
        request = Some(NodeMenuRequest::Edit(ids.to_vec()));
    }

    if !multi
        && ui
            .add_enabled(access.edit_nodes, egui::Button::new("Duplicate"))
            .on_disabled_hover_text(VIEW_ONLY_NETWORK)
            .on_hover_text("Create a copy of this node nearby with the same settings.")
            .clicked()
    {
        request = Some(NodeMenuRequest::Duplicate(ids[0]));
    }

    for (visible, label, role, tip) in [
        (
            any_radio,
            "Convert to Marker",
            crate::graph::models::NodeType::Marker,
            "Convert selected radios to markers. Their radio settings are retained but are not used while they are markers.",
        ),
        (
            any_marker,
            "Convert to Repeater",
            crate::graph::models::NodeType::Repeater,
            "Convert selected markers to repeater nodes using their saved radio settings.",
        ),
        (
            any_marker,
            "Convert to User",
            crate::graph::models::NodeType::User,
            "Convert selected markers to user nodes using their saved radio settings.",
        ),
    ] {
        if visible
            && ui
                .add_enabled(access.edit_nodes, egui::Button::new(label))
                .on_disabled_hover_text(VIEW_ONLY_NETWORK)
                .on_hover_text(tip)
                .clicked()
        {
            request = Some(NodeMenuRequest::Convert(ids.to_vec(), role));
        }
    }

    let hide_verb = if any_visible { "Hide" } else { "Show" };
    if ui
        .add_enabled(
            access.edit_nodes,
            egui::Button::new(node_action_label(hide_verb, count, false)),
        )
        .on_disabled_hover_text(VIEW_ONLY_NETWORK)
        .on_hover_text(if any_visible {
            "Hide the selected nodes on the map and exclude them from coverage."
        } else {
            "Show the selected nodes on the map. Enabled radios can contribute to coverage."
        })
        .clicked()
    {
        request = Some(NodeMenuRequest::SetHidden(ids.to_vec(), any_visible));
    }

    if any_radio {
        let enable_verb = if any_enabled { "Disable" } else { "Enable" };
        if ui
            .add_enabled(
                access.edit_nodes,
                egui::Button::new(node_action_label(enable_verb, count, false)),
            )
            .on_disabled_hover_text(VIEW_ONLY_NETWORK)
            .on_hover_text(if any_enabled {
                "Disable the selected nodes for link and coverage calculations."
            } else {
                "Enable the selected nodes for link and coverage calculations."
            })
            .clicked()
        {
            request = Some(NodeMenuRequest::SetEnabled(ids.to_vec(), !any_enabled));
        }
    }

    let available_groups = mesh.available_groups();
    let any_has_groups = ids
        .iter()
        .filter_map(|id| mesh.get_node(*id))
        .any(|node| !node.groups.is_empty());
    ui.menu_button("Groups", |ui| {
        if available_groups.is_empty() {
            ui.weak("No groups defined yet");
        } else {
            for group in &available_groups {
                let member_count = ids
                    .iter()
                    .filter_map(|id| mesh.get_node(*id))
                    .filter(|node| node.in_group(&group.id))
                    .count();
                let prefix = if member_count == count {
                    "[x]"
                } else if member_count > 0 {
                    "[-]"
                } else {
                    "[ ]"
                };
                if ui
                    .add_enabled(
                        access.edit_nodes,
                        egui::Button::new(format!("{prefix} {}", group.name)),
                    )
                    .on_disabled_hover_text(VIEW_ONLY_NETWORK)
                    .on_hover_text(if member_count == count {
                        format!("Remove from group \"{}\".", group.name)
                    } else {
                        format!("Add to group \"{}\".", group.name)
                    })
                    .clicked()
                {
                    request = Some(NodeMenuRequest::ToggleGroup(ids.to_vec(), group.id.clone()));
                    ui.close();
                }
            }
        }
        if any_has_groups {
            ui.separator();
            if ui
                .add_enabled(
                    access.edit_nodes,
                    egui::Button::new("Remove from All Groups"),
                )
                .on_disabled_hover_text(VIEW_ONLY_NETWORK)
                .on_hover_text("Clear all group memberships on these nodes.")
                .clicked()
            {
                request = Some(NodeMenuRequest::RemoveFromAllGroups(ids.to_vec()));
                ui.close();
            }
        }
        ui.separator();
        if ui
            .add_enabled(access.edit_catalog, egui::Button::new("Manage Groups…"))
            .on_disabled_hover_text(PUBLISHER_ONLY_CATALOG)
            .on_hover_text("Open the Node Groups Manager window.")
            .clicked()
        {
            request = Some(NodeMenuRequest::OpenGroupsManager);
            ui.close();
        }
    })
    .response
    .on_hover_text("Assign or remove node group memberships.");

    if request.is_some() {
        ui.close();
    }
    request
}

/// Draws the Advanced two-node Independent Paths menu action when two nodes are selected.
pub(crate) fn node_context_menu_independent_paths_item(
    ui: &mut egui::Ui,
    ids: &[crate::graph::models::NodeId],
) -> Option<NodeMenuRequest> {
    if ids.len() == 2
        && crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Advanced)
        && ui
            .button("Show Independent Paths")
            .on_hover_text(
                "Draw up to three routes between these two nodes that share no \
                 intermediate node: the best solid yellow, alternates dashed cyan and \
                 green. The node you selected first is the source. Stays on the map \
                 until cleared from the map's right-click menu.",
            )
            .clicked()
    {
        ui.close();
        return Some(NodeMenuRequest::ShowIndependentPaths(ids[0], ids[1]));
    }
    None
}

/// Draws the destructive Delete item for a node context menu.
pub(crate) fn node_context_menu_delete_item(
    ui: &mut egui::Ui,
    ids: &[crate::graph::models::NodeId],
    access: NodeMenuAccess,
) -> Option<NodeMenuRequest> {
    if ids.is_empty() {
        return None;
    }
    let count = ids.len();
    let multi = count > 1;
    let label_text = node_action_label("Delete", count, false);
    let label = if access.edit_nodes {
        egui::RichText::new(label_text).color(ui.visuals().error_fg_color)
    } else {
        egui::RichText::new(label_text)
    };
    if ui
        .add_enabled(access.edit_nodes, egui::Button::new(label))
        .on_disabled_hover_text(VIEW_ONLY_NETWORK)
        .on_hover_text(if multi {
            "Permanently remove the selected nodes from the network."
        } else {
            "Permanently remove this node from the network."
        })
        .clicked()
    {
        ui.close();
        return Some(NodeMenuRequest::Delete(ids.to_vec()));
    }
    None
}

/// Draws the complete node context menu (header, edit actions, route action, location, and delete).
pub(crate) fn node_context_menu_items(
    ui: &mut egui::Ui,
    mesh: &crate::graph::routing::MeshNetwork,
    ids: &[crate::graph::models::NodeId],
    access: NodeMenuAccess,
    point: Option<walkers::Position>,
) -> Option<NodeMenuRequest> {
    if ids.is_empty() {
        return None;
    }
    let mut sections = crate::app::ui::MenuSections::default();
    let mut request = None;

    sections.begin(ui);
    node_context_menu_header(ui, mesh, ids, access);
    if let Some(req) = node_context_menu_edit_items(ui, mesh, ids, access) {
        request = Some(req);
    }

    if ids.len() == 2
        && crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Advanced)
    {
        sections.begin(ui);
        if let Some(req) = node_context_menu_independent_paths_item(ui, ids) {
            request = Some(req);
        }
    }

    if let Some(point) = point {
        sections.begin(ui);
        crate::app::ui::copy_coordinates_menu_item(ui, point);
        crate::app::ui::google_maps_menu_item(ui, point);
    }

    sections.begin(ui);
    if let Some(req) = node_context_menu_delete_item(ui, ids, access) {
        request = Some(req);
    }

    request
}

impl RidgeCastApp {
    /// Carries out a node context-menu pick.
    ///
    /// The map's own menu intercepts `Duplicate` first so the copy lands beside
    /// the original on screen; everywhere else it is offset a short way east.
    pub(crate) fn handle_node_menu_request(
        &mut self,
        ctx: &egui::Context,
        request: NodeMenuRequest,
    ) {
        match request {
            NodeMenuRequest::Edit(ids) => self.open_node_editor(&ids),
            NodeMenuRequest::Duplicate(id) => {
                if let Some(source) = self.mesh.get_node(id).cloned() {
                    let (lat, lon) = (source.lat, source.lon + 0.01);
                    self.duplicate_node(ctx, &source, lat, lon);
                }
            }
            NodeMenuRequest::SetHidden(ids, hidden) => self.set_nodes_hidden(&ids, hidden),
            NodeMenuRequest::SetEnabled(ids, enabled) => self.set_nodes_enabled(ctx, &ids, enabled),
            NodeMenuRequest::Convert(ids, role) => self.convert_nodes(ctx, &ids, role),
            NodeMenuRequest::ToggleGroup(ids, group_id) => {
                self.toggle_nodes_in_group(&ids, &group_id);
            }
            NodeMenuRequest::RemoveFromAllGroups(ids) => {
                self.clear_nodes_groups(&ids);
            }
            NodeMenuRequest::OpenGroupsManager => {
                if self.can_edit_shared_catalog() {
                    self.groups.show_node_groups_window = true;
                }
            }
            NodeMenuRequest::Delete(ids) => self.request_node_removal(&ids),
            NodeMenuRequest::ShowIndependentPaths(a, b) => {
                // The menu lists the pair by ID; the selection order decides the source.
                let pair = crate::app::independent_paths::selected_pair(
                    &self.selection.selected_node_recency,
                    &std::collections::HashSet::from([a, b]),
                )
                .unwrap_or((a, b));
                self.graph_display.independent_paths.pin(pair.0, pair.1);
            }
        }
    }

    /// Opens the single-node editor for one id, or the bulk editor for several.
    pub(crate) fn open_node_editor(&mut self, ids: &[crate::graph::models::NodeId]) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        if ids.len() > 1 {
            let profiles: Vec<NodeProfile> = ids
                .iter()
                .filter_map(|id| self.mesh.get_node(*id).cloned())
                .collect();
            if profiles.len() > 1 {
                self.node_edit.bulk_editing_nodes = Some(BulkNodeEdit::new(
                    &profiles,
                    self.coverage_settings.range_m / 1000.0,
                ));
            }
        } else if let Some(id) = ids.first()
            && let Some(node) = self.mesh.get_node(*id).cloned()
        {
            self.node_edit.editing_node = Some((*id, node.clone(), node));
        }
    }

    /// Adds a copy of `source` at the given position as its own undo entry.
    pub(crate) fn duplicate_node(
        &mut self,
        ctx: &egui::Context,
        source: &NodeProfile,
        lat: f64,
        lon: f64,
    ) {
        let Some(new_id) = self.allocate_node_id_for_edit() else {
            return;
        };
        let mut new_node = source.clone();
        new_node.external_key = None;
        new_node.id = new_id;
        new_node.radio.site = None;
        if !new_node.name.ends_with("(Copy)") {
            new_node.name = format!("{} (Copy)", new_node.name);
        }
        new_node.lat = lat;
        new_node.lon = lon;
        self.mesh.add_node(new_node.clone());
        self.push_command(NetworkCommand::NodeAdded(new_node));
        self.save_network();
        self.trigger_recalculation(ctx, Some(new_id));
    }

    /// Deletes one node outright, or raises the bulk confirmation for several.
    ///
    /// The confirmation acts on the current selection, which every node menu
    /// has already retargeted onto the nodes it named.
    pub(crate) fn request_node_removal(&mut self, ids: &[crate::graph::models::NodeId]) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        if ids.len() > 1 {
            self.show_delete_nodes_confirm =
                Some(crate::app::menu_commands::PendingNodeDeletion::new(
                    self.network_document.epoch,
                    ids,
                ));
            return;
        }
        let Some(id) = ids.first() else {
            return;
        };
        if let Some(removed_node) = self.mesh.get_node(*id).cloned() {
            let links_to_remove: Vec<_> = self
                .mesh
                .links()
                .filter(|l| l.source_id == *id || l.target_id == *id)
                .cloned()
                .collect();
            self.mesh.remove_node(*id);
            self.push_command(NetworkCommand::NodeRemoved {
                node: removed_node,
                links: links_to_remove,
            });
        }
        self.selection.selected_nodes.remove(id);
        self.forget_missing_nodes();
        self.save_network();
    }
}

#[cfg(test)]
mod node_menu_label_tests {
    use super::node_action_label;

    #[test]
    fn one_node_keeps_the_singular_wording() {
        assert_eq!(node_action_label("Edit", 1, true), "Edit…");
        assert_eq!(node_action_label("Delete", 1, false), "Delete");
        assert_eq!(node_action_label("Disable", 1, false), "Disable");
        assert_eq!(node_action_label("Hide", 1, false), "Hide");
    }

    #[test]
    fn several_nodes_are_counted_and_pluralized() {
        assert_eq!(node_action_label("Disable", 5, false), "Disable 5 Nodes");
        assert_eq!(node_action_label("Delete", 7, false), "Delete 7 Nodes");
        assert_eq!(node_action_label("Edit", 2, true), "Edit 2 Nodes…");
    }

    #[test]
    fn node_context_menu_hides_independent_paths_in_basic_mode() {
        use crate::app::InterfaceLevel;
        use crate::app::test_frame::RunTestFrame;

        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 1,
            name: "Alpha".into(),
            ..Default::default()
        });
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 2,
            name: "Bravo".into(),
            ..Default::default()
        });

        let render_menu = |level: InterfaceLevel, access: super::NodeMenuAccess| -> Vec<String> {
            let ctx = egui::Context::default();
            let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
                crate::app::ui::interface_level::with_level(level, || {
                    super::node_context_menu_items(ui, &mesh, &[1, 2], access, None);
                });
            });
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect()
        };

        let local = super::NodeMenuAccess {
            edit_nodes: true,
            edit_catalog: true,
        };
        let basic_labels = render_menu(InterfaceLevel::Basic, local);
        assert!(basic_labels.iter().any(|l| l == "2 Nodes Selected"));
        assert!(basic_labels.iter().any(|l| l == "Edit 2 Nodes…"));
        assert!(basic_labels.iter().any(|l| l == "Delete 2 Nodes"));
        assert!(!basic_labels.iter().any(|l| l == "Show Independent Paths"));

        let adv_labels = render_menu(InterfaceLevel::Advanced, local);
        assert!(adv_labels.iter().any(|l| l == "Show Independent Paths"));

        let view_only = render_menu(
            InterfaceLevel::Advanced,
            super::NodeMenuAccess {
                edit_nodes: false,
                edit_catalog: false,
            },
        );
        assert!(view_only.iter().any(|l| l == "View-only network"));
        assert!(view_only.iter().any(|l| l == "Show Independent Paths"));
    }

    #[test]
    fn node_context_menu_places_header_first_delete_last_and_hides_disable_on_markers() {
        use crate::app::InterfaceLevel;
        use crate::app::test_frame::RunTestFrame;
        use crate::graph::models::NodeType;

        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 1,
            name: "Capitol Peak".into(),
            lat: 47.0,
            lon: -123.0,
            ..Default::default()
        });
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 2,
            name: "Trailhead".into(),
            node_type: NodeType::Marker,
            lat: 47.1,
            lon: -123.1,
            ..Default::default()
        });

        let access = super::NodeMenuAccess {
            edit_nodes: true,
            edit_catalog: true,
        };

        let render = |id: crate::graph::models::NodeId| -> Vec<(f32, String)> {
            let ctx = egui::Context::default();
            let point = walkers::Position::new(-123.0, 47.0);
            let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
                crate::app::ui::interface_level::with_level(InterfaceLevel::Advanced, || {
                    super::node_context_menu_items(ui, &mesh, &[id], access, Some(point));
                });
            });
            let mut items: Vec<(f32, String)> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some((text.pos.y, text.galley.text().to_owned())),
                    _ => None,
                })
                .collect();
            items.sort_by(|a, b| a.0.total_cmp(&b.0));
            items
        };

        let radio_items = render(1);
        assert!(
            radio_items
                .iter()
                .any(|(_, text)| text == "Convert to Marker")
        );
        let y_of = |label: &str| {
            radio_items
                .iter()
                .find(|(_, text)| text == label)
                .map(|(y, _)| *y)
                .unwrap_or_else(|| panic!("missing {label:?} in {radio_items:?}"))
        };
        assert!(y_of("Capitol Peak") < y_of("Edit…"));
        assert!(y_of("Edit…") < y_of("Duplicate"));
        assert!(y_of("Edit…") < y_of("Disable"));
        assert!(y_of("Edit…") < y_of("Copy Lat/Long"));
        assert!(y_of("Copy Lat/Long") < y_of("Open in Google Maps"));
        assert!(y_of("Open in Google Maps") < y_of("Delete"));

        let marker_items = render(2);
        assert!(
            marker_items
                .iter()
                .any(|(_, text)| text == "Convert to Repeater")
        );
        assert!(
            marker_items
                .iter()
                .any(|(_, text)| text == "Convert to User")
        );
        assert!(marker_items.iter().any(|(_, text)| text == "Trailhead"));
        assert!(
            !marker_items
                .iter()
                .any(|(_, text)| text == "Disable" || text == "Enable")
        );
    }
}
