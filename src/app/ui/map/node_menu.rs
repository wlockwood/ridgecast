//! Both map views use this menu and dispatch the same actions after painting.
use super::{PointDetailsEnv, packet_menu, show_details_at_point_submenu};
use crate::app::packet_delivery::{EndpointMode, PacketDeliveryScope, PacketMapInteraction};
use crate::app::ui::{
    self,
    map_3d::{MapDimension, MapViewCommand},
    windows::{self, NodeMenuAccess, NodeMenuRequest},
};
use crate::app::{InterfaceLevel, RidgeCastApp, UiSurface};
use crate::graph::{
    models::{NodeId, NodeType},
    routing::MeshNetwork,
};
use egui::{Context, Ui};
use std::collections::HashSet;
use walkers::Position;

pub(in crate::app::ui) fn retarget(selected: &mut HashSet<NodeId>, id: NodeId) {
    if !selected.contains(&id) {
        selected.clear();
        selected.insert(id);
    }
}

pub(super) struct Menu<'a> {
    pub mesh: &'a MeshNetwork,
    pub selected: &'a HashSet<NodeId>,
    pub access: NodeMenuAccess,
    pub neighbor: Option<NodeId>,
    pub pinned: bool,
    pub route_blocker: Option<&'static str>,
    pub path_start: Option<NodeId>,
}

pub(super) enum Action {
    Node(NodeMenuRequest),
    Neighbors(Option<NodeId>),
    ClearPaths,
    Routes,
    Repeater,
    Traffic(NodeId),
    Packet(packet_menu::Action, Option<NodeId>, Position),
    PathStart(Option<NodeId>),
    Inspect(NodeId, NodeId),
    Move(NodeId, Position),
}

impl Menu<'_> {
    pub(super) fn show(
        &self,
        ui: &mut Ui,
        id: NodeId,
        hover: &mut Option<packet_menu::Hover>,
        details: impl FnOnce(&mut Ui, f64, f64),
    ) -> Option<Action> {
        let node = self.mesh.get_node(id)?;
        let point = Position::new(ui::normalize_lon(node.lon), node.lat);
        let mut ids = if self.selected.contains(&id) {
            self.selected.iter().copied().collect::<Vec<_>>()
        } else {
            vec![id]
        };
        ids.sort_unstable();
        let radio = node.node_type != NodeType::Marker;
        let mut sections = ui::MenuSections::default();
        sections.begin(ui);
        windows::node_context_menu_header(ui, self.mesh, &ids, self.access);
        if let Some(request) =
            windows::node_context_menu_edit_items(ui, self.mesh, &ids, self.access)
        {
            return Some(Action::Node(request));
        }
        if ids.len() == 1
            && self.access.edit_nodes
            && ui
                .button("Move Site in 2D")
                .on_hover_text("Center this site in 2D. Hold Shift and drag it to move it.")
                .clicked()
        {
            ui.close();
            return Some(Action::Move(id, point));
        }

        let advanced = ui::interface_level::shows(InterfaceLevel::Advanced);
        if radio || self.path_start.is_some() || advanced {
            sections.begin(ui);
        }
        if radio {
            if let Some(source) = self.path_start.filter(|&source| {
                source != id
                    && self
                        .mesh
                        .get_node(source)
                        .is_some_and(|n| !n.hidden && n.node_type != NodeType::Marker)
            }) && ui
                .button("Inspect Path to This Site")
                .on_hover_text(
                    "Evaluate the directed path from the starting radio and open its profile.",
                )
                .clicked()
            {
                ui.close();
                return Some(Action::Inspect(source, id));
            }
            if ui.button("Start Path Here")
                .on_hover_text("Use this radio as the transmitter. Then right-click another radio to evaluate that directed path.").clicked()
            {
                ui.close();
                return Some(Action::PathStart(Some(id)));
            }
        }
        if self.path_start.is_some()
            && ui
                .button("Cancel Path Start")
                .on_hover_text("Clear the starting radio for the next path inspection.")
                .clicked()
        {
            ui.close();
            return Some(Action::PathStart(None));
        }
        if advanced {
            if radio && self.neighbor != Some(id) && ui.button("Show Neighbors")
                .on_hover_text("Temporarily hide every node without a viable link to this node in either direction.").clicked() {
                ui.close();
                return Some(Action::Neighbors(Some(id)));
            }
            if self.neighbor.is_some()
                && ui
                    .button("Show All Nodes")
                    .on_hover_text(
                        "Clear the temporary neighbor filter and restore every visible node.",
                    )
                    .clicked()
            {
                ui.close();
                return Some(Action::Neighbors(None));
            }
            if ids.len() == 2 {
                if let Some(request) = windows::node_context_menu_independent_paths_item(ui, &ids) {
                    return Some(Action::Node(request));
                }
                if ui.add_enabled(self.route_blocker.is_none(), egui::Button::new("Find Best 5 Routes"))
                    .on_hover_text("Open route search for the two selected nodes and choose fewer links or higher reliability.")
                    .on_disabled_hover_text(self.route_blocker.unwrap_or_default()).clicked() {
                    ui.close();
                    return Some(Action::Routes);
                }
                if ui.button("Propose Repeater Chain")
                    .on_hover_text("Search a bounded corridor for allowed repeater sites with modeled radio hops, then preview before adding nodes.").clicked() {
                    ui.close();
                    return Some(Action::Repeater);
                }
            }
            if self.pinned
                && ui
                    .button("Clear Independent Paths")
                    .on_hover_text("Stop drawing the pinned independent paths.")
                    .clicked()
            {
                ui.close();
                return Some(Action::ClearPaths);
            }
            let endpoint = (radio && node.enabled).then_some(id);
            if let Some(action) = packet_menu::show(ui, endpoint.is_some(), hover) {
                return Some(Action::Packet(action, endpoint, point));
            }
            if let Some(sender) = endpoint
                && ui::interface_level::shows(InterfaceLevel::Experimental)
                && ui
                    .button("Simulate Traffic from Here…")
                    .on_hover_text("Choose a recipient and send simulated messages from this radio on the 2D map.")
                    .clicked()
            {
                ui.close();
                return Some(Action::Traffic(sender));
            }
        }
        sections.begin(ui);
        details(ui, point.y(), point.x());
        ui::copy_coordinates_menu_item(ui, point);
        ui::google_maps_menu_item(ui, point);
        sections.begin(ui);
        windows::node_context_menu_delete_item(ui, &ids, self.access).map(Action::Node)
    }
}

