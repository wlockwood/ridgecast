//! Shared menu and keyboard command policy.

use crate::graph::{models::NodeId, routing::MeshNetwork};
use eframe::egui;
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuCommand {
    New,
    Open,
    Save,
    SaveAs,
    Undo,
    Redo,
    Search,
    SelectAll,
    SelectWithinView,
    Delete,
}

impl MenuCommand {
    /// The display shortcut for menus. Keep in sync with the table in `take_shortcut`.
    /// Redo is Cmd+Shift+Z on macOS and Ctrl+Y elsewhere (both are accepted when consuming).
    pub(crate) fn shortcut(self) -> egui::KeyboardShortcut {
        use egui::{Key, Modifiers};
        let (key, shift) = match self {
            Self::New => (Key::N, false),
            Self::Open => (Key::O, false),
            Self::Save => (Key::S, false),
            Self::SaveAs => (Key::S, true),
            Self::Undo => (Key::Z, false),
            Self::Redo if cfg!(target_os = "macos") => (Key::Z, true),
            Self::Redo => (Key::Y, false),
            Self::Search => (Key::F, false),
            Self::SelectAll => (Key::A, false),
            Self::SelectWithinView => (Key::A, true),
            Self::Delete => return egui::KeyboardShortcut::new(Modifiers::NONE, Key::Delete),
        };
        egui::KeyboardShortcut::new(
            if shift {
                Modifiers::COMMAND | Modifiers::SHIFT
            } else {
                Modifiers::COMMAND
            },
            key,
        )
    }
}

/// Consumes and returns the command whose shortcut was pressed this frame.
///
/// Editing keys belong to the focused text control; document commands remain available.
/// Shifted variants come before their plain forms so Cmd+Shift+S isn't taken as Save.
pub(crate) fn take_shortcut(input: &mut egui::InputState, text_focus: bool) -> Option<MenuCommand> {
    use egui::{Key, KeyboardShortcut, Modifiers};
    let command = Modifiers::COMMAND;
    let shortcuts = [
        (
            command | Modifiers::SHIFT,
            Key::S,
            MenuCommand::SaveAs,
            false,
        ),
        (command, Key::S, MenuCommand::Save, false),
        (command, Key::N, MenuCommand::New, false),
        (command, Key::O, MenuCommand::Open, false),
        (command, Key::F, MenuCommand::Search, false),
        (command | Modifiers::SHIFT, Key::Z, MenuCommand::Redo, true),
        (command, Key::Z, MenuCommand::Undo, true),
        (command, Key::Y, MenuCommand::Redo, true),
        (
            command | Modifiers::SHIFT,
            Key::A,
            MenuCommand::SelectWithinView,
            true,
        ),
        (command, Key::A, MenuCommand::SelectAll, true),
        (Modifiers::NONE, Key::Delete, MenuCommand::Delete, true),
    ];
    shortcuts
        .into_iter()
        .find_map(|(modifiers, key, action, editing)| {
            if !(editing && text_focus)
                && input.consume_shortcut(&KeyboardShortcut::new(modifiers, key))
            {
                Some(action)
            } else {
                None
            }
        })
}

/// A delete awaiting confirmation. Targets are captured up front so later selection changes
/// don't alter what gets deleted.
#[derive(Clone, Debug)]
pub(crate) struct PendingNodeDeletion {
    pub(crate) ids: Vec<NodeId>,
    epoch: u64,
}

impl PendingNodeDeletion {
    pub(crate) fn new(epoch: u64, ids: &[NodeId]) -> Self {
        Self {
            ids: ids.to_vec(),
            epoch,
        }
    }

    /// The ids to delete, or `None` if the document was replaced (epoch changed) since the request.
    pub(crate) fn targets(&self, epoch: u64) -> Option<&[NodeId]> {
        (self.epoch == epoch).then_some(self.ids.as_slice())
    }
}

