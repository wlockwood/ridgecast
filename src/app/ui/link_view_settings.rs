//! Link display preferences. All edits are presentation-only and immediate.

use super::{drag_value, window_layout};
use crate::app::link_display::{ColorRange, FortuityScale, LinkDisplaySettings, ModeSettings};
use crate::app::units::UnitSystem;
use crate::app::{LinkViewMode, RidgeCastApp};
use egui::{Color32, Ui};

const MODES: [(LinkViewMode, &str); 5] = [
    (LinkViewMode::FadeMargin, "Fade Margin"),
    (LinkViewMode::Distance, "Distance"),
    (LinkViewMode::Fortuity, "Long and Strong (Fortuity)"),
    (
        LinkViewMode::ConnectivityPotential,
        "Connectivity Potential",
    ),
    (LinkViewMode::Hidden, "Hidden"),
];

impl RidgeCastApp {
    pub(crate) fn show_link_view_settings(&mut self, ui: &mut Ui) {
        let scores = self.connectivity_scores(true);
        let retention = self.link_display.hop_retention;
        let advanced_viewport = self
            .surface_level(crate::app::UiSurface::MapViewport)
            .is_advanced();
        show_window(
            ui,
            &mut self.link_display,
            LinkViewContext {
                mode: &mut self.link_view_mode,
                mesh: &self.mesh,
                units: self.unit_system,
                threshold: self.global_snr_threshold,
                advanced_viewport,
                moving_node: self.dragging_node.is_some(),
                scores,
                retention,
            },
        );
    }
}

struct LinkViewContext<'a> {
    mode: &'a mut LinkViewMode,
    mesh: &'a crate::graph::routing::MeshNetwork,
    units: UnitSystem,
    threshold: f64,
    advanced_viewport: bool,
    moving_node: bool,
    scores: Option<std::sync::Arc<crate::graph::connectivity::ConnectivityScores>>,
    retention: f64,
}

fn show_window(ui: &mut Ui, display: &mut LinkDisplaySettings, view: LinkViewContext<'_>) {
    if !display.window_open {
        display.potential_section_open = false;
        return;
    }
    let mut open = true;
    let reset = std::mem::take(&mut display.reset_sections);
    window_layout::fit_to_contents(
            egui::Window::new("Link View Settings").open(&mut open).default_width(560.0), ui.ctx()
        ).show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                super::tool_guides::button(ui, super::tool_guides::ToolGuide::LinkViewSettings);
                let active_mode = view.mode.for_viewport(view.advanced_viewport);
                let view_name = |mode| MODES.iter().find(|(candidate, _)| *candidate == mode).map_or("", |(_, name)| *name);
                ui.label(format!("Map view · {}", view_name(active_mode)));
                if active_mode != *view.mode {
                    ui.small(format!("{} is saved for the Advanced map.", view_name(*view.mode)));
                }
                ui.small("Display preferences for this session. Calculated links and routing are unchanged.");
                ui.label(format!("Global minimum fade margin: {:.1} dB. Connectivity Potential uses this directly; other views can raise their margin floor.", view.threshold));
                for (mode, name) in MODES {
                    let section = egui::CollapsingHeader::new(name)
                        .id_salt(("link_view_settings", mode as u8))
                        .default_open(mode == active_mode)
                        .open(reset.then_some(mode == active_mode))
                        .show(ui, |ui| {
                            ui.push_id(mode as u8, |ui| {
                                let response = if mode.for_viewport(view.advanced_viewport) == mode {
                                    mode_button(ui, view.mode.for_viewport(view.advanced_viewport) == mode)
                                } else {
                                    ui.add(egui::Button::new(if *view.mode == mode { "Saved for Advanced" } else { "Save for Advanced" }).selected(*view.mode == mode))
                                        .on_hover_text("Save this link view for an Advanced map. The Basic map uses Fade Margin for this preference.")
                                };
                                if response.clicked() { *view.mode=mode; }
                                if mode == LinkViewMode::Hidden {
                                    ui.label("Hide calculated link lines. Nodes and other map layers remain visible.");
                                    ui.small("No colors or filters apply on the map. Image export's Include Links option uses Fade Margin settings while this mode is selected.");
                                    return;
                                }
                                let settings = match mode {
                                    LinkViewMode::FadeMargin => &mut display.fade_margin,
                                    LinkViewMode::Distance => &mut display.distance,
                                    LinkViewMode::Fortuity => &mut display.fortuity,
                                    LinkViewMode::ConnectivityPotential => &mut display.potential,
                                    LinkViewMode::Hidden => unreachable!(),
                                };
                                if mode != LinkViewMode::ConnectivityPotential { filters_ui(ui, view.units, settings); }
                                colors_ui(ui, view.units, mode, settings);
                                if mode == LinkViewMode::Fortuity {
                                    fortuity_ui(ui, view.units, &mut display.fortuity_scale);
                                }
                                if mode == LinkViewMode::ConnectivityPotential {
                                    potential_ui(ui, &mut display.potential, &mut display.hop_retention);
                                }
                                if ui.button("Reset this mode")
                                    .on_hover_text(reset_mode_hover(mode))
                                    .clicked() {
                                    display.reset_mode(mode);
                                }
                                let scores = if view.retention.to_bits() == display.hop_retention.to_bits() { view.scores.as_ref() } else { None };
                                let prepared = display.styled_links(view.mesh, mode, view.threshold, scores, view.moving_node, ui.ctx());
                                if mode == LinkViewMode::ConnectivityPotential && scores.is_none() {
                                    ui.small("Updating connectivity potential… Links are neutral gray until the analysis is ready.");
                                } else if let Some(prepared) = &prepared { ui.small(format!("{} directed links pass these filters (including offscreen links).", prepared.links.len())); }
                                else { ui.small("Updating the displayed link count and colors…"); }
                                previews_ui(ui, view.units, display, mode, view.threshold, prepared.map_or_else(|| ColorRange::from_values([]), |prepared| prepared.range));
                            });
                        });
                    if mode == LinkViewMode::ConnectivityPotential { display.potential_section_open = section.body_returned.is_some(); }
                    section.header_response.on_hover_text("Expand to edit this mode's colors and filters. Opening Link View Settings expands only the currently displayed mode. Sections can be opened independently.");
                }
            });
        });
    display.window_open = open;
    display.potential_section_open &= open;
}

