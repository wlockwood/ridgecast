use crate::app::RidgeCastApp;
use eframe::egui;

impl RidgeCastApp {
    /// Renders the nonmodal Node Editor Companion Guide alongside the active node editor.
    pub(crate) fn show_node_guide(&mut self, ctx: &egui::Context, parent_rect: Option<egui::Rect>) {
        let node_editor_open =
            self.node_edit.editing_node.is_some() || self.node_edit.bulk_editing_nodes.is_some();
        self.guides
            .node_guide
            .sync(node_editor_open, self.guides.node_guide_auto_show);
        let bulk = self.node_edit.bulk_editing_nodes.is_some();
        let surface = if bulk {
            crate::app::UiSurface::BulkNodeEditor
        } else {
            crate::app::UiSurface::NodeEditor
        };
        let guide =
            crate::app::ui::companion_guide::node_editor_guide(self.surface_level(surface), bulk);
        let guide_response = self.guides.node_guide.show(
            ctx,
            parent_rect,
            guide,
            &mut self.guides.node_guide_auto_show,
        );
        if guide_response.auto_show_changed {
            self.save_map_settings();
        }
        if let Some(route) = guide_response.documentation_route {
            crate::app::file_commands::spawn_open_documentation(route);
        }
    }
}
