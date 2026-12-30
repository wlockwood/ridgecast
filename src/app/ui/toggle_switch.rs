//! A two-position slider for settings that are one thing or the other.
//!
//! A checkbox says "this is on"; a pair of `selectable_label`s says "pick one
//! of these". Neither reads well for a setting whose two positions are equally
//! ordinary and equally named — legend drawn as a box versus as callouts, say.
//! This widget names both ends and slides a knob between them, so the choice
//! and the alternative are legible at a glance.
//!
//! egui ships no such widget; this is the familiar knob-in-a-track rendered
//! with `Painter`, with the two labels drawn either side of the track.

use eframe::egui;

/// Track size, in points, before the text either side of it.
const TRACK_WIDTH: f32 = 36.0;
const TRACK_HEIGHT: f32 = 18.0;

/// Draws a labeled two-position slider.
///
/// `off_label` is the position `false` selects and `on_label` the position
/// `true` selects; clicking a label selects that position and the track flips it. Returns the
/// response for the whole row so the caller can attach one `on_hover_text`.
pub(crate) fn toggle_switch(
    ui: &mut egui::Ui,
    value: &mut bool,
    off_label: &str,
    on_label: &str,
) -> egui::Response {
    ui.horizontal(|ui| {
        // The whole row is one click target: a slider you have to hit a 36 pt
        // track to operate is needlessly fiddly.
        let off = ui.add(super::selection_button(!*value, off_label));
        let track = draw_track(ui, *value);
        let on = ui.add(super::selection_button(*value, on_label));

        if off.clicked() {
            *value = false;
        }
        if on.clicked() {
            *value = true;
        }
        if track.clicked() {
            *value = !*value;
        }

        let mut response = off.union(track).union(on);
        if response.clicked() {
            response.mark_changed();
        }
        response
    })
    .inner
}

fn draw_track(ui: &mut egui::Ui, value: bool) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(TRACK_WIDTH, TRACK_HEIGHT), egui::Sense::click());
    if !ui.is_rect_visible(rect) {
        return response;
    }

    // Animating on the widget's own id keeps two switches on one row from
    // sharing a position.
    let position = ui.ctx().animate_bool_responsive(response.id, value);
    let visuals = ui.style().interact_selectable(&response, value);
    let radius = rect.height() * 0.5;

    ui.painter().rect(
        rect,
        radius,
        visuals.bg_fill,
        visuals.bg_stroke,
        egui::StrokeKind::Inside,
    );
    let knob_x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), position);
    ui.painter().circle(
        egui::pos2(knob_x, rect.center().y),
        radius - 2.0,
        visuals.fg_stroke.color,
        egui::Stroke::NONE,
    );
    response
}
