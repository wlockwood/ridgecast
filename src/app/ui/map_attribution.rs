//! Compact corner credits with a five-second introduction for vector water.

use eframe::egui;
use walkers::sources::Attribution;

const OSM_COPYRIGHT_URL: &str = "https://www.openstreetmap.org/copyright";

#[derive(Clone, Default)]
struct WaterCreditState {
    visible_until: Option<f64>,
    manually_open: bool,
    focus_held: bool,
}

pub(crate) fn show(
    ui: &mut egui::Ui,
    viewport: egui::Rect,
    basemap: Option<Attribution>,
    vector_water: bool,
) {
    let state_id = ui.id().with("water_credit_state");
    let now = ui.input(|input| input.time);
    let mut state = ui.ctx().data_mut(|data| {
        data.get_temp::<WaterCreditState>(state_id)
            .unwrap_or_default()
    });
    let water_open = if vector_water {
        let deadline = *state.visible_until.get_or_insert(now + 5.0);
        if now < deadline {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs_f64(deadline - now));
        }
        state.manually_open || now < deadline || state.focus_held
    } else {
        state = WaterCreditState::default();
        false
    };
    if basemap.is_none() && !vector_water {
        ui.ctx()
            .data_mut(|data| data.remove::<WaterCreditState>(state_id));
        return;
    }

    // Each presentation keeps its own measured size. Reopening must not lay
    // out full credits in the tiny info button's previous rectangle.
    let area_id = ui.id().with((
        "map_attribution",
        basemap.as_ref().map(|credit| (credit.text, credit.url)),
        vector_water,
        water_open,
    ));
    let toggle_scope = ui.id().with("water_credit_toggle");
    let mut focused = false;
    let mut dismissed = false;
    egui::Area::new(area_id)
        .order(egui::Order::Foreground)
        .movable(false)
        .fade_in(false)
        .fixed_pos(viewport.right_bottom() - egui::vec2(4.0, 4.0))
        .pivot(egui::Align2::RIGHT_BOTTOM)
        .constrain_to(viewport)
        .show(ui.ctx(), |ui| {
            ui.set_max_width((viewport.width() - 8.0).clamp(0.0, 420.0));
            egui::Frame::new()
                .fill(ui.visuals().panel_fill)
                .inner_margin(egui::Margin::same(3))
                .show(ui, |ui| {
                    ui.spacing_mut().interact_size.y = 14.0;
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
                    ui.horizontal_wrapped(|ui| {
                let osm_already_credited = basemap
                    .as_ref()
                    .is_some_and(|credit| credit.url == OSM_COPYRIGHT_URL);
                if let Some(credit) = basemap {
                    let text = if osm_already_credited {
                        "© OpenStreetMap"
                    } else {
                        credit.text
                    };
                    focused |= credit_link(
                        ui,
                        text,
                        credit.url,
                        "View basemap credits and licensing.",
                    );
                }
                if water_open {
                    focused |= credit_link(
                        ui,
                        "© OpenMapTiles",
                        "https://openmaptiles.org/",
                        "Water polygons use the OpenMapTiles schema, served by OpenFreeMap.",
                    );
                    if !osm_already_credited {
                        focused |= credit_link(
                            ui,
                            "© OpenStreetMap",
                            OSM_COPYRIGHT_URL,
                            "View OpenStreetMap contributor credits and data licensing.",
                        );
                    }
                }
                if vector_water {
                    let tooltip = if water_open {
                        "Hide water credits. Use this corner control to reopen them."
                    } else {
                        "Show water map credits and data licences."
                    };
                    let toggle = ui.scope_builder(egui::UiBuilder::new().id(toggle_scope), |ui| {
                        ui.selectable_label(water_open, "Water credits").on_hover_text(tooltip)
                    }).inner;
                    focused |= toggle.has_focus();
                    if toggle.clicked() {
                        state.manually_open = !water_open;
                        state.visible_until = Some(now);
                        dismissed = water_open;
                    }
                }
                    });
                });
        });
    let previously_held = state.focus_held;
    state.focus_held = water_open && focused && !dismissed;
    if previously_held && !state.focus_held {
        ui.ctx().request_repaint();
    }
    ui.ctx().data_mut(|data| data.insert_temp(state_id, state));
}