/// Ids of nodes not hidden and inside `bounds` as `(min_lon, min_lat, max_lon, max_lat)`
/// (degrees, inclusive); `None` means no bounds. Disabled nodes are included.
pub(crate) fn visible_node_selection(
    mesh: &MeshNetwork,
    bounds: Option<(f64, f64, f64, f64)>,
) -> HashSet<NodeId> {
    mesh.nodes()
        .filter(|node| {
            !node.hidden
                && bounds.is_none_or(|(min_lon, min_lat, max_lon, max_lat)| {
                    node.lat >= min_lat
                        && node.lat <= max_lat
                        && node.lon >= min_lon
                        && node.lon <= max_lon
                })
        })
        .map(|node| node.id)
        .collect()
}

#[cfg(test)]
mod menu_regression_tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;
    use eframe::egui;

    fn command(
        key: egui::Key,
        modifiers: egui::Modifiers,
        text_focus: bool,
    ) -> (Option<MenuCommand>, bool) {
        let ctx = egui::Context::default();
        let mut result = None;
        let mut key_remains = false;
        let _ = ctx.run_test_frame(
            egui::RawInput {
                events: vec![
                    egui::Event::ModifiersChanged(modifiers),
                    egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                result = ui.input_mut(|input| take_shortcut(input, text_focus));
                key_remains = ui.input(|input| input.key_pressed(key));
            },
        );
        (result, key_remains)
    }

    #[test]
    fn menu_regression_editing_keys_remain_with_text_fields() {
        for (key, modifiers) in [
            (egui::Key::Delete, egui::Modifiers::NONE),
            (egui::Key::Z, egui::Modifiers::COMMAND),
            (egui::Key::Y, egui::Modifiers::COMMAND),
            (egui::Key::A, egui::Modifiers::COMMAND),
        ] {
            assert_eq!(command(key, modifiers, true), (None, true));
        }
    }

    #[test]
    fn menu_regression_shift_z_is_redo_and_plain_z_is_undo() {
        assert_eq!(
            command(
                egui::Key::Z,
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                false
            )
            .0,
            Some(MenuCommand::Redo)
        );
        assert_eq!(
            command(egui::Key::Z, egui::Modifiers::COMMAND, false).0,
            Some(MenuCommand::Undo)
        );
    }

    #[test]
    fn menu_regression_search_and_file_shortcuts_work_from_text_fields() {
        assert_eq!(
            command(egui::Key::F, egui::Modifiers::COMMAND, true).0,
            Some(MenuCommand::Search)
        );
        assert_eq!(
            command(
                egui::Key::S,
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                true
            )
            .0,
            Some(MenuCommand::SaveAs)
        );
        assert_eq!(
            command(egui::Key::S, egui::Modifiers::COMMAND, true).0,
            Some(MenuCommand::Save)
        );
    }

    #[test]
    fn menu_regression_deletion_targets_survive_selection_changes() {
        let pending = PendingNodeDeletion::new(7, &[1, 2]);
        let unrelated_selection = [3, 4, 5];
        assert_eq!(pending.targets(7), Some(&[1, 2][..]));
        assert_ne!(pending.targets(7), Some(&unrelated_selection[..]));
        assert!(pending.targets(8).is_none());
    }

    #[test]
    fn menu_regression_visible_selection_excludes_hidden_but_keeps_disabled() {
        use crate::graph::{models::NodeProfile, routing::MeshNetwork};
        let mut mesh = MeshNetwork::new();
        for (id, lon, hidden, enabled) in [
            (1, 0.0, false, true),
            (2, 1.0, true, true),
            (3, 2.0, false, false),
            (4, 8.0, false, true),
        ] {
            mesh.add_node(NodeProfile {
                id,
                lat: 0.0,
                lon,
                hidden,
                enabled,
                ..Default::default()
            });
        }
        let all = visible_node_selection(&mesh, None);
        assert_eq!(all, [1, 3, 4].into_iter().collect());
        let in_view = visible_node_selection(&mesh, Some((-1.0, -1.0, 3.0, 1.0)));
        assert_eq!(in_view, [1, 3].into_iter().collect());
    }
}
