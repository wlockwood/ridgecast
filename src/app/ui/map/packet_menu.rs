use eframe::egui;

pub(super) enum Action {
    Origin,
    Target,
    CircleCenter,
}

pub(super) struct Hover {
    response: egui::Response,
    text: &'static str,
    submenu_rect: Option<egui::Rect>,
}

impl Hover {
    fn id(&self) -> egui::Id {
        self.response.id.with("packet menu tooltip")
    }

    pub(super) fn show(self, menu_rect: egui::Rect) {
        let menus = self
            .submenu_rect
            .map_or(menu_rect, |submenu| menu_rect.union(submenu));
        crate::app::ui::menu_tooltip::show_outside_menu(
            &self.response,
            self.text,
            menus,
            self.id(),
        );
    }
}

pub(super) fn show(ui: &mut egui::Ui, on_node: bool, hover: &mut Option<Hover>) -> Option<Action> {
    let mut hovered = None;
    let (parent, submenu) = egui::menu::SubMenuButton::new("Packet Delivery").ui(ui, |ui| {
        let mut action = None;
        let mut item = |label, text, selected| {
            let response = ui.button(label);
            if response.clicked() {
                action = Some(selected);
                ui.close();
            }
            if response.hovered() {
                hovered = Some((response, text));
            }
        };
        item(
            "Set as Packet Origin",
            if on_node {
                "Open Packet Delivery and use this node as the sender."
            } else {
                "Open Packet Delivery and use this map point as the sender."
            },
            Action::Origin,
        );
        item(
            "Set as Target Point",
            if on_node {
                "Open Packet Delivery and use this node as the single receiver."
            } else {
                "Open Packet Delivery and use this map point as the single receiver."
            },
            Action::Target,
        );
        item(
            "Center Target Circle Here",
            if on_node {
                "Open Packet Delivery and center the area to test on this node, keeping the current radius."
            } else {
                "Open Packet Delivery and center the area to test here, keeping the current radius."
            },
            Action::CircleCenter,
        );
        action
    });
    if parent.hovered() {
        let text = if on_node {
            "Use this node as the sender, single receiver, or target-area center in Packet Delivery."
        } else {
            "Use this map point as the sender, single receiver, or target-area center in Packet Delivery."
        };
        hovered = Some((parent, text));
    }
    if let Some((response, text)) = hovered {
        *hover = Some(Hover {
            response,
            text,
            submenu_rect: submenu.as_ref().map(|menu| menu.response.rect),
        });
    }
    submenu.and_then(|submenu| submenu.inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn packet_tooltips_stay_outside_both_open_menus() {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(380.0, 250.0));
        for (anchor, on_node) in [(egui::pos2(25.0, 35.0), false), (screen.max, true)] {
            let ctx = egui::Context::default();
            let root_id = egui::Id::new("test context menu");
            let mut time = 0.0;
            let mut frame = |pointer: Option<egui::Pos2>| {
                time += 0.5;
                ctx.run_test_frame(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        time: Some(time),
                        events: pointer.into_iter().map(egui::Event::PointerMoved).collect(),
                        ..Default::default()
                    },
                    |ui| {
                        let mut hover = None;
                        let menu = egui::Popup::new(root_id, ctx.clone(), anchor, ui.layer_id())
                            .kind(egui::PopupKind::Menu)
                            .layout(egui::Layout::top_down_justified(egui::Align::Min))
                            .show(|ui| {
                                ui.button("Open in Google Maps").highlight();
                                show(ui, on_node, &mut hover);
                                ui.button("Copy Lat/Long").highlight();
                            })
                            .unwrap();
                        if let Some(hover) = hover {
                            ui.data_mut(|data| {
                                data.insert_temp(root_id, (hover.response.id, hover.id()))
                            });
                            hover.show(menu.response.rect);
                        }
                    },
                )
            };
            frame(None);
            let output = frame(None);
            let parent = label_center(&output, "Packet Delivery");
            frame(Some(parent));
            frame(None);
            frame(None);
            let (parent_id, _): (egui::Id, egui::Id) =
                ctx.data(|data| data.get_temp(root_id)).unwrap();
            let submenu_id = egui::menu::SubMenu::id_from_widget_id(parent_id);
            let rect = |id| egui::AreaState::load(&ctx, id).unwrap().rect();
            let mut previous_tip = None;
            let mut assert_tooltip = |item| {
                let (_, tip_id): (egui::Id, egui::Id) =
                    ctx.data(|data| data.get_temp(root_id)).unwrap();
                assert_ne!(previous_tip.replace(tip_id), Some(tip_id), "{item}");
                let layer = egui::LayerId::new(egui::Order::Tooltip, tip_id);
                assert!(
                    ctx.memory(|mem| mem.areas().visible_last_frame(&layer)),
                    "{item}"
                );
                let tip = rect(tip_id);
                assert!(screen.contains_rect(tip), "{item}: {tip:?}");
                assert!(!tip.intersects(rect(root_id)), "{item}: {tip:?}");
                assert!(!tip.intersects(rect(submenu_id)), "{item}: {tip:?}");
            };
            assert_tooltip("Packet Delivery");
            let mut output = frame(None);
            for item in [
                "Set as Packet Origin",
                "Set as Target Point",
                "Center Target Circle Here",
            ] {
                frame(Some(label_center(&output, item)));
                frame(None);
                output = frame(None);
                assert_tooltip(item);
            }
        }
    }

    fn label_center(output: &egui::FullOutput, label: &str) -> egui::Pos2 {
        output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some(text.pos + text.galley.size() / 2.0)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing label {label:?}"))
    }
}
