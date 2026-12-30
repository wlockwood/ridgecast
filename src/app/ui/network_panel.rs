//! Persistent site navigator and selected-site inspector.
use crate::app::{LinkSortMode, NodeGroupFilter, NodeSortMode, RidgeCastApp};
use crate::graph::{models::NodeId, routing::MeshNetwork};
use eframe::egui;
use std::collections::{HashMap, HashSet};
use walkers::Position;

mod detail_groups;

fn navigator_row_height(ui: &egui::Ui) -> f32 {
    ui.text_style_height(&egui::TextStyle::Button)
        .max(ui.spacing().interact_size.y)
}

/// A section shares the outer group's scroll area and paints only its visible rows.
fn navigator_group_rows(
    ui: &mut egui::Ui,
    count: usize,
    paint: impl FnOnce(&mut egui::Ui, std::ops::Range<usize>),
) {
    let pitch = navigator_row_height(ui) + ui.spacing().item_spacing.y;
    let y = ui.cursor().min.y;
    let clip = ui.clip_rect();
    let height = count as f32 * pitch;
    if clip.max.y <= y || clip.min.y >= y + height {
        ui.add_space(height);
        return;
    }
    let start = (((clip.min.y - y) / pitch).floor() as usize).min(count);
    let end = (((clip.max.y - y) / pitch).ceil() as usize)
        .saturating_add(1)
        .clamp(start, count);

    ui.add_space(start as f32 * pitch);
    if start < end {
        ui.skip_ahead_auto_ids(start);
        paint(ui, start..end);
    }
    ui.add_space((count - end) as f32 * pitch);
}

fn navigator_rows(
    ui: &mut egui::Ui,
    count: usize,
    mut paint: impl FnMut(&mut egui::Ui, std::ops::Range<usize>),
) {
    let height = navigator_row_height(ui);
    egui::ScrollArea::vertical()
        .id_salt("network_nodes")
        .max_height((ui.available_height() * 0.42).max(90.0))
        .min_scrolled_height(60.0)
        .auto_shrink([false, false])
        .show_rows(ui, height, count, |ui, rows| paint(ui, rows));
}

fn navigator_group_members<'a>(
    mesh: &'a MeshNetwork,
    ordered_ids: &[NodeId],
) -> (HashMap<&'a str, Vec<NodeId>>, Vec<NodeId>) {
    let mut grouped = HashMap::<&str, Vec<NodeId>>::new();
    let mut ungrouped = Vec::new();
    for node in ordered_ids.iter().filter_map(|id| mesh.get_node(*id)) {
        if node.groups.is_empty() {
            ungrouped.push(node.id);
        }
        for id in &node.groups {
            let members = grouped.entry(id.as_str()).or_default();
            if members.last() != Some(&node.id) {
                members.push(node.id);
            }
        }
    }
    (grouped, ungrouped)
}

fn navigator_select_members(
    ui: &mut egui::Ui,
    caption: &str,
    tooltip: impl Into<egui::WidgetText>,
    members: &[NodeId],
    selected_nodes: &mut HashSet<NodeId>,
) -> egui::Response {
    let all_selected = !members.is_empty() && members.iter().all(|id| selected_nodes.contains(id));
    let mut button = egui::Button::new(caption).small();
    if all_selected {
        button = button.fill(ui.visuals().selection.bg_fill);
    }
    let response = ui
        .add_enabled(!members.is_empty(), button)
        .on_hover_text(tooltip)
        .on_disabled_hover_text("No nodes match the current group filter.");
    if response.clicked() {
        if !ui.input(|i| i.modifiers.shift) {
            selected_nodes.clear();
        }
        selected_nodes.extend(members.iter().copied());
        ui.ctx().request_repaint();
    }
    response
}

fn navigator_label(ui: &mut egui::Ui, selected: bool, name: String) -> egui::Response {
    let text: String = name
        .chars()
        .map(|ch| if matches!(ch, '\r' | '\n') { ' ' } else { ch })
        .take(256)
        .collect();
    ui.add(egui::Button::selectable(selected, text).truncate())
}

pub(super) fn handle_node_row_click(
    ui: &egui::Ui,
    response: &egui::Response,
    node: &crate::graph::models::NodeProfile,
    selected_nodes: &mut HashSet<NodeId>,
) -> Option<Position> {
    if response.clicked() {
        if !ui.input(|i| i.modifiers.ctrl) {
            selected_nodes.clear();
            selected_nodes.insert(node.id);
        } else if !selected_nodes.insert(node.id) {
            selected_nodes.remove(&node.id);
        }
    }
    response
        .double_clicked()
        .then(|| Position::new(node.lon, node.lat))
}

struct NavigatorNodeMenu<'a> {
    request: &'a mut Option<super::windows::NodeMenuRequest>,
    access: super::windows::NodeMenuAccess,
}

fn draw_navigator_node_row(
    ui: &mut egui::Ui,
    mesh: &crate::graph::routing::MeshNetwork,
    shortname: &crate::graph::models::ShortnameSettings,
    node_id: crate::graph::models::NodeId,
    selected_nodes: &mut std::collections::HashSet<crate::graph::models::NodeId>,
    center_request: &mut Option<Position>,
    menu: &mut NavigatorNodeMenu<'_>,
) {
    let Some(node) = mesh.get_node(node_id) else {
        return;
    };
    let is_selected = selected_nodes.contains(&node.id);
    let row_height = navigator_row_height(ui);
    let response = ui
        .push_id(node.id, |ui| {
            ui.horizontal(|ui| {
                ui.set_height(row_height);
                const BADGE_SIZE: f32 = 8.0;
                let badge_count = node.groups.len().min(3);
                let reserve = badge_count as f32 * (BADGE_SIZE + ui.spacing().item_spacing.x);
                let label_w = (ui.available_width() - reserve).max(40.0);
                let short = node.short_string(shortname);
                let resp = ui
                    .allocate_ui_with_layout(
                        egui::vec2(label_w, row_height),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| navigator_label(ui, is_selected, short),
                    )
                    .inner
                    .on_hover_text(format!(
                        "{}\nSelect this node. Ctrl-click to extend selection, double-click to center, or right-click for actions.",
                        node.name
                    ));
                if !node.groups.is_empty() {
                    let group_names: Vec<String> = node
                        .groups
                        .iter()
                        .map(|gid| {
                            mesh.get_group(gid)
                                .map(|g| g.name.clone())
                                .unwrap_or_else(|| gid.clone())
                        })
                        .collect();
                    let tooltip = format!("Groups: {}", group_names.join(", "));
                    for gid in node.groups.iter().take(badge_count) {
                        let (dot_rect, dot_resp) = ui.allocate_exact_size(
                            egui::Vec2::splat(BADGE_SIZE),
                            egui::Sense::hover(),
                        );
                        let fill = mesh
                            .get_group(gid)
                            .and_then(|g| g.color)
                            .map(|c| egui::Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]))
                            .unwrap_or_else(|| egui::Color32::from_gray(150));
                        ui.painter().circle_filled(dot_rect.center(), 3.5, fill);
                        dot_resp.on_hover_text(&tooltip);
                    }
                }
                resp
            })
            .inner
        })
        .inner;

    if let Some(position) = handle_node_row_click(ui, &response, node, selected_nodes) {
        *center_request = Some(position);
    }
    if response.secondary_clicked() && !selected_nodes.contains(&node.id) {
        selected_nodes.clear();
        selected_nodes.insert(node.id);
    }

    let row_id = node.id;
    let point = Position::new(node.lon, node.lat);
    response.context_menu(|ui| {
        let ids: Vec<crate::graph::models::NodeId> =
            if selected_nodes.contains(&row_id) && selected_nodes.len() > 1 {
                let mut ids: Vec<crate::graph::models::NodeId> =
                    selected_nodes.iter().copied().collect();
                ids.sort();
                ids
            } else {
                vec![row_id]
            };
        if let Some(request) =
            super::windows::node_context_menu_items(ui, mesh, &ids, menu.access, Some(point))
        {
            *menu.request = Some(request);
        }
    });
}

