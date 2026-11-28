use std::collections::BTreeMap;

use eframe::egui;

#[derive(Default)]
pub(crate) struct NodeAttributeEdit {
    original_name: Option<String>,
    name: String,
    value: String,
}

pub(super) fn show(
    ui: &mut egui::Ui,
    node_id: crate::graph::models::NodeId,
    attributes: &mut BTreeMap<String, String>,
    edit: &mut Option<NodeAttributeEdit>,
) -> bool {
    let mut value_has_focus = false;
    let mut edit_finished = false;
    let title = if attributes.is_empty() {
        "Custom Attributes".to_string()
    } else {
        format!("Custom Attributes ({})", attributes.len())
    };
    egui::CollapsingHeader::new(title)
        .id_salt(("node_custom_attributes", node_id))
        .default_open(!attributes.is_empty())
        .show(ui, |ui| {
            let mut remove = None;
            let mut focus_name = false;
            for (name, value) in attributes.iter_mut() {
                ui.push_id(name, |ui| {
                    ui.horizontal(|ui| {
                        let value_margin = egui::Margin::symmetric(4, 2);
                        let value_height = ui.text_style_height(&egui::TextStyle::Body)
                            + ui.spacing().extra_text_line_spacing
                            + value_margin.sum().y;
                        let row_height = value_height.max(ui.spacing().interact_size.y);
                        ui.set_height(row_height);
                        if ui
                            .small_button("×")
                            .on_hover_text("Remove this attribute from the node.")
                            .clicked()
                        {
                            remove = Some(name.clone());
                        }
                        if ui
                            .small_button("✏")
                            .on_hover_text("Rename this attribute.")
                            .clicked()
                        {
                            *edit = Some(NodeAttributeEdit {
                                original_name: Some(name.clone()),
                                name: name.clone(),
                                value: String::new(),
                            });
                            focus_name = true;
                        }
                        ui.allocate_ui_with_layout(
                            egui::vec2(ui.available_width() * 0.45, row_height),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.add(
                                    egui::Label::new(egui::RichText::new(name).strong()).truncate(),
                                )
                                .on_hover_text(name);
                            },
                        );
                        let response = ui
                            .add(
                                egui::TextEdit::singleline(value)
                                    .id_salt("value")
                                    .margin(value_margin)
                                    .vertical_align(egui::Align::Center)
                                    .desired_width(f32::INFINITY),
                            )
                            .on_hover_text("Edit this attribute’s value. Press Enter to finish.");
                        value_has_focus |= response.has_focus();
                        edit_finished |= response.lost_focus();
                    });
                });
            }
            if let Some(name) = remove {
                attributes.remove(&name);
                edit_finished = true;
                if edit.as_ref().and_then(|draft| draft.original_name.as_ref()) == Some(&name) {
                    *edit = None;
                }
            }

            if let Some(draft) = edit {
                ui.separator();
                ui.label("Attribute name");
                let name_resp = ui
                    .add(
                        egui::TextEdit::singleline(&mut draft.name)
                            .id_salt(("attribute_name", &draft.original_name))
                            .desired_width(f32::INFINITY)
                            .hint_text("e.g. Point of contact"),
                    )
                    .on_hover_text("A unique name on this node, such as Point of contact.");
                if focus_name {
                    name_resp.request_focus();
                }
                let value_resp = draft.original_name.is_none().then(|| {
                    ui.label("Value");
                    ui.add(
                        egui::TextEdit::multiline(&mut draft.value)
                            .desired_rows(2)
                            .desired_width(f32::INFINITY),
                    )
                    .on_hover_text("Text to store with the node.")
                });

                let name = draft.name.trim();
                let duplicate =
                    draft.original_name.as_deref() != Some(name) && attributes.contains_key(name);
                if duplicate {
                    ui.weak("This node already has an attribute with that name.");
                }
                let can_apply = !name.is_empty() && !duplicate;
                let cancel_on_escape = (name_resp.has_focus()
                    || name_resp.lost_focus()
                    || value_resp.is_some_and(|value| value.has_focus() || value.lost_focus()))
                    && ui.input(|i| i.key_pressed(egui::Key::Escape));
                let submit_on_enter = !cancel_on_escape
                    && can_apply
                    && name_resp.lost_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter));

                let mut finished = cancel_on_escape;
                ui.horizontal(|ui| {
                    let apply_btn = ui
                        .add_enabled(can_apply, egui::Button::new("Apply"))
                        .on_hover_text("Apply the attribute to this node.")
                        .on_disabled_hover_text(if name.is_empty() {
                            "Enter an attribute name first."
                        } else {
                            "This node already has an attribute with that name."
                        });
                    if apply_btn.clicked() || submit_on_enter {
                        if let Some(original_name) = &draft.original_name {
                            if original_name != name
                                && let Some(value) = attributes.remove(original_name)
                            {
                                attributes.insert(name.to_owned(), value);
                                edit_finished = true;
                            }
                        } else {
                            attributes.insert(name.to_owned(), std::mem::take(&mut draft.value));
                            edit_finished = true;
                        }
                        finished = true;
                    }
                    if ui
                        .button("Cancel")
                        .on_hover_text("Discard this attribute edit.")
                        .clicked()
                    {
                        finished = true;
                    }
                });
                if finished {
                    *edit = None;
                }
            } else if ui
                .button("Add Attribute")
                .on_hover_text("Add a named text value to this node.")
                .clicked()
            {
                *edit = Some(NodeAttributeEdit::default());
            }
        })
        .header_response
        .on_hover_text("Site information saved with this node.");
    // A collapsed section also ends an in-progress value edit.
    edit_finished || !value_has_focus
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn attribute_row_keeps_actions_name_and_editable_value_on_one_line() {
        let ctx = egui::Context::default();
        let mut attributes = BTreeMap::from([("contact".into(), "Tim Petta".into())]);
        let mut edit = None;
        let mut frame = |events| {
            let mut finished = false;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(400.0, 300.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    finished = show(ui, 1, &mut attributes, &mut edit);
                },
            );
            (output, finished)
        };
        let (output, _) = frame(vec![]);
        let center = |output: &egui::FullOutput, label: &str| {
            output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                _ => None,
            })
        };
        let remove = center(&output, "×").expect("remove icon is visible");
        let rename = center(&output, "✏").expect("rename icon is visible");
        let name = center(&output, "contact").expect("attribute name is visible");
        let value = center(&output, "Tim Petta").expect("attribute value is visible");
        assert!(remove.x < rename.x && rename.x < name.x && name.x < value.x);
        for control in [remove, rename, name] {
            assert!(
                (control.y - value.y).abs() < 2.0,
                "attribute row centers: remove {remove}, rename {rename}, name {name}, value {value}"
            );
        }

        let click = |pos, pressed| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let enter = key(egui::Key::Enter, egui::Modifiers::NONE);
        let select_all = key(egui::Key::A, egui::Modifiers::COMMAND);
        for pressed in [true, false] {
            frame(click(value, pressed));
        }
        let (_, finished) = frame(vec![
            select_all.clone(),
            egui::Event::Text("Updated contact".into()),
        ]);
        assert!(!finished, "typing stays in the same edit");
        assert!(
            frame(vec![enter.clone()]).1,
            "Enter finishes the value edit"
        );

        for pressed in [true, false] {
            frame(click(rename, pressed));
        }
        frame(vec![select_all, egui::Event::Text("site_contact".into())]);
        assert!(frame(vec![enter]).1, "applying a rename finishes the edit");
        let (output, _) = frame(vec![]);
        assert!(center(&output, "contact").is_none());
        assert!(center(&output, "site_contact").is_some());
        assert!(center(&output, "Updated contact").is_some());

        frame(click(remove, true));
        assert!(frame(click(remove, false)).1);
        assert!(attributes.is_empty());
    }
}