fn reset_mode_hover(mode: LinkViewMode) -> &'static str {
    match mode {
        LinkViewMode::Fortuity => {
            "Restore this view's 1–500 mile range, 0 dB minimum margin, 500 mile / 30 dB score references, relative coloring and default palette. Other views and the global threshold stay unchanged."
        }
        LinkViewMode::ConnectivityPotential => {
            "Restore 0.50 credit per extra hop, minimum potential 0, high-color reference 100, relative coloring and the default palette. Other views and the global threshold stay unchanged."
        }
        LinkViewMode::Distance => {
            "Restore this view's distance/margin filters, 50 km fixed-color reference, relative coloring and default palette. Other views and the global threshold stay unchanged."
        }
        LinkViewMode::FadeMargin => {
            "Restore this view's distance/margin filters, 0/10/20 dB quality bands and default palette. Other views, coverage colors and the global threshold stay unchanged."
        }
        LinkViewMode::Hidden => "Hidden has no color or filter settings to reset.",
    }
}

fn mode_button(ui: &mut Ui, active: bool) -> egui::Response {
    ui.add(egui::Button::new(if active {"Using this view"} else {"Use this view"}).selected(active).frame(true))
        .on_hover_text("Apply this section's view to the map. The highlighted button identifies the active view. Editing another section does not switch the view; these display choices leave calculated results and routing unchanged.")
}

fn distance_input(
    ui: &mut Ui,
    units: UnitSystem,
    label: &str,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    tooltip: &str,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(label);
        let mut shown = units.distance_unit(*value);
        let response = ui
            .add(
                drag_value(&mut shown)
                    .range(units.distance_unit(*range.start())..=units.distance_unit(*range.end()))
                    .speed(0.1)
                    .max_decimals(3)
                    .suffix(format!(" {}", units.long_unit())),
            )
            .on_hover_text(tooltip);
        if response.changed() && shown.is_finite() {
            *value = units
                .meters_from_long_unit(shown)
                .clamp(*range.start(), *range.end());
        }
        ui.small(units.long_distance(*value));
    });
}