fn node_details_scope(
    ui: &mut egui::Ui,
    node: crate::graph::models::NodeId,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    // Captions repeat across selected sites. Key the whole card by identity
    // so nested persistent widgets neither collide nor move state on sorting.
    ui.push_id(("network_node_details", node), add_contents);
}

impl RidgeCastApp {
    /// Draws the site list and, below it, details for the selected sites. Row ordering and
    /// per-node link rows come from cached `node_rows` state refreshed once per frame; sort scores
    /// are computed in the background, so the list can briefly be `None` ("Updating...").
    pub(crate) fn show_network_navigator(&mut self, ui: &mut egui::Ui) {
        super::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::NetworkPanel),
            || {
                let advanced = super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                let active_sort = self.effective_node_sort_mode();
                let access = super::windows::NodeMenuAccess {
                    edit_nodes: self.can_edit_shared_nodes(),
                    edit_catalog: self.can_edit_shared_catalog(),
                };
                ui.horizontal(|ui| {
                    ui.heading("Network");
                    super::tool_guides::panel_button(ui, super::tool_guides::ToolGuide::Network);
                });
                ui.small("Ctrl-click for multiple sites · Double-click to center");
                if let NodeGroupFilter::Group(ref gid) = self.groups.node_group_filter
                    && self.mesh.get_group(gid).is_none()
                {
                    self.groups.node_group_filter = NodeGroupFilter::All;
                }
                let has_nodes = self.mesh.nodes().next().is_some();
                self.update_node_sort_scores(ui.ctx());
                let (score_snapshot, score_revision) = {
                    let (snapshot, revision) = self.graph_display.node_sort_scores.snapshot();
                    (snapshot.clone(), revision)
                };
                let mut sorted_nodes = self.graph_display.node_rows.order.frame_scored(
                    has_nodes.then(|| {
                        crate::app::node_list::NodeOrderKey::new(
                            &self.mesh,
                            &self.network_document,
                            active_sort,
                            self.global_snr_threshold,
                            &self.terrain_manager,
                        )
                        .with_scores_revision(score_revision)
                        .with_group_filter(self.groups.node_group_filter.clone())
                    }),
                    &self.mesh,
                    &self.terrain_manager,
                    &score_snapshot,
                    ui.ctx(),
                );
                if !has_nodes {
                    self.graph_display
                        .node_rows
                        .links
                        .frame(None, &self.mesh, ui.ctx());
                    ui.horizontal(|ui| {
                if ui
                    .add_enabled(access.edit_catalog, egui::Button::new("Groups…"))
                    .on_disabled_hover_text(super::windows::PUBLISHER_ONLY_CATALOG)
                    .on_hover_text("Open the Node Groups Manager to create, rename, color, or delete node groups.")
                    .clicked()
                {
                    self.groups.show_node_groups_window = true;
                }
            });
                    if ui
                        .add_enabled(
                            access.edit_nodes,
                            egui::Button::new("Add Node at Coordinates…"),
                        )
                        .on_disabled_hover_text(super::windows::VIEW_ONLY_NETWORK)
                        .on_hover_text("Create the first site from latitude and longitude.")
                        .clicked()
                    {
                        self.add_node.show_add_node_dialog = true;
                    }
                    if access.edit_nodes {
                        ui.label("Right-click the map and choose Add Node Here.");
                    }
                    if self.map_manager.base_map == crate::map::tiles::BaseMap::None {
                        ui.weak("Basemap off. Open Layers to choose a basemap.");
                    }
                } else {
                    // Deferred so row/header closures can borrow `self` immutably while drawing.
                    enum GroupPanelAction {
                        SetEnabled(Vec<crate::graph::models::NodeId>, bool),
                        SetHidden(Vec<crate::graph::models::NodeId>, bool),
                        AddSelectedToGroup(String),
                    }
                    let mut node_menu_request: Option<crate::app::ui::windows::NodeMenuRequest> =
                        None;
                    let mut group_action: Option<GroupPanelAction> = None;
                    let mut detail_group_action = None;
                    let mut detail_link_profile = None;
                    let mut center_request: Option<Position> = None;
                    let mut navigator_menu = NavigatorNodeMenu {
                        request: &mut node_menu_request,
                        access,
                    };

                    ui.vertical(|ui| {
                            ui.vertical(|ui| {
                                let sort_label = ui.strong("Sort sites");
                                    let mut sort_choice = active_sort;
                                    egui::ComboBox::from_id_salt("network_sort").width(ui.available_width())
                                        .selected_text(match active_sort { NodeSortMode::Alphabetical => "Name A–Z", NodeSortMode::GoodLinks => "Good links", NodeSortMode::HarmonicConnectivity => "Harmonic connectivity", NodeSortMode::Elevation => "Elevation", NodeSortMode::SiteScoreArea => "Site score (area)", NodeSortMode::SiteScorePopulation => "Site score (population)" })
                                        .show_ui(ui, |ui| {
                                            for (mode, label, tip, req_adv) in [
                                                (NodeSortMode::Alphabetical, "Name A–Z", "Order the site list alphabetically by name.", false),
                                                (NodeSortMode::GoodLinks, "Good links", "Order the site list by number of links at or above the SNR threshold; calculations run in the background.", false),
                                                (NodeSortMode::HarmonicConnectivity, "Harmonic connectivity", "Put sites with more two-way connections first. Sites reached in fewer hops count more.", true),
                                                (NodeSortMode::Elevation, "Elevation", "Order the site list by elevation from the selected terrain data, highest first; calculations run in the background. Some sources include trees or buildings.", false),
                                                (NodeSortMode::SiteScoreArea, "Site score (area)", "Order the site list by Site Finder score weighted by covered land area, best first. Scores are computed in the background.", true),
                                                (NodeSortMode::SiteScorePopulation, "Site score (population)", "Order the site list by Site Finder score weighted by covered population, best first. Scores are computed in the background.", true),
                                            ] {
                                                if !req_adv || advanced {
                                                    ui.selectable_value(&mut sort_choice, mode, label).on_hover_text(tip);
                                                }
                                            }
                                        }).response.labelled_by(sort_label.id).on_hover_text("Choose how the Network site list is sorted.");
                                    if sort_choice != active_sort {
                                        self.node_sort_mode = sort_choice;
                                        self.update_node_sort_scores(ui.ctx());
                                        let (snapshot, revision) = {
                                            let (snapshot, revision) = self.graph_display.node_sort_scores.snapshot();
                                            (snapshot.clone(), revision)
                                        };
                                        sorted_nodes = self.graph_display.node_rows.order.frame_scored(
                                            Some(
                                                crate::app::node_list::NodeOrderKey::new(
                                                    &self.mesh,
                                                    &self.network_document,
                                                    sort_choice,
                                                    self.global_snr_threshold,
                                                    &self.terrain_manager,
                                                )
                                                .with_scores_revision(revision)
                                                .with_group_filter(self.groups.node_group_filter.clone()),
                                            ),
                                            &self.mesh,
                                            &self.terrain_manager,
                                            &snapshot,
                                            ui.ctx(),
                                        );
                                    }
                            });

                            let available_groups = self.mesh.available_groups();
                            let prev_filter = self.groups.node_group_filter.clone();
                            let filter_label = match &self.groups.node_group_filter {
                                NodeGroupFilter::All => "All Groups".to_string(),
                                NodeGroupFilter::Ungrouped => "Ungrouped".to_string(),
                                NodeGroupFilter::Group(id) => self
                                    .mesh
                                    .get_group(id)
                                    .map(|g| format!("Group: {}", g.name))
                                    .unwrap_or_else(|| "All Groups".to_string()),
                            };
                            ui.horizontal_wrapped(|ui| {
                                egui::ComboBox::from_id_salt("network_group_filter")
                                    .width(140.0)
                                    .selected_text(filter_label)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut self.groups.node_group_filter,
                                            NodeGroupFilter::All,
                                            "All Groups",
                                        )
                                        .on_hover_text("Show all nodes regardless of group membership.");
                                        ui.selectable_value(
                                            &mut self.groups.node_group_filter,
                                            NodeGroupFilter::Ungrouped,
                                            "Ungrouped",
                                        )
                                        .on_hover_text("Show only nodes that belong to no group.");
                                        for group in &available_groups {
                                            ui.selectable_value(
                                                &mut self.groups.node_group_filter,
                                                NodeGroupFilter::Group(group.id.clone()),
                                                &group.name,
                                            )
                                            .on_hover_text(format!("Filter the site list to nodes in \"{}\".", group.name));
                                        }
                                    })
                                    .response
                                    .on_hover_text("Filter the site list by node group.");

                                ui.checkbox(&mut self.groups.node_list_group_by_group, "By Group")
                                    .on_hover_text("Show a collapsible section for each group. A site in several groups appears in each section and counts once in the selection.");

                                if ui
                                    .add_enabled(access.edit_catalog, egui::Button::new("Groups…"))
                                    .on_disabled_hover_text(super::windows::PUBLISHER_ONLY_CATALOG)
                                    .on_hover_text("Open the Node Groups Manager to create, rename, color, or delete node groups.")
                                    .clicked()
                                {
                                    self.groups.show_node_groups_window = true;
                                }
                            });

                            if prev_filter != self.groups.node_group_filter {
                                let (snapshot, revision) = {
                                    let (snapshot, revision) = self.graph_display.node_sort_scores.snapshot();
                                    (snapshot.clone(), revision)
                                };
                                sorted_nodes = self.graph_display.node_rows.order.frame_scored(
                                    Some(
                                        crate::app::node_list::NodeOrderKey::new(
                                            &self.mesh,
                                            &self.network_document,
                                            active_sort,
                                            self.global_snr_threshold,
                                            &self.terrain_manager,
                                        )
                                        .with_scores_revision(revision)
                                        .with_group_filter(self.groups.node_group_filter.clone()),
                                    ),
                                    &self.mesh,
                                    &self.terrain_manager,
                                    &snapshot,
                                    ui.ctx(),
                                );
                            }

                            let ordered_slice = sorted_nodes.as_deref().map_or(&[][..], Vec::as_slice);
                            if self.groups.node_group_filter != NodeGroupFilter::All {
                                let filter_ids = ordered_slice;
                                let any_enabled = filter_ids
                                    .iter()
                                    .filter_map(|id| self.mesh.get_node(*id))
                                    .any(|n| n.enabled);
                                let any_visible = filter_ids
                                    .iter()
                                    .filter_map(|id| self.mesh.get_node(*id))
                                    .any(|n| !n.hidden);
                                ui.horizontal_wrapped(|ui| {
                                    navigator_select_members(
                                        ui,
                                        "Select All",
                                        "Select all nodes matching this group filter (hold Shift to append).",
                                        filter_ids,
                                        &mut self.selection.selected_nodes,
                                    );
                                    if ui
                                        .add_enabled(
                                            access.edit_nodes && !filter_ids.is_empty(),
                                            egui::Button::new(if any_enabled { "Disable All" } else { "Enable All" }).small(),
                                        )
                                        .on_hover_text(if any_enabled {
                                            "Exclude all matching nodes from network calculations."
                                        } else {
                                            "Enable all matching nodes for network calculations."
                                        })
                                        .on_disabled_hover_text(if access.edit_nodes { "No nodes match the current group filter." } else { super::windows::VIEW_ONLY_NETWORK })
                                        .clicked()
                                    {
                                        group_action = Some(GroupPanelAction::SetEnabled(filter_ids.to_vec(), !any_enabled));
                                    }
                                    if ui
                                        .add_enabled(
                                            access.edit_nodes && !filter_ids.is_empty(),
                                            egui::Button::new(if any_visible { "Hide All" } else { "Show All" }).small(),
                                        )
                                        .on_hover_text(if any_visible {
                                            "Hide all matching nodes on the map and exclude them from coverage."
                                        } else {
                                            "Show all matching nodes on the map. Enabled radios can contribute to coverage."
                                        })
                                        .on_disabled_hover_text(if access.edit_nodes { "No nodes match the current group filter." } else { super::windows::VIEW_ONLY_NETWORK })
                                        .clicked()
                                    {
                                        group_action = Some(GroupPanelAction::SetHidden(filter_ids.to_vec(), any_visible));
                                    }
                                    if let NodeGroupFilter::Group(ref gid) = self.groups.node_group_filter
                                        && !self.selection.selected_nodes.is_empty()
                                        && ui
                                            .add_enabled(access.edit_nodes, egui::Button::new("+ Selected"))
                                            .on_disabled_hover_text(super::windows::VIEW_ONLY_NETWORK)
                                            .on_hover_text("Add currently selected nodes to this group.")
                                            .clicked()
                                    {
                                        group_action = Some(GroupPanelAction::AddSelectedToGroup(gid.clone()));
                                    }
                                });
                            }

                            ui.separator();
                            if sorted_nodes.is_none() {
                                ui.weak("Updating node list…");
                            } else if self.graph_display.node_sort_scores.is_pending() && active_sort.site_score_population().is_some() {
                                ui.weak("Scoring sites in the background…");
                            }

                            let mesh = &self.mesh;
                            let shortname = &self.shortname;
                            let selected_nodes = &mut self.selection.selected_nodes;
                            let active_filter = &self.groups.node_group_filter;

                            if self.groups.node_list_group_by_group {
                                egui::ScrollArea::vertical()
                                    .id_salt("network_nodes_grouped")
                                    .max_height((ui.available_height() * 0.42).max(90.0))
                                    .min_scrolled_height(60.0)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        let (mut grouped, ungrouped) = navigator_group_members(mesh, ordered_slice);
                                        for group in &available_groups {
                                            if let NodeGroupFilter::Group(active_id) = active_filter
                                                && *active_id != group.id
                                            {
                                                continue;
                                            }
                                            if *active_filter == NodeGroupFilter::Ungrouped {
                                                continue;
                                            }
                                            let members = grouped.remove(group.id.as_str()).unwrap_or_default();
                                            let any_enabled = members
                                                .iter()
                                                .filter_map(|id| mesh.get_node(*id))
                                                .any(|n| n.enabled);
                                            let any_visible = members
                                                .iter()
                                                .filter_map(|id| mesh.get_node(*id))
                                                .any(|n| !n.hidden);

                                            let state = egui::collapsing_header::CollapsingState::load_with_default_open(
                                                ui.ctx(),
                                                ui.make_persistent_id(("nav_group_section", &group.id)),
                                                true,
                                            );
                                            state.show_header(ui, |ui| {
                                                ui.horizontal_wrapped(|ui| {
                                                    if let Some(c) = group.color {
                                                        let (dot_rect, dot_resp) = ui.allocate_exact_size(
                                                            egui::vec2(10.0, 10.0),
                                                            egui::Sense::hover(),
                                                        );
                                                        ui.painter().circle_filled(
                                                            dot_rect.center(),
                                                            4.0,
                                                            egui::Color32::from_rgba_unmultiplied(
                                                                c[0], c[1], c[2], c[3],
                                                            ),
                                                        );
                                                        dot_resp.on_hover_text(format!("Group badge color for \"{}\".", group.name));
                                                    }
                                                    ui.strong(format!("{} ({})", group.name, members.len()))
                                                        .on_hover_text(format!("Toggle collapsible section for group \"{}\".", group.name));
                                                    if !members.is_empty() {
                                                        navigator_select_members(
                                                            ui,
                                                            "Select",
                                                            format!("Select all nodes in \"{}\" (Shift adds to selection).", group.name),
                                                            &members,
                                                            selected_nodes,
                                                        );
                                                        if ui.add_enabled(access.edit_nodes, egui::Button::new(if any_enabled { "Disable" } else { "Enable" }).small())
                                                            .on_disabled_hover_text(super::windows::VIEW_ONLY_NETWORK)
                                                            .on_hover_text(if any_enabled {
                                                                format!("Disable all nodes in \"{}\".", group.name)
                                                            } else {
                                                                format!("Enable all nodes in \"{}\".", group.name)
                                                            })
                                                            .clicked()
                                                        {
                                                            group_action = Some(GroupPanelAction::SetEnabled(
                                                                members.clone(),
                                                                !any_enabled,
                                                            ));
                                                        }
                                                        if ui.add_enabled(access.edit_nodes, egui::Button::new(if any_visible { "Hide" } else { "Show" }).small())
                                                            .on_disabled_hover_text(super::windows::VIEW_ONLY_NETWORK)
                                                            .on_hover_text(if any_visible {
                                                                format!("Hide all nodes in \"{}\" on the map and exclude them from coverage.", group.name)
                                                            } else {
                                                                format!("Show all nodes in \"{}\" on the map. Enabled radios can contribute to coverage.", group.name)
                                                            })
                                                            .clicked()
                                                        {
                                                            group_action = Some(GroupPanelAction::SetHidden(
                                                                members.clone(),
                                                                any_visible,
                                                            ));
                                                        }
                                                    }
                                                });
                                            })
                                            .body(|ui| {
                                                if members.is_empty() {
                                                    ui.weak("(No matching nodes)");
                                                } else {
                                                    navigator_group_rows(ui, members.len(), |ui, rows| {
                                                        for id in &members[rows] {
                                                        draw_navigator_node_row(
                                                            ui,
                                                            mesh,
                                                            shortname,
                                                            *id,
                                                            selected_nodes,
                                                            &mut center_request,
                                                            &mut navigator_menu,
                                                        );
                                                        }
                                                    });
                                                }
                                            });
                                        }

                                        if matches!(
                                            active_filter,
                                            NodeGroupFilter::All | NodeGroupFilter::Ungrouped
                                        ) && !ungrouped.is_empty() {
                                            let any_enabled = ungrouped
                                                .iter()
                                                .filter_map(|id| mesh.get_node(*id))
                                                .any(|n| n.enabled);
                                            let any_visible = ungrouped
                                                .iter()
                                                .filter_map(|id| mesh.get_node(*id))
                                                .any(|n| !n.hidden);
                                            let state = egui::collapsing_header::CollapsingState::load_with_default_open(
                                                ui.ctx(),
                                                ui.make_persistent_id("nav_group_section_ungrouped"),
                                                true,
                                            );
                                            state.show_header(ui, |ui| {
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.strong(format!("Ungrouped ({})", ungrouped.len()))
                                                        .on_hover_text("Nodes that do not belong to any group.");
                                                    navigator_select_members(
                                                        ui,
                                                        "Select",
                                                        "Select all ungrouped nodes (Shift adds to selection).",
                                                        &ungrouped,
                                                        selected_nodes,
                                                    );
                                                    if ui.add_enabled(access.edit_nodes, egui::Button::new(if any_enabled { "Disable" } else { "Enable" }).small())
                                                        .on_disabled_hover_text(super::windows::VIEW_ONLY_NETWORK)
                                                        .on_hover_text("Enable or disable all ungrouped nodes.")
                                                        .clicked()
                                                    {
                                                        group_action = Some(GroupPanelAction::SetEnabled(
                                                            ungrouped.clone(),
                                                            !any_enabled,
                                                        ));
                                                    }
                                                    if ui.add_enabled(access.edit_nodes, egui::Button::new(if any_visible { "Hide" } else { "Show" }).small())
                                                        .on_disabled_hover_text(super::windows::VIEW_ONLY_NETWORK)
                                                        .on_hover_text(if any_visible {
                                                            "Hide all ungrouped nodes on the map and exclude them from coverage."
                                                        } else {
                                                            "Show all ungrouped nodes on the map. Enabled radios can contribute to coverage."
                                                        })
                                                        .clicked()
                                                    {
                                                        group_action = Some(GroupPanelAction::SetHidden(
                                                            ungrouped.clone(),
                                                            any_visible,
                                                        ));
                                                    }
                                                });
                                            })
                                            .body(|ui| {
                                                navigator_group_rows(ui, ungrouped.len(), |ui, rows| {
                                                    for id in &ungrouped[rows] {
                                                    draw_navigator_node_row(
                                                        ui,
                                                        mesh,
                                                        shortname,
                                                        *id,
                                                        selected_nodes,
                                                        &mut center_request,
                                                        &mut navigator_menu,
                                                    );
                                                    }
                                                });
                                            });
                                        }
                                        let empty_rect = ui.available_rect_before_wrap();
                                        if !selected_nodes.is_empty() && empty_rect.height() > 0.0 {
                                            let empty_space = ui
                                                .interact(
                                                    empty_rect,
                                                    ui.id().with("node_list_grouped_empty_space"),
                                                    egui::Sense::click(),
                                                )
                                                .on_hover_text("Click to clear the node selection. Ctrl-click keeps the selection.");
                                            if empty_space.clicked() && !ui.input(|i| i.modifiers.ctrl) {
                                                selected_nodes.clear();
                                            }
                                        }
                                    });
                            } else {
                                navigator_rows(ui, ordered_slice.len(), |ui, visible_rows| {
                                    for id in &ordered_slice[visible_rows] {
                                        draw_navigator_node_row(
                                            ui,
                                            mesh,
                                            shortname,
                                            *id,
                                            selected_nodes,
                                            &mut center_request,
                                            &mut navigator_menu,
                                        );
                                    }

                                    // Clicking the empty space under the rows deselects
                                    // everything, matching the map's click-on-background
                                    // behavior. This only registers an interaction area when
                                    // there is something to deselect, and it never overlaps the
                                    // rows above it, so row clicks are unaffected.
                                    let empty_rect = ui.available_rect_before_wrap();
                                    if !selected_nodes.is_empty() && empty_rect.height() > 0.0 {
                                        let empty_space = ui.interact(
                                            empty_rect,
                                            ui.id().with("node_list_empty_space"),
                                            egui::Sense::click(),
                                        ).on_hover_text("Click to clear the node selection. Ctrl-click keeps the selection.");
                                        if empty_space.clicked() && !ui.input(|i| i.modifiers.ctrl) {
                                            selected_nodes.clear();
                                        }
                                    }
                                });
                            }
                    });
                    if let Some(pos) = center_request {
                        self.apply_map_view(super::map_3d::MapViewCommand::Center {
                            position: pos,
                            zoom: None,
                        });
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.strong(format!("{} selected", self.selection.selected_nodes.len()));
                        if ui
                            .add_enabled(
                                access.edit_nodes && !self.selection.selected_nodes.is_empty(),
                                egui::Button::new("Edit selected…"),
                            )
                            .on_hover_text(
                                "Edit one site or apply bulk changes to the selected sites.",
                            )
                            .on_disabled_hover_text(if access.edit_nodes {
                                "Select one or more sites to edit their settings."
                            } else {
                                super::windows::VIEW_ONLY_NETWORK
                            })
                            .clicked()
                        {
                            let ids: Vec<_> =
                                self.selection.selected_nodes.iter().copied().collect();
                            self.open_node_editor(&ids);
                        }
                    });
                    ui.vertical(|ui| {
                            // Indexing all owners lets selection changes use current IDs
                            // immediately, without copying/hashing the selection each frame.
                            let mut incident_rows = self.graph_display.node_rows.links.frame(
                                (!self.selection.selected_nodes.is_empty()).then(|| crate::app::node_list::IncidentKey::new(
                                    &self.mesh, &self.network_document, self.link_sort_mode, self.global_snr_threshold,
                                )), &self.mesh, ui.ctx(),
                            );
                            ui.strong("Details");
                            ui.separator();
                            egui::ScrollArea::vertical().id_salt("network_details").auto_shrink([false, false]).show(ui, |ui| {
                                let mut first = true;
                                let mut detail_nodes: Vec<crate::graph::models::NodeId> = Vec::new();
                                let mut seen_detail = std::collections::HashSet::new();
                                for &id in sorted_nodes.as_deref().map_or(&[][..], Vec::as_slice) {
                                    if self.selection.selected_nodes.contains(&id)
                                        && self.mesh.get_node(id).is_some()
                                        && seen_detail.insert(id)
                                    {
                                        detail_nodes.push(id);
                                    }
                                }
                                let mut extra_selected: Vec<(String, crate::graph::models::NodeId)> = self
                                    .selection.selected_nodes
                                    .iter()
                                    .copied()
                                    .filter(|id| !seen_detail.contains(id))
                                    .filter_map(|id| {
                                        self.mesh
                                            .get_node(id)
                                            .map(|node| (node.active_name().to_lowercase(), id))
                                    })
                                    .collect();
                                extra_selected.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                                detail_nodes.extend(extra_selected.into_iter().map(|(_, id)| id));

                                for id in detail_nodes {
                                    let Some(node) = self.mesh.get_node(id) else { continue; };
                                    if !first { ui.separator(); }
                                    first = false;
                                    let in_active_filter = match &self.groups.node_group_filter {
                                        NodeGroupFilter::All => true,
                                        NodeGroupFilter::Ungrouped => node.groups.is_empty(),
                                        NodeGroupFilter::Group(gid) => node.in_group(gid),
                                    };

                                    node_details_scope(ui, node.id, |ui| {
                                    ui.heading(node.active_name());
                                    if !in_active_filter {
                                        ui.small("(outside current group filter)");
                                    }
                                    ui.label(format!("Lat: {:.5}", node.lat));
                                    ui.label(format!("Lon: {:.5}", node.lon));
                                    if let Some(action) = detail_groups::show(ui, &self.mesh, node, access.edit_nodes) {
                                        detail_group_action = Some(action);
                                    }
                                    if !advanced {
                                        if node.node_type != crate::graph::models::NodeType::Marker
                                            && let Some(radio) = self.mesh.resolve_node(node.id)
                                        {
                                            ui.label(format!("TX Power: {:.1} dBm", radio.tx_power_dbm));
                                            ui.label(format!(
                                                "Antenna Height: {}",
                                                self.unit_system.height(radio.antenna_height_agl)
                                            ));
                                            ui.label(format!("Antenna Gain: {:.1} dBi", radio.antenna_gain_dbi));
                                        }
                                    } else {
                                        let eirp = self.mesh.resolve_node(node.id).map(|r| r.eirp()).unwrap_or(0.0);
                                        ui.label(format!("EIRP: {:.1} dBm", eirp));
                                        if !node.attributes.is_empty() {
                                            ui.add_space(2.0);
                                            let attrs_header = egui::CollapsingHeader::new(format!(
                                                "Custom Attributes ({})",
                                                node.attributes.len()
                                            ))
                                            .id_salt(("nav_details_attrs", node.id))
                                            .default_open(true)
                                            .show(ui, |ui| {
                                                for (name, value) in &node.attributes {
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.strong(format!("{name}:"));
                                                        if value.trim().is_empty() {
                                                            ui.weak("(empty)");
                                                        } else {
                                                            ui.label(value);
                                                        }
                                                    });
                                                }
                                            });
                                            attrs_header
                                                .header_response
                                                .on_hover_text("Custom site information saved with this node.");
                                        }

                                        if let Some(explanation) = self.link_run.ambient_noise_results.get(&node.id) {
                                            ui.add_space(2.0);
                                            let source_str = match explanation.noise_floor_source {
                                                crate::engine::ambient_noise::NoiseFloorSource::Modeled => "modeled",
                                                crate::engine::ambient_noise::NoiseFloorSource::MeasuredOverride => "measured",
                                                crate::engine::ambient_noise::NoiseFloorSource::ReceiverFallback => "baseline",
                                            };
                                            ui.horizontal(|ui| {
                                                ui.label("Noise Floor:");
                                                ui.strong(format!("{:.1} dBm ({})", explanation.effective_noise_floor_dbm, source_str));
                                            }).response.on_hover_text(
                                                "Effective receiver noise floor used for SNR and link calculations. \
                                                 A compatible measurement can replace the modeled receiver and environmental noise.",
                                            );

                                            if explanation.environmental_noise_penalty_db > 0.05 {
                                                let penalty_color = if explanation.environmental_noise_penalty_db > 6.0 {
                                                    egui::Color32::from_rgb(220, 80, 80)
                                                } else if explanation.environmental_noise_penalty_db > 2.0 {
                                                    egui::Color32::from_rgb(220, 160, 50)
                                                } else {
                                                    egui::Color32::from_rgb(180, 200, 80)
                                                };
                                                ui.horizontal(|ui| {
                                                    ui.label("Modeled Env Penalty:");
                                                    ui.colored_label(
                                                        penalty_color,
                                                        format!("+{:.1} dB", explanation.environmental_noise_penalty_db),
                                                    );
                                                }).response.on_hover_text(
                                                    "Modeled increase above the receiver baseline from environmental noise, shared-band traffic, and receiver desense. These are estimates; a compatible noise measurement can replace the modeled floor used by calculations.",
                                                );
                                            }

                                            let collapsing = ui.collapsing("Noise Breakdown", |ui| {
                                                ui.small(format!(
                                                    "Baseline: {:.1} dBm (NF {:.1} dB, NEB {:.0} kHz)",
                                                    explanation.receiver_reference_noise_floor_dbm,
                                                    explanation.receiver_noise_figure_db,
                                                    explanation.noise_equivalent_bandwidth_hz / 1000.0,
                                                ));
                                                if let Some(fam) = explanation.city_reference_fam_db {
                                                    let branch_name = match explanation.reference_branch {
                                                        Some(crate::engine::ambient_noise::ManMadeNoiseBranch::P372) => "P.372",
                                                        Some(crate::engine::ambient_noise::ManMadeNoiseBranch::HagnNtia) => "Hagn/NTIA",
                                                        None => "ref",
                                                    };
                                                    ui.small(format!("Frequency ref: +{:.2} dB Fam ({branch_name})", fam));
                                                }
                                                if let Some(site_idx) = explanation.man_made_noise_density_index {
                                                    ui.small(format!("Source density index: {:.4}", site_idx));
                                                }
                                                ui.small(format!(
                                                    "Local land-cover index: {:.4} (sample coverage {:.0}%)",
                                                    explanation.local_density.density_index,
                                                    explanation.landcover_noise_coverage_fraction * 100.0,
                                                ));
                                                if let Some(pop_density) = explanation.population_density_per_km2 {
                                                    ui.small(format!(
                                                        "Population: {} (idx {:.2}, blend {:.0}%)",
                                                        self.unit_system.density(pop_density),
                                                        explanation.population_noise_index.unwrap_or(0.0),
                                                        explanation.population_blend * 100.0,
                                                    ));
                                                } else {
                                                    ui.small("Population: unavailable");
                                                }
                                                if let Some(ref band) = explanation.shared_band {
                                                    if let Some(occupancy) = explanation.estimated_in_band_occupancy_dbm {
                                                        ui.small(format!(
                                                            "In-band traffic ({band}): {:.1} dBm (ref +{:.0} dB at full density)",
                                                            occupancy,
                                                            explanation.shared_band_occupancy_reference_db.unwrap_or(0.0),
                                                        ));
                                                    } else {
                                                        ui.small(format!("In-band traffic ({band}): not modeled"));
                                                    }
                                                    if explanation.adjacent_band_desense_db > 0.0 {
                                                        ui.small(format!(
                                                            "Adjacent-band desense: +{:.1} dB",
                                                            explanation.adjacent_band_desense_db,
                                                        ));
                                                    }
                                                }
                                                if let Some(ref meas) = explanation.selected_measurement {
                                                    ui.small(format!(
                                                        "Measurement: {:.1} dBm ({})",
                                                        meas.value_dbm, meas.equipment_configuration_id,
                                                    ));
                                                }
                                                for warning in &explanation.warnings {
                                                    ui.colored_label(egui::Color32::from_rgb(220, 160, 50), format!("⚠ {warning}"));
                                                }
                                            });
                                            collapsing.header_response.on_hover_text("Click to view full environmental noise and receiver baseline details.");
                                        }
                                    }

                                        ui.add_space(4.0);
                                        ui.horizontal(|ui| {
                                            ui.strong("Viable Links:");
                                            if ui.button("↕").on_hover_text(format!("Sort mode: {:?}", self.link_sort_mode)).clicked() {
                                                self.link_sort_mode = match self.link_sort_mode {
                                                    LinkSortMode::Snr => LinkSortMode::Distance,
                                                    LinkSortMode::Distance => LinkSortMode::Alphabetical,
                                                    LinkSortMode::Alphabetical => LinkSortMode::Snr,
                                                };
                                                incident_rows = self.graph_display.node_rows.links.frame(
                                                    Some(crate::app::node_list::IncidentKey::new(
                                                        &self.mesh, &self.network_document, self.link_sort_mode, self.global_snr_threshold,
                                                    )), &self.mesh, ui.ctx(),
                                                );
                                            }
                                        });

                                        if let Some(rows) = &incident_rows {
                                            let mut directions = HashSet::new();
                                            let mut display_links = rows.get(&node.id).map_or(&[][..], Vec::as_slice).iter().filter(|row| {
                                                let (source, target) = row.endpoints(node.id);
                                                !self.map_3d.active() || (self.mesh.directed_link(source, target)
                                                    .is_some_and(|link| link.snr_db.to_bits() == row.snr_db.to_bits())
                                                    && directions.insert((source, target)))
                                            }).peekable();
                                            if display_links.peek().is_none() {
                                                ui.label("None");
                                            } else {
                                                for dl in display_links {
                                                    let color = if dl.snr_db >= self.mesh.config.snr_color_good {
                                                        egui::Color32::from_rgb(50, 200, 50)
                                                    } else if dl.snr_db >= self.mesh.config.snr_color_fair {
                                                        egui::Color32::from_rgb(200, 200, 50)
                                                    } else if dl.snr_db >= self.mesh.config.snr_color_marginal {
                                                        egui::Color32::from_rgb(200, 100, 50)
                                                    } else {
                                                        egui::Color32::from_rgb(200, 50, 50)
                                                    };

                                                    let dir = if dl.incoming { "<-" } else { "->" };
                                                    let label = egui::RichText::new(format!("{:.1}dB: {} {}", dl.snr_db, dir, dl.peer_name)).color(color);
                                                    let row = ui.add(egui::Button::new(label).small().frame(true))
                                                        .on_hover_text("Open the terrain and RF profile for this direction.");
                                                    if row.clicked() {
                                                        detail_link_profile = Some(dl.endpoints(node.id));
                                                    }
                                                }
                                            }
                                        } else {
                                            ui.weak("Updating viable links…");
                                        }
                                        ui.add_space(8.0);
                                        });
                                }
                                if first {
                                    if sorted_nodes.is_none() && !self.selection.selected_nodes.is_empty() {
                                        ui.weak("Updating node list…");
                                    } else {
                                        ui.label("Select a site above to see its details and links.");
                                    }
                                }
                            });
                        });

                    if let Some(action) = group_action {
                        match action {
                            GroupPanelAction::SetEnabled(ids, enabled) => {
                                self.set_nodes_enabled(ui.ctx(), &ids, enabled);
                            }
                            GroupPanelAction::SetHidden(ids, hidden) => {
                                self.set_nodes_hidden(&ids, hidden);
                            }
                            GroupPanelAction::AddSelectedToGroup(gid) => {
                                let ids: Vec<_> =
                                    self.selection.selected_nodes.iter().copied().collect();
                                self.add_nodes_to_groups(&ids, &[gid]);
                            }
                        }
                    }
                    if let Some(request) = node_menu_request {
                        self.handle_node_menu_request(ui.ctx(), request);
                    }
                    if let Some((source, target)) = detail_link_profile {
                        self.request_link_profile(source, target);
                    }
                    if let Some(action) = detail_group_action {
                        match action {
                            detail_groups::Action::Select { group, append } => {
                                let ids = self.mesh.group_member_ids(&group);
                                if !append {
                                    self.selection.selected_nodes.clear();
                                }
                                self.selection.selected_nodes.extend(ids);
                            }
                            detail_groups::Action::Filter(group) => {
                                self.groups.node_group_filter = NodeGroupFilter::Group(group);
                            }
                            detail_groups::Action::Remove { node, group } => {
                                self.flush_open_node_edit();
                                self.remove_nodes_from_groups(&[node], &[group]);
                            }
                        }
                    }
                }
            },
        );
    }
}

