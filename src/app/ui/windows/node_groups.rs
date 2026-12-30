use egui::{AtomExt as _, Ui};

use crate::graph::models::{NodeGroup, NodeProfile};

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Collapsed,
    Members,
    All,
}

#[derive(Default)]
pub(crate) struct EditorState {
    view: Option<View>,
    filter: String,
}

impl EditorState {
    pub(super) fn show_header(&mut self, ui: &mut Ui, has_memberships: bool) -> bool {
        let view = self.view.get_or_insert(if has_memberships {
            View::Members
        } else {
            View::Collapsed
        });
        if *view == View::Members && !has_memberships {
            *view = View::All;
        }
        let (indicator, description) = match *view {
            View::Collapsed => ("●○○", "Collapsed"),
            View::Members => ("○●○", "Member groups"),
            View::All => ("○○●", "All groups"),
        };
        let (next, tooltip) = match *view {
            View::Collapsed if has_memberships => {
                (View::Members, "Show only groups this node belongs to.")
            }
            View::Collapsed | View::Members => (View::All, "Show all node groups."),
            View::All => (View::Collapsed, "Collapse the Node Groups section."),
        };

        let mut label = egui::Atoms::new((indicator, egui::RichText::new("Node Groups").heading()));
        label.push_right(egui::RichText::new(description).weak());
        if ui
            .add(egui::Button::new(label).frame(true))
            .on_hover_text(tooltip)
            .clicked()
        {
            *view = next;
        }
        *view != View::Collapsed
    }

    pub(super) fn show_picker(
        &mut self,
        ui: &mut Ui,
        groups: &[NodeGroup],
        node: &mut NodeProfile,
    ) {
        let members_only = self.view == Some(View::Members);
        let matched = picker(ui, groups, &mut self.filter, members_only, |ui, group| {
            let mut member = node.in_group(&group.id);
            if members_only && !member {
                return false;
            }
            if checkbox(ui, &mut member, group)
                .on_hover_text(format!("Toggle membership in group \"{}\".", group.name))
                .changed()
            {
                if member {
                    node.add_group(group.id.clone());
                } else {
                    node.remove_group(&group.id);
                }
            }
            true
        });
        if members_only
            && !matched
            && ui
                .button("Show all groups")
                .on_hover_text("Search every group so you can add this node to an existing one.")
                .clicked()
        {
            self.view = Some(View::All);
        }
    }
}

pub(super) fn picker(
    ui: &mut Ui,
    groups: &[NodeGroup],
    filter: &mut String,
    members_only: bool,
    mut show_group: impl FnMut(&mut Ui, &NodeGroup) -> bool,
) -> bool {
    if groups.is_empty() {
        ui.weak("No node groups defined yet.");
        return false;
    }

    let filter_changed = ui
        .horizontal(|ui| {
            let response = ui
                .add(
                    egui::TextEdit::singleline(filter)
                        .hint_text(if members_only {
                            "Filter member groups…"
                        } else {
                            "Filter groups…"
                        })
                        .desired_width(180.0),
                )
                .on_hover_text("Filter the list by group name.");
            if ui
                .add_enabled(!filter.is_empty(), egui::Button::new("Clear"))
                .on_disabled_hover_text("The group filter is already empty.")
                .on_hover_text("Clear the group name filter.")
                .clicked()
            {
                filter.clear();
                response.request_focus();
                true
            } else {
                response.changed()
            }
        })
        .inner;

    let query = filter.trim().to_lowercase();
    let mut scroll = egui::ScrollArea::vertical()
        .id_salt("node_group_picker")
        .max_height(220.0)
        .auto_shrink([false, true]);
    if filter_changed {
        scroll = scroll.vertical_scroll_offset(0.0);
    }
    scroll
        .show(ui, |ui| {
            let mut any_match = false;
            ui.horizontal_wrapped(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                for group in groups {
                    let name_matches =
                        query.is_empty() || group.name.to_lowercase().contains(&query);
                    if name_matches && show_group(ui, group) {
                        any_match = true;
                    } else {
                        // Preserve each checkbox's position in the widget ID sequence.
                        ui.skip_ahead_auto_ids(1);
                    }
                }
            });
            if !any_match {
                ui.weak(if members_only {
                    "No member groups match."
                } else {
                    "No groups match the filter."
                });
            }
            any_match
        })
        .inner
}