fn margin_input(
    ui: &mut Ui,
    label: &str,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    tooltip: &str,
) {
    ui.horizontal(|ui| {
        ui.label(label);
        let previous = *value;
        ui.add(drag_value(value).range(range).speed(0.5).suffix(" dB"))
            .on_hover_text(tooltip);
        if !value.is_finite() {
            *value = previous;
        }
    });
}

fn filters_ui(ui: &mut Ui, units: UnitSystem, settings: &mut ModeSettings) {
    ui.strong("Show links that satisfy all filters");
    distance_input(
        ui,
        units,
        "Minimum distance",
        &mut settings.min_distance_m,
        0.0..=settings.max_distance_m,
        "Shortest geographic endpoint-to-endpoint distance to draw, inclusive. Increase it to remove short local links. Applies only to this view mode; both endpoints may be offscreen.",
    );
    distance_input(
        ui,
        units,
        "Maximum distance",
        &mut settings.max_distance_m,
        settings.min_distance_m..=20_100_000.0,
        "Longest geographic endpoint-to-endpoint distance to draw, inclusive. Reduce it to focus on nearby links. This filter applies only to this view and is separate from a color or scoring reference.",
    );
    margin_input(
        ui,
        "Minimum fade margin",
        &mut settings.min_margin_db,
        -100.0..=200.0,
        "Filter displayed links by fade margin. The global minimum still applies, and lowering this value can't restore links dropped during calculation.",
    );
}

fn color_edit(ui: &mut Ui, label: &str, color: &mut Color32, tooltip: &str) {
    ui.horizontal(|ui| {
        let [r, g, b, _] = color.to_srgba_unmultiplied();
        let mut rgb = [r, g, b];
        if ui
            .color_edit_button_srgb(&mut rgb)
            .on_hover_text(tooltip)
            .changed()
        {
            *color = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
        }
        ui.label(label);
    });
}