#[cfg(test)]
mod navigator_tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn group_sections_keep_a_shared_site_in_each_group_once() {
        use crate::graph::models::NodeProfile;

        let mut mesh = MeshNetwork::new();
        for (id, groups) in [
            (1, &["north", "backbone", "north"][..]),
            (2, &["backbone"][..]),
            (3, &[][..]),
        ] {
            mesh.add_node(NodeProfile {
                id,
                groups: groups.iter().map(|&group| group.to_owned()).collect(),
                ..Default::default()
            });
        }

        let (groups, ungrouped) = navigator_group_members(&mesh, &[3, 2, 1]);
        assert_eq!(groups["north"], [1]);
        assert_eq!(groups["backbone"], [2, 1]);
        assert_eq!(ungrouped, [3]);
    }

    #[test]
    fn selecting_overlapping_groups_replaces_or_adds_unique_sites() {
        let ctx = egui::Context::default();
        let mut selected = HashSet::from([4]);
        let mut buttons = [egui::Pos2::ZERO; 2];
        let mut frame = |click: Option<(egui::Pos2, bool)>, modifiers| {
            let events = click.map_or_else(Vec::new, |(pos, pressed)| {
                click_events(pos, pressed, modifiers)
            });
            ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    for (index, members) in [[1, 2], [2, 3]].iter().enumerate() {
                        buttons[index] = navigator_select_members(
                            ui,
                            "Select",
                            "Select the group",
                            members,
                            &mut selected,
                        )
                        .rect
                        .center();
                    }
                },
            );
            (buttons, selected.clone())
        };
        let (positions, _) = frame(None, egui::Modifiers::NONE);
        for (group, modifiers, expected) in [
            (0, egui::Modifiers::NONE, &[1, 2][..]),
            (1, egui::Modifiers::SHIFT, &[1, 2, 3][..]),
            (1, egui::Modifiers::NONE, &[2, 3][..]),
        ] {
            frame(Some((positions[group], true)), modifiers);
            let (_, selection) = frame(Some((positions[group], false)), modifiers);
            assert_eq!(selection, expected.iter().copied().collect());
        }
    }

    #[test]
    fn either_group_row_can_select_or_deselect_the_shared_site() {
        use crate::graph::models::{NodeProfile, ShortnameSettings};

        let ctx = egui::Context::default();
        ctx.options_mut(|options| options.warn_on_id_clash = true);
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            shortname: Some("Shared site".into()),
            groups: vec!["north".into(), "backbone".into()],
            ..Default::default()
        });
        let mut selected = HashSet::new();
        let mut frame = |events| {
            let output = ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    for group in ["north", "backbone"] {
                        let id = ui.make_persistent_id(("nav_group_section", group));
                        egui::collapsing_header::CollapsingState::load_with_default_open(
                            ui.ctx(),
                            id,
                            true,
                        )
                        .show_header(ui, |ui| ui.strong(group))
                        .body(|ui| {
                            draw_navigator_node_row(
                                ui,
                                &mesh,
                                &ShortnameSettings::default(),
                                1,
                                &mut selected,
                                &mut None,
                                &mut NavigatorNodeMenu {
                                    request: &mut None,
                                    access: super::super::windows::NodeMenuAccess {
                                        edit_nodes: true,
                                        edit_catalog: true,
                                    },
                                },
                            );
                        });
                    }
                },
            );
            (output, selected.clone())
        };
        let (output, _) = frame(Vec::new());
        let positions: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == "Shared site" => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                _ => None,
            })
            .collect();
        assert_eq!(positions.len(), 2, "the site appears under both groups");

        for (index, modifiers, expected) in [
            (0, egui::Modifiers::NONE, HashSet::from([1])),
            (1, egui::Modifiers::CTRL, HashSet::new()),
            (1, egui::Modifiers::NONE, HashSet::from([1])),
            (0, egui::Modifiers::CTRL, HashSet::new()),
        ] {
            frame(click_events(positions[index], true, modifiers));
            let (_, selection) = frame(click_events(positions[index], false, modifiers));
            assert_eq!(selection, expected);
        }
    }

    fn click_events(
        pos: egui::Pos2,
        pressed: bool,
        modifiers: egui::Modifiers,
    ) -> Vec<egui::Event> {
        vec![
            egui::Event::ModifiersChanged(modifiers),
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers,
            },
        ]
    }

    #[test]
    fn selected_node_details_keep_independent_noise_headers_when_reordered() {
        let ctx = egui::Context::default();
        ctx.options_mut(|options| options.warn_on_id_clash = true);
        let render = |nodes: &[crate::graph::models::NodeId]| {
            let mut ids = Vec::new();
            let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
                for &node in nodes {
                    node_details_scope(ui, node, |ui| {
                        ui.heading("Same site caption");
                        let response = ui.collapsing("Noise Breakdown", |ui| {
                            ui.label("Receiver baseline and environmental noise");
                        });
                        ids.push((node, response.header_response.id));
                    });
                }
            });
            fn contains_clash(shape: &egui::epaint::Shape) -> bool {
                match shape {
                    egui::epaint::Shape::Vec(shapes) => shapes.iter().any(contains_clash),
                    egui::epaint::Shape::Text(text) => {
                        text.galley.text().contains("use of widget ID")
                    }
                    _ => false,
                }
            }
            assert!(
                !output
                    .shapes
                    .iter()
                    .any(|shape| contains_clash(&shape.shape)),
                "repeated noise headers must not paint egui ID-collision errors"
            );
            ids
        };
        let initial = render(&[10, 20, 30]);
        assert_eq!(
            initial
                .iter()
                .map(|(_, id)| *id)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            3
        );
        let mut state = egui::collapsing_header::CollapsingState::load(&ctx, initial[1].1).unwrap();
        state.set_open(true);
        state.store(&ctx);
        let reordered = render(&[30, 20, 10]);
        for &(node, id) in &initial {
            assert_eq!(
                reordered
                    .iter()
                    .find(|(other, _)| *other == node)
                    .unwrap()
                    .1,
                id
            );
            assert_eq!(
                egui::collapsing_header::CollapsingState::load(&ctx, id)
                    .unwrap()
                    .is_open(),
                node == 20
            );
        }
        let remaining = render(&[30, 20]);
        assert_eq!(remaining[1].1, initial[1].1);
        assert!(
            egui::collapsing_header::CollapsingState::load(&ctx, remaining[1].1)
                .unwrap()
                .is_open()
        );
    }

    #[test]
    fn a_large_navigator_only_formats_visible_rows() {
        let context = egui::Context::default();
        let mut formatted = 0;
        context.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400., 600.),
                )),
                ..Default::default()
            },
            |ui| {
                navigator_rows(ui, 10_000, |ui, rows| {
                    for index in rows {
                        formatted += 1;
                        ui.selectable_label(false, format!("Site {index}"))
                            .on_hover_text("Site");
                    }
                });
            },
        );
        assert!(
            formatted < 50,
            "formatted {formatted} rows for a small viewport"
        );
    }

    #[test]
    fn grouped_navigator_skips_rows_and_sections_outside_the_viewport() {
        let ctx = egui::Context::default();
        let mut formatted = 0;
        ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400., 600.),
                )),
                ..Default::default()
            },
            |ui| {
                egui::ScrollArea::vertical()
                    .max_height(220.)
                    .show(ui, |ui| {
                        navigator_group_rows(ui, 10_000, |ui, rows| {
                            for index in rows {
                                formatted += 1;
                                let _ = ui.selectable_label(false, format!("Site {index}"));
                            }
                        });
                        navigator_group_rows(ui, 5_000, |_, _| {
                            panic!("second group is outside the viewport")
                        });
                    });
            },
        );
        assert!(
            (1..50).contains(&formatted),
            "formatted {formatted} rows for a small viewport"
        );
    }
    #[test]
    fn review_regression_long_multiline_names_keep_one_row_height() {
        let ctx = egui::Context::default();
        ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(120., 200.),
                )),
                ..Default::default()
            },
            |ui| {
                let row_height = ui
                    .text_style_height(&egui::TextStyle::Button)
                    .max(ui.spacing().interact_size.y);
                let response = navigator_label(
                    ui,
                    false,
                    "A very long node name that should never wrap\nsecond line".into(),
                );
                assert!(
                    response.rect.height() <= row_height,
                    "{} > {row_height}",
                    response.rect.height()
                );
            },
        );
    }
}
