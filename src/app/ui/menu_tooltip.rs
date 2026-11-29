use eframe::egui;

#[derive(Default)]
pub(crate) struct FileMenuHelp {
    hovered: Option<(egui::Response, String)>,
    bounds: Option<egui::Rect>,
}

impl FileMenuHelp {
    pub(crate) fn item(
        &mut self,
        response: egui::Response,
        help: impl Into<String>,
        blocked: Option<&str>,
    ) -> bool {
        let clicked = response.clicked();
        // A disabled widget has no hover interaction, but it still has a pointer hit area.
        if self.hovered.is_none() && response.contains_pointer() {
            let help = blocked.map_or_else(|| help.into(), str::to_owned);
            self.hovered = Some((response, help));
        }
        clicked
    }

    pub(crate) fn button(
        &mut self,
        ui: &mut egui::Ui,
        label: &str,
        help: &str,
        blocked: Option<&str>,
    ) -> bool {
        let response = ui.add_enabled(blocked.is_none(), egui::Button::new(label));
        self.item(response, help, blocked)
    }

    pub(crate) fn include(&mut self, ui: &egui::Ui) {
        let rect = ui.min_rect();
        self.bounds = Some(self.bounds.map_or(rect, |menus| menus.union(rect)));
    }

    pub(crate) fn show(self) {
        if let (Some(menus), Some((response, help))) = (self.bounds, self.hovered) {
            show_outside_menu(
                &response,
                &help,
                menus,
                response.id.with("file menu tooltip"),
            );
        }
    }
}

pub(crate) fn show_outside_menu(
    response: &egui::Response,
    text: &str,
    menus: egui::Rect,
    id: egui::Id,
) {
    let ctx = &response.ctx;
    let style = ctx.global_style();
    // egui's standard hover tooltips are suppressed on the parent row
    // while its submenu is open. Keep the usual delay for every row.
    let (pointer_down, idle) = ctx.input(|input| {
        (
            input.pointer.any_down(),
            input
                .pointer
                .time_since_last_movement()
                .min(input.pointer.time_since_last_click())
                .min(input.time_since_last_scroll()),
        )
    });
    if pointer_down {
        return;
    }
    if idle < style.interaction.tooltip_delay {
        ctx.request_repaint_after_secs(style.interaction.tooltip_delay - idle);
        return;
    }

    let padded = menus.expand(8.0);
    let screen = ctx.content_rect().shrink(1.0); // Leave room for pixel rounding.
    let spaces = [
        egui::Rect::from_min_max(egui::pos2(screen.min.x, padded.max.y), screen.max),
        egui::Rect::from_min_max(screen.min, egui::pos2(screen.max.x, padded.min.y)),
        egui::Rect::from_min_max(egui::pos2(padded.max.x, screen.min.y), screen.max),
        egui::Rect::from_min_max(screen.min, egui::pos2(padded.min.x, screen.max.y)),
    ];
    let frame = egui::Frame::popup(&style);
    let margins = frame.total_margin().sum();
    let font = egui::TextStyle::Body.resolve(&style);
    let painter = ctx.layer_painter(response.layer_id);
    for space in spaces {
        let width = (space.width() - margins.x).min(style.spacing.tooltip_width);
        if width < font.size || space.height() < font.size + margins.y {
            continue;
        }
        let galley = painter.layout(
            text.to_owned(),
            font.clone(),
            style.visuals.text_color(),
            width,
        );
        let size = galley.size() + margins;
        if size.x > space.width() || size.y > space.height() {
            continue;
        }
        let pos = menus.min.clamp(space.min, space.max - size);
        egui::Area::new(id)
            .order(egui::Order::Tooltip)
            .info(egui::UiStackInfo::new(egui::UiKind::Tooltip))
            .fixed_pos(pos)
            .constrain(false) // The measured size already fits here.
            .interactable(false)
            .default_size(size)
            .show(ctx, |ui| {
                ui.shrink_clip_rect(space.expand(1.0));
                frame.show(ui, |ui| ui.add(egui::Label::new(galley).selectable(false)));
            });
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn a_disabled_file_item_explains_how_to_enable_it_outside_both_menus() {
        const REASON: &str = "Calculate network links before exporting.";
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(480.0, 270.0));
        let menu_id = egui::Id::new("test file menu");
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
                |root| {
                    let mut help = FileMenuHelp::default();
                    let menu = egui::Popup::new(
                        menu_id,
                        ctx.clone(),
                        egui::pos2(24.0, 35.0),
                        root.layer_id(),
                    )
                    .kind(egui::PopupKind::Menu)
                    .layout(egui::Layout::top_down_justified(egui::Align::Min))
                    .show(|ui| {
                        let (_, export) = egui::menu::SubMenuButton::new("Export").ui(ui, |ui| {
                            let response =
                                ui.add_enabled(false, egui::Button::new("Links to CSV…"));
                            let tip_id = response.id.with("file menu tooltip");
                            ui.data_mut(|data| data.insert_temp(menu_id, tip_id));
                            assert!(!help.item(
                                response,
                                "Save links to a spreadsheet.",
                                Some(REASON)
                            ));
                            help.include(ui);
                        });
                        help.include(ui);
                        export.map(|child| child.response.rect)
                    })
                    .unwrap();
                    if let Some(child) = menu.inner {
                        root.data_mut(|data| {
                            data.insert_temp(menu_id.with("bounds"), (menu.response.rect, child))
                        });
                    }
                    help.show();
                },
            )
        };
        let find_label = |output: &egui::FullOutput, label: &str| {
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        Some(text.pos + text.galley.size() / 2.0)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {label:?}"))
        };
        frame(None);
        let output = frame(None);
        frame(Some(find_label(&output, "Export")));
        frame(None);
        let output = frame(None);
        frame(Some(find_label(&output, "Links to CSV…")));
        frame(None);
        let output = frame(None);
        find_label(&output, REASON);
        let tip_id: egui::Id = ctx.data(|data| data.get_temp(menu_id)).unwrap();
        let tip = egui::AreaState::load(&ctx, tip_id).unwrap().rect();
        let (file, export): (egui::Rect, egui::Rect) = ctx
            .data(|data| data.get_temp(menu_id.with("bounds")))
            .unwrap();
        assert!(screen.contains_rect(tip));
        assert!(!tip.intersects(file));
        assert!(!tip.intersects(export));
    }
}