fn colors_ui(ui: &mut Ui, units: UnitSystem, mode: LinkViewMode, settings: &mut ModeSettings) {
    ui.strong("Link colors");
    if mode == LinkViewMode::FadeMargin {
        ui.checkbox(&mut settings.smooth, "Smooth gradient instead of quality bands")
            .on_hover_text("Off: use four distinct quality colors. On: interpolate low → middle → high across the configured fade-margin scale. This only changes link styling, independently of coverage colors.");
        margin_input(
            ui,
            "Low-color boundary",
            &mut settings.color_min_db,
            -100.0..=(settings.color_max_db - 0.1),
            "Fade margin at the low end of the color scale. In banded mode, links at or below this value use the low color; links above it start in the marginal band. Does not filter links.",
        );
        margin_input(
            ui,
            "High-color boundary",
            &mut settings.color_max_db,
            (settings.color_min_db + 0.1)..=200.0,
            "Fade margin at the high end of the color scale. In banded mode, good links start here, fair links start halfway between the two endpoints, and marginal links fall below that midpoint. Does not change the radio model or calculated link margins.",
        );
        ui.small(format!(
            "Fair band begins at {:.1} dB.",
            (settings.color_min_db + settings.color_max_db) * 0.5
        ));
    } else {
        ui.checkbox(&mut settings.relative, "Stretch colors across links passing these filters")
            .on_hover_text("On: lowest displayed network value uses the low color and highest uses the high color; offscreen links count, hidden-node links do not. A single value uses the low color. Colors may change when links or filters change. Off: use a fixed scale for stable comparisons across networks.");
        if !settings.relative && mode == LinkViewMode::Distance {
            distance_input(
                ui,
                units,
                "Distance at high color",
                &mut settings.distance_full_scale_m,
                1.0..=20_100_000.0,
                "Fixed distance color scale: zero uses the low color, half this distance uses the middle color, and this distance or longer uses the high color. Does not limit visible distance.",
            );
        }
        if !settings.relative && mode == LinkViewMode::Fortuity {
            ui.small("Fixed score scale: 0 = low color, 0.5 = middle, 1 = high.");
        }
    }
    let low_hover = match mode {
        LinkViewMode::Fortuity => {
            "Color for a low length × margin score. This may mean short distance, low fade margin, or both."
        }
        LinkViewMode::ConnectivityPotential => {
            "Color for low balanced connectivity support. An isolated pair scores 1. This score describes nearby network connections, not radio strength."
        }
        LinkViewMode::Distance => {
            "Color for the shortest displayed paths, or for zero distance with a fixed scale. Low means short, not weak."
        }
        _ => "Color for fade margins at or below the low endpoint of the scale.",
    };
    color_edit(ui, "Low", &mut settings.low, low_hover);
    if mode == LinkViewMode::FadeMargin && !settings.smooth {
        color_edit(
            ui,
            "Marginal",
            &mut settings.marginal,
            "Choose the color for margins above the low cutoff and below the fair-band midpoint.",
        );
    }
    color_edit(
        ui,
        if mode == LinkViewMode::FadeMargin {
            "Middle / fair"
        } else {
            "Middle"
        },
        &mut settings.middle,
        if mode == LinkViewMode::FadeMargin {
            "Choose the fair-link band color, or the midpoint of a smooth fade-margin gradient."
        } else {
            "Choose the gradient's midpoint color, halfway between Low and High. This changes only the palette, leaving scores and filters unchanged."
        },
    );
    color_edit(
        ui,
        if mode == LinkViewMode::FadeMargin {
            "High / good"
        } else {
            "High"
        },
        &mut settings.high,
        match mode {
            LinkViewMode::ConnectivityPotential => {
                "Color for high balanced connection support. Relative coloring uses this for the largest displayed potential, even if all scores are small; fixed coloring uses Potential at high color."
            }
            LinkViewMode::Fortuity => {
                "Color for a high length × margin score. Fixed coloring reaches High at score 1; relative coloring reaches it at the largest displayed score, even if all scores are small."
            }
            LinkViewMode::Distance => {
                "Color for long paths. Fixed coloring reaches High at Distance at high color; relative coloring reaches it at the longest path passing the filters."
            }
            _ => {
                "Color for margins at or above the configured high endpoint, or the high end of the smooth fade-margin gradient."
            }
        },
    );
}

fn potential_ui(ui: &mut Ui, settings: &mut ModeSettings, retention: &mut f64) {
    ui.strong("Recursive connectivity on both sides");
    let previous = *retention;
    ui.add(super::slider(retention,0.0..=1.0).text("Credit retained per extra hop"))
        .on_hover_text("Set how much distant connections count toward a link's score. At 0, only direct connections count. At 1, every reached connection counts equally.");
    if !retention.is_finite() {
        *retention = previous;
    }
    ui.horizontal(|ui| {
        ui.label("Minimum potential score");
        let previous = settings.minimum_score;
        ui.add(
            drag_value(&mut settings.minimum_score)
                .range(0.0..=1e9)
                .speed(0.5),
        )
        .on_hover_text(
            "Show links at or above this connectivity score. This filters the map display only.",
        );
        if !settings.minimum_score.is_finite() {
            settings.minimum_score = previous;
        }
    });
    if !settings.relative {
        ui.horizontal(|ui| {
            ui.label("Potential at high color");
            let previous=settings.score_full_scale;
            ui.add(drag_value(&mut settings.score_full_scale).range(1.0..=1e9).speed(1.0))
                .on_hover_text("Set the score that reaches the high color. The middle color is at half this value. Link visibility stays the same.");
            if !settings.score_full_scale.is_finite() { settings.score_full_scale=previous; }
        });
    }
    ui.small("Uses enabled, non-hidden radio nodes and two-way links passing the global margin floor. Per-view filters and selection do not change the analysis graph; changing the global margin floor does.");
    ui.small("Remove the tested connection; BFS from each end. Assign each other connection to the nearer end, splitting equal-distance ties. Count each logical connection once, with hop discount. Each side starts at 1; score = 2 × left × right / (left + right).");
    ui.small("High values mean rich connectivity on both sides. This opportunity heuristic does not measure newly served people, construction cost, or the benefit of activating a redundant link.");
}

