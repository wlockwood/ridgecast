use crate::graph::{
    models::{NodeId, NodeProfile},
    routing::MeshNetwork,
};
use eframe::egui::{self, AtomExt as _};
use std::collections::HashSet;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action {
    Select { group: String, append: bool },
    Filter(String),
    Remove { node: NodeId, group: String },
}

pub(super) fn show(
    ui: &mut egui::Ui,
    mesh: &MeshNetwork,
    node: &NodeProfile,
    edit_nodes: bool,
) -> Option<Action> {
    if node.groups.is_empty() {
        return None;
    }

    let mut action = None;
    let mut seen = HashSet::new();
    ui.horizontal_wrapped(|ui| {
        ui.label("Groups:");
        for id in &node.groups {
            if !seen.insert(id) {
                continue;
            }
            let Some(group) = mesh.get_group(id) else {
                ui.weak(id);
                continue;
            };
            let name = group.name.as_str();
            ui.push_id(("group", id), |ui| {
                let mut label = egui::Atoms::new(());
                if let Some([r, g, b, a]) = group.color {
                    label.push_right(
                        egui::RichText::new("●")
                            .size(10.0)
                            .color(egui::Color32::from_rgba_unmultiplied(r, g, b, a)),
                    );
                }
                label.push_right(name.atom_shrink(true));
                ui.add(egui::Button::new(label).small().frame(false).truncate())
                    .on_hover_text(format!("{name}\nRight-click for group actions."))
                    .context_menu(|ui| {
                        if ui
                            .button("Select Group")
                            .on_hover_text("Select every node in this group. Hold Shift to add them to the current selection.")
                            .clicked()
                        {
                            action = Some(Action::Select {
                                group: id.clone(),
                                append: ui.input(|input| input.modifiers.shift),
                            });
                            ui.close();
                        }
                        if ui
                            .button("Filter to Group")
                            .on_hover_text("Show this group's members in the Network list and keep the current selection.")
                            .clicked()
                        {
                            action = Some(Action::Filter(id.clone()));
                            ui.close();
                        }
                        ui.separator();
                        if ui
                            .add_enabled(edit_nodes, egui::Button::new("Remove This Node from Group"))
                            .on_disabled_hover_text(crate::app::ui::windows::VIEW_ONLY_NETWORK)
                            .on_hover_text("Remove this site's membership in this group. You can undo the change.")
                            .clicked()
                        {
                            action = Some(Action::Remove {
                                node: node.id,
                                group: id.clone(),
                            });
                            ui.close();
                        }
                    });
            });
        }
    });
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::test_frame::RunTestFrame, graph::models::NodeGroup};

    #[test]
    fn right_click_targets_the_requested_membership() {
        let ctx = egui::Context::default();
        let mut mesh = MeshNetwork::default();
        for (id, name) in [("alpha", "Alpha Library"), ("bravo", "Bravo College")] {
            mesh.add_group(NodeGroup {
                id: id.to_owned(),
                name: name.to_owned(),
                color: Some([59, 130, 246, 255]),
            });
        }
        let node = NodeProfile {
            id: 17,
            groups: ["alpha".to_owned(), "bravo".to_owned()].into(),
            ..Default::default()
        };
        let frame = |events: Vec<_>, modifiers| {
            let mut action = None;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    events: std::iter::once(egui::Event::ModifiersChanged(modifiers))
                        .chain(events)
                        .collect(),
                    ..Default::default()
                },
                |ui| action = show(ui, &mesh, &node, true),
            );
            (output, action)
        };
        let click = |pos, button, modifiers| {
            frame(
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button,
                        pressed: true,
                        modifiers,
                    },
                ],
                modifiers,
            );
            frame(
                vec![egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: false,
                    modifiers,
                }],
                modifiers,
            )
        };
        for (name, command, modifiers, expected) in [
            (
                "Bravo College",
                "Select Group",
                egui::Modifiers::SHIFT,
                Action::Select {
                    group: "bravo".into(),
                    append: true,
                },
            ),
            (
                "Alpha Library",
                "Filter to Group",
                egui::Modifiers::NONE,
                Action::Filter("alpha".into()),
            ),
            (
                "Bravo College",
                "Remove This Node from Group",
                egui::Modifiers::NONE,
                Action::Remove {
                    node: 17,
                    group: "bravo".into(),
                },
            ),
        ] {
            let (output, _) = frame(Vec::new(), egui::Modifiers::NONE);
            let group = text_center(&output, name);
            let (_, action) = click(group, egui::PointerButton::Secondary, egui::Modifiers::NONE);
            assert_eq!(action, None, "opening a group menu performs no action");
            // Allow the popup to establish its final layout before clicking a command.
            let (output, _) = frame(Vec::new(), egui::Modifiers::NONE);
            let (_, action) = click(
                text_center(&output, command),
                egui::PointerButton::Primary,
                modifiers,
            );
            assert_eq!(action, Some(expected));
        }
    }

    fn text_center(output: &egui::FullOutput, label: &str) -> egui::Pos2 {
        output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    let center = text.pos + text.galley.size() * 0.5;
                    shape.clip_rect.contains(center).then_some(center)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing visible control {label}"))
    }
}
