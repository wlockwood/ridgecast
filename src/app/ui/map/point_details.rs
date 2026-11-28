use crate::app::ui::detail_rows;
use eframe::egui;

pub(super) fn show(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    detail_rows::layout(ui, 284.0);
    // The submenu starts with its previous height. Give later samples room to grow.
    ui.set_max_height((ui.ctx().content_rect().height() - 32.0).max(1.0));
    egui::ScrollArea::vertical()
        .auto_shrink([false, true])
        .show(ui, contents);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;
    use detail_rows::{row, row_with_detail, section};

    #[test]
    fn long_point_values_wrap_inside_the_panel_and_keep_values_aligned() {
        let ctx = egui::Context::default();
        let long_name = "SouthRidgeCommunityRepeaterWithALongImportedName".repeat(2);
        for width in [480.0, 240.0] {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 320.0));
            let output = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    show(ui, |ui| {
                        row(ui, "Ground elevation", "877.4 ft (267.4 m)");
                        row(ui, "Best site", long_name.as_str());
                    });
                },
            );
            let text_shape = |value: &str| {
                output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.text() == value => Some(text),
                        _ => None,
                    })
                    .unwrap()
            };
            let elevation = text_shape("877.4 ft (267.4 m)");
            let site = text_shape(&long_name);
            assert_eq!(elevation.pos.x, site.pos.x, "values share a column");
            assert!(site.galley.rows.len() > 1, "the site name wraps");
            assert!(site.pos.x + site.galley.rect.right() <= screen.right());
        }
    }

    #[test]
    fn a_loaded_elevation_source_can_grow_a_previously_short_popup() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(650.0, 480.0),
            )),
            ..Default::default()
        };
        for settled in [false, false, true, true, true] {
            let output = ctx.run_test_frame(input.clone(), |ui| {
                egui::Popup::new(
                    egui::Id::new("point-details-popup"),
                    ui.ctx().clone(),
                    egui::pos2(20.0, 20.0),
                    ui.layer_id(),
                )
                .show(|ui| {
                    show(ui, |ui| {
                        if settled {
                            row_with_detail(ui, "Ground elevation", "267.4 m", Some("SRTM"));
                        } else {
                            row(ui, "Ground elevation", "Checking cache…");
                        }
                        row(ui, "Land cover", "Developed, Open Space");
                        section(ui, "RF coverage");
                        row(ui, "Fade margin", "12.1 dB");
                    });
                });
            });
            if settled {
                assert!(
                    output.shapes.iter().any(|shape| {
                        let egui::Shape::Text(text) = &shape.shape else {
                            return false;
                        };
                        text.galley.text() == "12.1 dB"
                            && text.pos.y + text.galley.rect.bottom() <= shape.clip_rect.bottom()
                    }),
                    "the rest of the readout remains visible when the dataset appears"
                );
            }
        }
    }
}