impl RidgeCastApp {
    pub(super) fn apply_map_node_action(&mut self, ctx: &Context, action: Action) {
        match action {
            Action::Node(NodeMenuRequest::Duplicate(id)) => {
                if let Some(node) = self.mesh.get_node(id).cloned() {
                    let size = self
                        .map_viewport_size
                        .unwrap_or_else(|| ctx.viewport_rect().size());
                    let projector = walkers::Projector::new(
                        egui::Rect::from_min_size(egui::Pos2::ZERO, size),
                        &self.map_manager.memory,
                        crate::app::default_map_center(),
                    );
                    let at = projector.project(Position::new(node.lon, node.lat));
                    let offset = self.map_3d.screen_right(size.x * 0.1);
                    let position = projector.unproject(at + offset);
                    self.duplicate_node(ctx, &node, position.y(), ui::normalize_lon(position.x()));
                }
            }
            Action::Node(request) => {
                if matches!(request, NodeMenuRequest::ShowIndependentPaths(..)) {
                    self.set_map_dimension(MapDimension::TwoD, ctx);
                }
                self.handle_node_menu_request(ctx, request);
            }
            Action::Neighbors(id) => self.neighbor_filter = id,
            Action::ClearPaths => self.graph_display.independent_paths.unpin(),
            Action::Routes => self.open_best_paths_dialog(),
            Action::Repeater => {
                self.set_map_dimension(MapDimension::TwoD, ctx);
                self.open_repeater_path();
            }
            Action::Traffic(sender) => self.packet_delivery.open_traffic(Some(sender), &self.mesh),
            Action::Packet(action, node, point) => {
                self.open_packet_delivery_window();
                let state = &mut self.packet_delivery;
                match (action, node) {
                    (packet_menu::Action::Origin, Some(id)) => state.set_origin_node(id),
                    (packet_menu::Action::Origin, None) => {
                        state.set_origin_point(point.y(), point.x())
                    }
                    (packet_menu::Action::Target, endpoint) => {
                        state.scope = PacketDeliveryScope::SingleTargetPoint;
                        if let Some(id) = endpoint {
                            state.target_mode = EndpointMode::ExistingNode;
                            state.target_node_id = Some(id);
                        } else {
                            state.set_target_point(point.y(), point.x());
                        }
                    }
                    (packet_menu::Action::CircleCenter, _) => {
                        state.scope = PacketDeliveryScope::TargetCircle;
                        state.set_circle_center(point.y(), point.x());
                    }
                }
                state.map_interaction = PacketMapInteraction::None;
            }
            Action::PathStart(source) => self.map_3d.path_start = source,
            Action::Inspect(source, target) => {
                crate::app::actions::select_link_profile(
                    &mut self.link_inspection.evaluate_link,
                    source,
                    target,
                );
                self.map_3d.path_start = None;
            }
            Action::Move(id, position) => {
                retarget(&mut self.selection.selected_nodes, id);
                self.set_map_dimension(MapDimension::TwoD, ctx);
                self.apply_map_view(MapViewCommand::Center {
                    position,
                    zoom: None,
                });
            }
        }
        ctx.request_repaint();
    }