fn fortuity_ui(ui: &mut Ui, units: UnitSystem, scale: &mut FortuityScale) {
    ui.strong("Fortuity score references");
    distance_input(
        ui,
        units,
        "Full distance credit",
        &mut scale.distance_m,
        1.0..=20_100_000.0,
        "Distance that earns full length credit. Distance credit = distance / this reference, clamped to 0–1. Longer links tie on this factor. This is a scoring reference, separate from the maximum-distance filter.",
    );
    margin_input(
        ui,
        "Full fade-margin credit",
        &mut scale.margin_db,
        0.1..=200.0,
        "Positive fade margin that earns full strength credit. Margin credit = margin / this reference, clamped to 0–1. Zero or negative margins earn zero credit. The dB value is used directly as a display heuristic, not converted into a probability or linear power.",
    );
    ui.small("Score = clamp(distance / distance reference, 0–1) × clamp(fade margin / margin reference, 0–1).");
    ui.small("A ranking heuristic, not terrain difficulty, availability, or a reliability probability. Saturated factors tie; equal products can describe different links.");
}

fn sample(ui: &mut Ui, color: Color32, text: String) {
    ui.horizontal_wrapped(|ui| {
        let (rect, response) = ui.allocate_exact_size(egui::vec2(86.0, 20.0), egui::Sense::hover());
        let start = egui::pos2(rect.left() + 3.0, rect.center().y);
        let end = egui::pos2(rect.right() - 3.0, rect.center().y);
        for (width, color) in [(5.0, Color32::from_black_alpha(150)), (3.0, color)] {
            ui.painter().line_segment([start, end], egui::Stroke::new(width, color));
            ui.painter().line_segment([rect.center(), rect.center() + egui::vec2(-7.0, -6.0)], egui::Stroke::new(width, color));
        }
        response.on_hover_text("Illustrative link colored by the same settings and filtered-network scale as the map. The line length is a swatch, not a geographic distance; this does not create or evaluate a network link.");
        ui.label(text);
    });
}