fn credit_link(ui: &mut egui::Ui, text: &str, url: &str, tooltip: &str) -> bool {
    let mut font = egui::TextStyle::Small.resolve(ui.style());
    font.size = font.size.max(11.0);
    ui.add(egui::Hyperlink::from_label_and_url(
        egui::RichText::new(text)
            .font(font)
            .color(ui.visuals().text_color()),
        url,
    ))
    .on_hover_text(tooltip)
    .has_focus()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    fn frame(ctx: &egui::Context, time: f64, water: bool) -> (egui::Rect, Vec<String>) {
        let (viewport, texts, _) = frame_input(ctx, time, water, Vec::new());
        (viewport, texts)
    }

    fn frame_input(
        ctx: &egui::Context,
        time: f64,
        water: bool,
        events: Vec<egui::Event>,
    ) -> (egui::Rect, Vec<String>, Option<egui::Pos2>) {
        let mut viewport = egui::Rect::NOTHING;
        let output = ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let available = ui.available_rect_before_wrap();
                    super::show(ui, available, None, water);
                    viewport = ui.available_rect_before_wrap();
                });
            },
        );
        fn collect(
            shape: &egui::Shape,
            viewport: egui::Rect,
            texts: &mut Vec<String>,
            toggle: &mut Option<egui::Pos2>,
        ) {
            match shape {
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect(shape, viewport, texts, toggle);
                    }
                }
                egui::Shape::Text(text) => {
                    let bounds = text.galley.rect.translate(text.pos.to_vec2());
                    assert!(
                        viewport.contains_rect(bounds),
                        "credit outside map: {bounds:?}"
                    );
                    let label = text.galley.text();
                    if label == "Water credits" {
                        *toggle = Some(bounds.center());
                    }
                    texts.push(label.to_owned());
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        let mut toggle = None;
        for shape in output.shapes {
            collect(&shape.shape, viewport, &mut texts, &mut toggle);
        }
        (viewport, texts, toggle)
    }

    #[test]
    fn water_credits_auto_collapse_after_five_seconds() {
        let ctx = egui::Context::default();
        frame(&ctx, 0.0, true);
        assert!(
            frame(&ctx, 0.1, true)
                .1
                .iter()
                .any(|text| text.contains("OpenMapTiles"))
        );
        assert!(
            frame(&ctx, 4.99, true)
                .1
                .iter()
                .any(|text| text.contains("OpenMapTiles"))
        );
        // A new Area uses one invisible sizing frame before painting.
        frame(&ctx, 5.0, true);
        let (_, texts) = frame(&ctx, 5.0, true);
        assert!(!texts.iter().any(|text| text.contains("OpenMapTiles")));
        assert!(!texts.iter().any(|text| text.contains("OpenStreetMap")));
        assert!(texts.iter().any(|text| text == "Water credits"));
    }

    #[test]
    fn corner_credits_do_not_reserve_map_space() {
        let ctx = egui::Context::default();
        let full = frame(&ctx, 0.0, false).0;
        assert_eq!(frame(&ctx, 0.1, true).0, full);
        assert_eq!(frame(&ctx, 5.1, true).0, full);
    }

    #[test]
    fn reopening_keeps_credits_readable_until_closed() {
        let ctx = egui::Context::default();
        frame(&ctx, 0.0, true);
        frame(&ctx, 0.1, true);
        frame(&ctx, 5.0, true);
        let (_, _, toggle) = frame_input(&ctx, 5.1, true, Vec::new());
        let position = toggle.expect("collapsed info button");
        for pressed in [true, false] {
            frame_input(
                &ctx,
                6.0,
                true,
                vec![
                    egui::Event::PointerMoved(position),
                    egui::Event::PointerButton {
                        pos: position,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::default(),
                    },
                ],
            );
        }
        assert!(
            frame(&ctx, 6.1, true)
                .1
                .iter()
                .any(|text| text.contains("OpenMapTiles"))
        );
        assert!(
            frame(&ctx, 12.0, true)
                .1
                .iter()
                .any(|text| text.contains("OpenMapTiles"))
        );
    }

    #[test]
    fn reenabled_terrain_gets_a_new_five_second_introduction() {
        let ctx = egui::Context::default();
        frame(&ctx, 0.0, true);
        frame(&ctx, 5.0, true);
        frame(&ctx, 6.0, false);
        frame(&ctx, 7.0, true);
        assert!(
            frame(&ctx, 11.9, true)
                .1
                .iter()
                .any(|text| text.contains("OpenMapTiles"))
        );
        assert!(
            !frame(&ctx, 12.0, true)
                .1
                .iter()
                .any(|text| text.contains("OpenMapTiles"))
        );
    }
}