    pub(in crate::app::ui) fn show_scene_node_popup(&mut self, popup: egui::Popup<'_>, id: NodeId) {
        let mut hover = None;
        let mut check = None;
        let menu = popup.show(|ui| {
            let menu = Menu {
                mesh: &self.mesh,
                selected: &self.selection.selected_nodes,
                access: NodeMenuAccess {
                    edit_nodes: self.can_edit_shared_nodes(),
                    edit_catalog: self.can_edit_shared_catalog(),
                },
                neighbor: self.neighbor_filter,
                pinned: self.graph_display.independent_paths.pinned().is_some(),
                route_blocker: self.analysis_link_graph_blocker(),
                path_start: self.map_3d.path_start,
            };
            let missing_terrain_help =
                ui::coverage_terrain::missing_cell_help(self.surface_level(UiSurface::MenuBar));
            self.map_terrain_queries.bind(&self.terrain_manager);
            menu.show(ui, id, &mut hover, |ui, lat, lon| {
                let (coverage_cache, ordinal) = self.map_3d.coverage.node_coverage(lat, lon);
                show_details_at_point_submenu(
                    ui,
                    lat,
                    lon,
                    &mut PointDetailsEnv {
                        advanced: ui::interface_level::shows(InterfaceLevel::Advanced),
                        unit_system: self.unit_system,
                        terrain_manager: &self.terrain_manager,
                        terrain_queries: &mut self.map_terrain_queries,
                        land_cover_manager: &self.land_cover_manager,
                        propagation_settings: &self.radio_settings.propagation_settings,
                        land_cover_config: &self.land_cover_config,
                        coverage_target: crate::app::coverage_hover::Lookup::Ready(ordinal),
                        coverage_cache,
                        packet_overlay_active: false,
                        height_study_show_impact: false,
                        packet_delivery_last_result: None,
                        missing_terrain_help,
                        point_data_check_request: &mut check,
                    },
                );
            })
        });
        if let Some(menu) = menu {
            if !menu.response.should_close()
                && let Some(hover) = hover
            {
                hover.show(menu.response.rect);
            }
            if let Some(action) = menu.inner {
                self.apply_map_node_action(&menu.response.ctx, action);
            }
        }
        if let Some(point) = check {
            self.downloads.point_data_check.inspect(point);
            self.downloads.show_downloads_dialog = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;
    use crate::graph::models::NodeProfile;

    #[test]
    fn context_click_keeps_a_batch_or_switches_to_the_clicked_node() {
        let mut selected = HashSet::from([8, 2]);
        retarget(&mut selected, 8);
        assert_eq!(selected, HashSet::from([2, 8]));
        retarget(&mut selected, 9);
        assert_eq!(selected, HashSet::from([9]));
    }

    #[test]
    fn map_menu_obeys_interface_level_selection_and_node_type() {
        let mut mesh = MeshNetwork::new();
        for id in 1..=3 {
            let mut node = NodeProfile {
                id,
                ..Default::default()
            };
            if id == 3 {
                node.node_type = NodeType::Marker;
            }
            mesh.add_node(node);
        }
        let labels = |id, level, selected: HashSet<NodeId>, edit| {
            let menu = Menu {
                mesh: &mesh,
                selected: &selected,
                access: NodeMenuAccess {
                    edit_nodes: edit,
                    edit_catalog: edit,
                },
                neighbor: None,
                pinned: false,
                route_blocker: None,
                path_start: Some(1),
            };
            let output = Context::default().run_test_frame(egui::RawInput::default(), |ui| {
                ui::interface_level::with_level(level, || {
                    menu.show(ui, id, &mut None, |_, _, _| {});
                });
            });
            output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect::<HashSet<_>>()
        };
        let batch = labels(2, InterfaceLevel::Advanced, HashSet::from([1, 2]), true);
        for action in [
            "Edit 2 Nodes…",
            "Show Independent Paths",
            "Find Best 5 Routes",
            "Propose Repeater Chain",
            "Inspect Path to This Site",
            "Delete 2 Nodes",
        ] {
            assert!(batch.contains(action), "missing {action} in {batch:?}");
        }
        assert!(!batch.contains("Duplicate"));
        let basic = labels(2, InterfaceLevel::Basic, HashSet::from([2]), true);
        assert!(basic.contains("Duplicate") && basic.contains("Start Path Here"));
        assert!(!basic.contains("Packet Delivery") && !basic.contains("Show Neighbors"));
        let marker = labels(3, InterfaceLevel::Advanced, HashSet::from([3]), false);
        assert!(marker.contains("View-only network") && marker.contains("Packet Delivery"));
        assert!(!marker.contains("Show Neighbors") && !marker.contains("Start Path Here"));
        assert!(!marker.contains("Move Site in 2D"));
    }
}