fn previews_ui(
    ui: &mut Ui,
    units: UnitSystem,
    display: &LinkDisplaySettings,
    mode: LinkViewMode,
    global_min: f64,
    range: ColorRange,
) {
    let settings = display.mode(mode);
    ui.strong("Color examples");
    if mode == LinkViewMode::ConnectivityPotential {
        for (label, score) in [
            ("Isolated pair", 1.0),
            ("Two hubs: 99 leaves each + tested link", 100.0),
        ] {
            sample(
                ui,
                display.potential_color(Some(score), range),
                format!("{label}: potential {score:.0}"),
            );
        }
        ui.small("Examples show the score scale; the minimum-score filter can hide these examples' equivalent real links.");
    } else if mode == LinkViewMode::Fortuity {
        let margin = settings.min_margin_db.max(global_min);
        let strong = display.fortuity_scale.margin_db.max(margin);
        let long = display
            .fortuity_scale
            .distance_m
            .clamp(settings.min_distance_m, settings.max_distance_m);
        for (label, distance, margin) in [
            ("At minimum distance", settings.min_distance_m, strong),
            ("At minimum fade margin", long, margin),
        ] {
            sample(
                ui,
                display.color(mode, distance, margin, range),
                format!(
                    "{label}: {}, {margin:.1} dB → score {:.3}",
                    units.long_distance(distance),
                    display.fortuity_scale.score(distance, margin)
                ),
            );
        }
        ui.small("Each example just meets one filter, while the other variable uses its full-credit reference where the filters allow it. The color scale still uses real links only.");
    } else if mode == LinkViewMode::Distance {
        for distance in [
            settings.min_distance_m,
            settings
                .distance_full_scale_m
                .clamp(settings.min_distance_m, settings.max_distance_m),
        ] {
            sample(
                ui,
                display.color(
                    mode,
                    distance,
                    settings.min_margin_db.max(global_min),
                    range,
                ),
                units.long_distance(distance),
            );
        }
    } else {
        for margin in [
            settings.color_min_db,
            (settings.color_min_db + settings.color_max_db) * 0.5,
            settings.color_max_db,
        ] {
            sample(
                ui,
                display.color(mode, 0.0, margin, range),
                format!("{margin:.1} dB fade margin (color scale sample)"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    fn text_in_shapes(shapes: &[egui::epaint::ClippedShape]) -> String {
        fn append(shape: &egui::Shape, text: &mut String) {
            match shape {
                egui::Shape::Text(shape) => {
                    text.push_str(&shape.galley.job.text);
                    text.push('\n');
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        append(shape, text);
                    }
                }
                _ => {}
            }
        }
        let mut text = String::new();
        for shape in shapes {
            append(&shape.shape, &mut text);
        }
        text
    }

    #[test]
    fn view_buttons_paint_a_frame_even_when_the_theme_disables_default_button_frames() {
        let ctx = egui::Context::default();
        ctx.global_style_mut(|style| style.visuals.button_frame = false);
        let mut rects = Vec::new();
        let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            rects.clear();
            rects.push(mode_button(ui, false).rect);
            rects.push(mode_button(ui, true).rect);
        });
        for rect in rects {
            assert!(output.shapes.iter().any(|shape|matches!(&shape.shape,egui::Shape::Rect(painted) if painted.rect==rect && painted.fill.a()>0)),"button {rect:?} needs a visible background/frame");
        }
    }

    #[test]
    fn reopening_expands_only_the_current_mode_and_rendering_preserves_values() {
        let ctx = egui::Context::default();
        ctx.global_style_mut(|style| style.animation_time = 0.0);
        let mesh = crate::graph::routing::MeshNetwork::new();
        let mut display = LinkDisplaySettings::default();
        display.fortuity.min_distance_m = 1_234.567_89;
        display.fortuity_scale.distance_m = 54_321.123_45;
        for (next_mode, _) in MODES {
            let mut mode = next_mode;
            display.window_open = true;
            display.reset_sections = true;
            let mut output = None;
            for _ in 0..5 {
                output = Some(ctx.run_test_frame(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1_200.0, 1_400.0),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        show_window(
                            ui,
                            &mut display,
                            LinkViewContext {
                                mode: &mut mode,
                                mesh: &mesh,
                                units: UnitSystem::UsCustomary,
                                threshold: 0.0,
                                advanced_viewport: true,
                                moving_node: false,
                                scores: None,
                                retention: 0.5,
                            },
                        )
                    },
                ));
            }
            let text = text_in_shapes(&output.expect("rendered window").shapes);
            for (_, name) in MODES {
                assert!(text.contains(name), "missing section {name}: {text}");
            }
            assert_eq!(
                text.contains("Fortuity score references"),
                mode == LinkViewMode::Fortuity,
                "{text}"
            );
            assert_eq!(
                text.contains("Recursive connectivity on both sides"),
                mode == LinkViewMode::ConnectivityPotential,
                "{text}"
            );
            assert_eq!(
                text.contains("Smooth gradient instead"),
                mode == LinkViewMode::FadeMargin,
                "{text}"
            );
            assert!(
                !text.contains("Distance at high color"),
                "relative Distance has no fixed-scale editor"
            );
            assert_eq!(
                text.contains("No colors or filters apply"),
                mode == LinkViewMode::Hidden,
                "{text}"
            );
            assert!(text.contains("Guide"), "guide button should be present");
            assert!(
                text.contains("Using this view"),
                "active mode needs a clear button label"
            );
            assert_eq!(
                text.contains("Minimum distance"),
                matches!(
                    mode,
                    LinkViewMode::FadeMargin | LinkViewMode::Distance | LinkViewMode::Fortuity
                ),
                "{text}"
            );
            assert_eq!(
                text.contains("Minimum fade margin"),
                matches!(
                    mode,
                    LinkViewMode::FadeMargin | LinkViewMode::Distance | LinkViewMode::Fortuity
                ),
                "{text}"
            );
            if mode == LinkViewMode::Fortuity {
                assert!(text.contains("At minimum distance"), "{text}");
                assert!(text.contains("At minimum fade margin"), "{text}");
            }
            assert_eq!(display.fortuity.min_distance_m, 1_234.567_89);
            assert_eq!(display.fortuity_scale.distance_m, 54_321.123_45);
            display.window_open = false;
        }
    }
}