pub(super) fn checkbox(ui: &mut Ui, checked: &mut bool, group: &NodeGroup) -> egui::Response {
    if let Some([r, g, b, a]) = group.color {
        let pip = egui::RichText::new("●")
            .size(10.0)
            .color(egui::Color32::from_rgba_unmultiplied(r, g, b, a));
        ui.checkbox(checked, (pip, group.name.as_str().atom_shrink(true)))
    } else {
        ui.checkbox(checked, &group.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    fn group(name: &str) -> NodeGroup {
        NodeGroup {
            id: name.to_owned(),
            name: name.to_owned(),
            color: Some([59, 130, 246, 255]),
        }
    }

    #[test]
    fn header_cycles_members_all_and_collapsed_and_skips_empty_members() {
        let ctx = egui::Context::default();
        let groups = [group("Alpha Library"), group("Bravo College")];
        let mut node = NodeProfile::default();
        node.add_group("Alpha Library");
        let mut editor = EditorState::default();
        let mut frame = |events| {
            ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    if editor.show_header(ui, !node.groups.is_empty()) {
                        editor.show_picker(ui, &groups, &mut node);
                    }
                },
            )
        };
        let mut output = frame(Vec::new());
        for (action, indicator, alpha_visible, bravo_visible) in [
            (None, "○●○", true, false),
            (Some("○●○"), "○○●", true, true),
            (Some("Node Groups"), "●○○", false, false),
            (Some("Node Groups"), "○●○", true, false),
            (Some("Alpha Library"), "○○●", true, true),
            (Some("Node Groups"), "●○○", false, false),
            (Some("Node Groups"), "○○●", true, true),
        ] {
            if let Some(label) = action {
                let point = text_center(&output, label).expect(label);
                for pressed in [true, false] {
                    frame(vec![
                        egui::Event::PointerMoved(point),
                        egui::Event::PointerButton {
                            pos: point,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ]);
                }
                output = frame(Vec::new());
            }
            assert!(text_center(&output, indicator).is_some());
            assert_eq!(
                text_center(&output, "Alpha Library").is_some(),
                alpha_visible
            );
            assert_eq!(
                text_center(&output, "Bravo College").is_some(),
                bravo_visible
            );
        }
        assert!(node.groups.is_empty());
    }

    #[test]
    fn ungrouped_node_opens_with_groups_collapsed() {
        let ctx = egui::Context::default();
        let mut editor = EditorState::default();
        let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            assert!(!editor.show_header(ui, false));
        });
    }

    #[test]
    fn member_filter_can_find_a_group_to_join_from_its_empty_result() {
        let ctx = egui::Context::default();
        let groups = [group("Alpha Library"), group("Bravo College")];
        let mut node = NodeProfile::default();
        node.add_group("Alpha Library");
        let mut editor = EditorState {
            filter: "bravo".to_owned(),
            ..EditorState::default()
        };
        let mut frame = |events| {
            ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    if editor.show_header(ui, !node.groups.is_empty()) {
                        editor.show_picker(ui, &groups, &mut node);
                    }
                },
            )
        };
        let output = frame(Vec::new());
        assert!(text_center(&output, "No member groups match.").is_some());
        let pos = text_center(&output, "Show all groups").unwrap();
        for pressed in [true, false] {
            frame(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
        let output = frame(Vec::new());
        assert!(text_center(&output, "All groups").is_some());
        assert!(text_center(&output, "Bravo College").is_some());
        assert!(text_center(&output, "Alpha Library").is_none());
        assert!(node.in_group("Alpha Library"));
        assert!(!node.in_group("Bravo College"));
    }

    fn text_center(output: &egui::FullOutput, label: &str) -> Option<egui::Pos2> {
        output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == label => {
                let center = text.pos + text.galley.size() * 0.5;
                shape.clip_rect.contains(center).then_some(center)
            }
            _ => None,
        })
    }

    #[test]
    fn filter_matches_names_without_regard_to_case() {
        let ctx = egui::Context::default();
        let groups = [group("Alpha Library"), group("Bravo College")];
        let mut filter = "  cOLLEGE ".to_owned();
        let mut shown = Vec::new();
        let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            shown.clear();
            picker(ui, &groups, &mut filter, false, |_, group| {
                shown.push(group.name.clone());
                true
            });
        });
        assert_eq!(shown, ["Bravo College"]);
    }

    #[test]
    fn a_group_wraps_as_one_checkbox_with_its_pip() {
        let ctx = egui::Context::default();
        let group = group("College Library");
        let mut first_row_y = 0.0;
        let mut response_rect = egui::Rect::NOTHING;
        let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            ui.set_max_width(200.0);
            ui.horizontal_wrapped(|ui| {
                first_row_y = ui.allocate_space(egui::vec2(170.0, 18.0)).1.center().y;
                response_rect = checkbox(ui, &mut false, &group).rect;
            });
        });
        assert!(response_rect.center().y > first_row_y);
        let pip = output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == "●" => {
                Some(text.pos + text.galley.size() * 0.5)
            }
            _ => None,
        });
        assert!(response_rect.contains(pip.expect("group color pip")));
    }
}
