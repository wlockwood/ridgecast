//! The study's results in the dialog: a lower/higher summary and one chart per measure.

use std::ops::RangeInclusive;

use eframe::egui;
use egui_plot::{Corner, GridInput, GridMark, HoverPosition, Legend, Line, Plot, Points};

use super::links::LinkTotal;
use super::trackers::{CoverageSample, PopulationTotal};
use crate::app::coverage_stats::people;
use crate::app::units::UnitSystem;

/// Charts never shrink below this; the window scrolls instead.
const MIN_CHART_HEIGHT: f32 = 150.0;
/// Common width of the y axes, so stacked charts line up.
const Y_AXIS_WIDTH: f32 = 52.0;
/// Wanted distance in points between labeled grid lines.
const X_LABEL_SPACING: f64 = 80.0;
const Y_LABEL_SPACING: f64 = 32.0;

const AREA_COLOR: egui::Color32 = egui::Color32::from_rgb(0, 160, 90);
const POPULATION_COLOR: egui::Color32 = egui::Color32::from_rgb(80, 150, 230);
const RADIOS_COLOR: egui::Color32 = egui::Color32::from_rgb(230, 160, 40);
const TWO_WAY_COLOR: egui::Color32 = egui::Color32::from_rgb(190, 110, 220);

/// Draws the summary, then charts that share the window's remaining height.
pub(super) fn show(ui: &mut egui::Ui, samples: &[CoverageSample], units: UnitSystem) {
    let [first, .., last] = samples else {
        return;
    };
    summary(ui, first, last, units);
    charts(ui, samples, units);
}

fn area_text(units: UnitSystem, square_kilometers: f64) -> String {
    let unit = match units {
        UnitSystem::Metric => "km²",
        UnitSystem::UsCustomary => "mi²",
    };
    format!("{:.2} {unit}", units.area_unit(square_kilometers))
}

fn population_text(total: Option<PopulationTotal>) -> String {
    match total {
        Some(total) if total.partial => format!("{} (partial)", people(total.people)),
        Some(total) => people(total.people),
        None => "Unavailable".to_string(),
    }
}

/// `+value` or `−value`, with `format` applied to the magnitude.
fn signed(change: f64, format: impl Fn(f64) -> String) -> String {
    let sign = if change < 0.0 { "−" } else { "+" };
    format!("{sign}{}", format(change.abs()))
}

fn summary(ui: &mut egui::Ui, first: &CoverageSample, last: &CoverageSample, units: UnitSystem) {
    egui::Grid::new("height_study_summary")
        .striped(true)
        .num_columns(4)
        .show(ui, |ui| {
            ui.label("");
            for sample in [first, last] {
                ui.strong(format!(
                    "{:.1} {}",
                    units.height_unit(sample.height_m),
                    units.short_unit()
                ));
            }
            ui.strong("Change");
            ui.end_row();

            let mut row = |name: &str, help: &str, values: [String; 3]| {
                ui.label(name).on_hover_text(help);
                for value in values {
                    ui.label(value);
                }
                ui.end_row();
            };
            row(
                "Covered area",
                "Modeled area meeting the SNR threshold, over cells with terrain at every height.",
                [
                    area_text(units, first.area_km2),
                    area_text(units, last.area_km2),
                    signed(last.area_km2 - first.area_km2, |value| {
                        area_text(units, value)
                    }),
                ],
            );
            if let (Some(a), Some(b)) = (first.two_way, last.two_way) {
                row(
                    "Two-way area",
                    "Covered area from which the receiver can also reach the transmitter.",
                    [
                        area_text(units, a.area_km2),
                        area_text(units, b.area_km2),
                        signed(b.area_km2 - a.area_km2, |value| area_text(units, value)),
                    ],
                );
            }
            if first.population.is_some() || last.population.is_some() {
                row(
                    "Population",
                    "WorldPop 2020 estimate of people in the covered cells. Partial means some covered cells lie outside every loaded raster.",
                    [
                        population_text(first.population),
                        population_text(last.population),
                        first.population.zip(last.population).map_or_else(
                            || "—".to_string(),
                            |(a, b)| signed(b.people.round() - a.people.round(), people),
                        ),
                    ],
                );
            }
            if let (Some(a), Some(b)) = (first.links, last.links) {
                let count = |from: usize, to: usize| {
                    [
                        from.to_string(),
                        to.to_string(),
                        signed(to as f64 - from as f64, |value| format!("{value:.0}")),
                    ]
                };
                row(
                    "Linked radios",
                    "Other enabled, visible radios with a link to or from this transmitter that meets the SNR threshold.",
                    count(a.radios, b.radios),
                );
                row(
                    "Two-way links",
                    "Radios whose link meets the SNR threshold in both directions.",
                    count(a.two_way, b.two_way),
                );
            }
        });
}

/// One measure plotted against antenna height.
struct Chart<'a> {
    id: &'static str,
    y_label: String,
    /// Counts get whole-number grid lines.
    whole: bool,
    help: &'static str,
    series: Vec<(&'static str, egui::Color32, Vec<[f64; 2]>)>,
    /// Hover text value, in the measure's own units.
    hover: Box<dyn Fn(f64) -> String + 'a>,
}

fn chart_list<'a>(samples: &[CoverageSample], units: UnitSystem) -> Vec<Chart<'a>> {
    let points = |value: &dyn Fn(&CoverageSample) -> Option<f64>| -> Vec<[f64; 2]> {
        samples
            .iter()
            .filter_map(|sample| Some([units.height_unit(sample.height_m), value(sample)?]))
            .collect()
    };
    let area_unit = match units {
        UnitSystem::Metric => "km²",
        UnitSystem::UsCustomary => "mi²",
    };
    let mut charts = vec![Chart {
        id: "height_study_covered_area",
        y_label: format!("Covered area ({area_unit})"),
        whole: false,
        help: "Modeled area meeting the SNR threshold at each calculated antenna height. Cells unavailable at any height are excluded from every chart point.",
        series: vec![(
            "Covered area",
            AREA_COLOR,
            points(&|sample| Some(units.area_unit(sample.area_km2))),
        )],
        hover: Box::new(move |value| units.area(units.square_kilometers_from_area_unit(value))),
    }];
    let both_ways = points(&|sample| sample.two_way.map(|total| units.area_unit(total.area_km2)));
    if !both_ways.is_empty() {
        charts[0]
            .series
            .push(("Two-way area", TWO_WAY_COLOR, both_ways));
    }
    let population = points(&|sample| sample.population.map(|total| total.people));
    if !population.is_empty() {
        charts.push(Chart {
            id: "height_study_population",
            y_label: "Population".to_string(),
            whole: true,
            help: "WorldPop 2020 estimate of people in the covered cells at each calculated antenna height.",
            series: vec![("Population", POPULATION_COLOR, population)],
            hover: Box::new(|value| format!("{} people", people(value))),
        });
    }
    let links = |value: fn(LinkTotal) -> usize| {
        points(&move |sample| sample.links.map(|total| value(total) as f64))
    };
    let radios = links(|total| total.radios);
    if !radios.is_empty() {
        charts.push(Chart {
            id: "height_study_links",
            y_label: "Links".to_string(),
            whole: true,
            help: "Radios linked with this transmitter at each calculated antenna height, in either direction and in both.",
            series: vec![
                ("Linked radios", RADIOS_COLOR, radios),
                ("Two-way", TWO_WAY_COLOR, links(|total| total.two_way)),
            ],
            hover: Box::new(|value| format!("{value:.0}")),
        });
    }
    charts
}

fn charts(ui: &mut egui::Ui, samples: &[CoverageSample], units: UnitSystem) {
    let charts = chart_list(samples, units);
    let count = charts.len() as f32;
    // The room left below the summary, so resizing the window resizes the charts.
    let spacing = ui.spacing().item_spacing.y;
    let height = ((ui.available_height() - spacing * count) / count)
        .floor()
        .max(MIN_CHART_HEIGHT);
    let height_unit = units.short_unit();
    for (index, chart) in charts.into_iter().enumerate() {
        let hover = chart.hover;
        let mut plot = Plot::new(chart.id)
            .height(height)
            .y_axis_label(chart.y_label)
            .y_axis_min_width(Y_AXIS_WIDTH)
            .x_grid_spacer(|input| nice_grid(input, X_LABEL_SPACING, false))
            .y_grid_spacer({
                let whole = chart.whole;
                move |input| nice_grid(input, Y_LABEL_SPACING, whole)
            })
            .x_axis_formatter(axis_number)
            .y_axis_formatter(axis_number)
            .include_y(0.0)
            .label_formatter(move |position| match position {
                HoverPosition::NearDataPoint {
                    plot_name,
                    position,
                    ..
                } => Some(format!(
                    "{plot_name}\n{}\n{}",
                    units.height(units.meters_from_short_unit(position.x)),
                    hover(position.y)
                )),
                HoverPosition::Elsewhere { .. } => None,
            })
            .allow_drag(false)
            .allow_zoom(false)
            .allow_scroll(false)
            .allow_boxed_zoom(false);
        // Only the bottom chart names the shared axis, leaving the others more room.
        if index + 1 == count as usize {
            plot = plot.x_axis_label(format!("Antenna height ({height_unit})"));
        }
        if chart.series.len() > 1 {
            // The curves rise with height, so the top left is the corner they leave free.
            plot = plot.legend(Legend::default().position(Corner::LeftTop));
        }
        plot.show(ui, |plot_ui| {
            for (name, color, points) in chart.series {
                plot_ui.line(Line::new(name, points.clone()).color(color));
                plot_ui.points(Points::new(name, points).color(color).radius(2.5));
            }
        })
        .response
        .on_hover_text(chart.help);
    }
}

/// Grid lines at 1, 2 or 5 times a power of ten, labeled about `label_spacing` points apart.
///
/// egui_plot's default grid only steps by powers of ten, which can leave a single labeled line.
fn nice_grid(input: GridInput, label_spacing: f64, whole: bool) -> Vec<GridMark> {
    /// `base_step_size` spans this many points (the plot's minimum grid spacing).
    const BASE_POINTS: f64 = 8.0;
    /// Bounds the work if a degenerate range slips through.
    const MAX_MARKS: f64 = 1_000.0;
    let (low, high) = input.bounds;
    let wanted = input.base_step_size.abs() * label_spacing / BASE_POINTS;
    if !(wanted.is_finite() && wanted > 0.0 && low.is_finite() && high.is_finite()) {
        return Vec::new();
    }
    let magnitude = 10f64.powf(wanted.log10().floor());
    let mut major = [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .map(|factor| factor * magnitude)
        .find(|step| *step >= wanted)
        .unwrap_or(10.0 * magnitude);
    if whole {
        major = major.max(1.0);
    }
    // Unlabeled lines between the labeled ones.
    let minor = if whole && major < 5.0 {
        major
    } else {
        major / 5.0
    };
    let (start, end) = ((low / minor).ceil(), (high / minor).floor());
    if !(end - start >= 0.0 && end - start <= MAX_MARKS) {
        return Vec::new();
    }
    (0..=(end - start) as i64)
        .map(|offset| {
            let index = start as i64 + offset;
            let labeled = minor == major || index % 5 == 0;
            GridMark {
                value: index as f64 * minor,
                step_size: if labeled { major } else { minor },
            }
        })
        .collect()
}

/// A short tick label: units belong to the axis title. An axis reaching large values is
/// abbreviated as a whole, so its labels share one suffix.
fn axis_number(mark: GridMark, range: &RangeInclusive<f64>) -> String {
    let largest = range.start().abs().max(range.end().abs());
    let (divisor, suffix) = if mark.value == 0.0 {
        (1.0, "")
    } else if largest >= 1e6 {
        (1e6, "M")
    } else if largest >= 1e4 {
        (1e3, "k")
    } else {
        (1.0, "")
    };
    let (scaled, step) = (mark.value / divisor, mark.step_size / divisor);
    let decimals = if step > 0.0 && step < 1.0 {
        (-step.log10()).ceil().clamp(0.0, 4.0) as usize
    } else {
        0
    };
    format!("{scaled:.decimals$}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    fn labels(bounds: (f64, f64), points: f64, spacing: f64, whole: bool) -> Vec<String> {
        let base_step_size = (bounds.1 - bounds.0) / points * 8.0;
        let marks = nice_grid(
            GridInput {
                bounds,
                base_step_size,
            },
            spacing,
            whole,
        );
        let major = marks.iter().map(|mark| mark.step_size).fold(0.0, f64::max);
        marks
            .into_iter()
            .filter(|mark| mark.step_size == major)
            .map(|mark| axis_number(mark, &(bounds.0..=bounds.1)))
            .collect()
    }

    #[test]
    fn short_charts_still_get_several_labeled_lines() {
        // The reported case: heights 6–40 ft and areas up to about 200 mi² in a small chart.
        assert_eq!(
            labels((0.0, 215.0), 150.0, Y_LABEL_SPACING, false),
            ["0", "50", "100", "150", "200"]
        );
        assert_eq!(
            labels((4.3, 41.7), 850.0, X_LABEL_SPACING, false),
            ["5", "10", "15", "20", "25", "30", "35", "40"]
        );
        assert_eq!(
            labels((0.0, 3.0), 150.0, Y_LABEL_SPACING, true),
            ["0", "1", "2", "3"]
        );
        assert_eq!(
            labels((0.0, 45_000.0), 150.0, Y_LABEL_SPACING, true),
            ["0", "10k", "20k", "30k", "40k"]
        );
        // One suffix for the whole axis, not "5000" beside "10k".
        assert_eq!(
            labels((0.0, 17_000.0), 170.0, Y_LABEL_SPACING, true),
            ["0", "5k", "10k", "15k"]
        );
    }

    #[test]
    fn degenerate_axis_ranges_draw_no_grid() {
        for input in [
            GridInput {
                bounds: (0.0, 1.0),
                base_step_size: 0.0,
            },
            GridInput {
                bounds: (f64::NEG_INFINITY, 1.0),
                base_step_size: 1.0,
            },
            GridInput {
                bounds: (0.0, 1e12),
                base_step_size: 1e-3,
            },
        ] {
            assert!(nice_grid(input, 80.0, false).is_empty());
        }
    }

    fn samples() -> Vec<CoverageSample> {
        (0..18)
            .map(|step| CoverageSample {
                height_m: 1.8 + f64::from(step) * 0.6,
                area_km2: 170.0 + f64::from(step) * 20.0,
                population: Some(PopulationTotal {
                    people: 1_000.0 * f64::from(step),
                    partial: false,
                }),
                links: Some(LinkTotal {
                    radios: step as usize / 3,
                    two_way: step as usize / 4,
                }),
                two_way: None,
            })
            .collect()
    }

    struct DrawnText {
        text: String,
        rect: egui::Rect,
        clip: egui::Rect,
    }

    /// Draws the real study window around the results and returns its rect, plus every text
    /// shape drawn, after `events` have been applied one per frame.
    fn run_window(
        ctx: &egui::Context,
        events: Vec<Vec<egui::Event>>,
    ) -> (egui::Rect, Vec<DrawnText>) {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 1000.0));
        let samples = samples();
        let mut rect = egui::Rect::NOTHING;
        let mut texts = Vec::new();
        for events in events {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let output = ctx.run_test_frame(input, |root| {
                let mut open = true;
                if let Some(window) =
                    super::super::study_window(root.ctx(), &mut open).show(root.ctx(), |ui| {
                        crate::app::ui::window_layout::scrolling_body(ui, |ui| {
                            show(ui, &samples, UnitSystem::UsCustomary);
                        });
                    })
                {
                    rect = window.response.rect;
                }
            });
            texts = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(DrawnText {
                        text: text.galley.text().to_string(),
                        rect: text.visual_bounding_rect(),
                        clip: shape.clip_rect,
                    }),
                    _ => None,
                })
                .collect();
        }
        (rect, texts)
    }

    fn idle(frames: usize) -> Vec<Vec<egui::Event>> {
        vec![Vec::new(); frames]
    }

    fn drag(from: egui::Pos2, to: egui::Pos2) -> Vec<Vec<egui::Event>> {
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let mut frames = vec![
            vec![egui::Event::PointerMoved(from)],
            vec![button(from, true)],
            vec![egui::Event::PointerMoved(from + (to - from) * 0.5)],
            vec![egui::Event::PointerMoved(to)],
            vec![button(to, false)],
        ];
        frames.extend(idle(6));
        frames
    }

    #[test]
    fn study_window_resizes_in_both_directions_without_creeping() {
        let ctx = egui::Context::default();
        let (start, _) = run_window(&ctx, idle(8));
        let (settled, _) = run_window(&ctx, idle(20));
        assert_eq!(start.size(), settled.size(), "the window grows on its own");

        let corner = settled.right_bottom() - egui::vec2(1.0, 1.0);
        let (larger, _) = run_window(&ctx, drag(corner, corner + egui::vec2(220.0, 90.0)));
        assert!(
            larger.width() > settled.width() + 150.0 && larger.height() > settled.height() + 50.0,
            "grow: {settled:?} -> {larger:?}"
        );
        let corner = larger.right_bottom() - egui::vec2(1.0, 1.0);
        let (smaller, _) = run_window(&ctx, drag(corner, corner - egui::vec2(350.0, 300.0)));
        assert!(
            smaller.width() < larger.width() - 250.0 && smaller.height() < larger.height() - 200.0,
            "shrink: {larger:?} -> {smaller:?}"
        );
        let (settled, _) = run_window(&ctx, idle(20));
        assert_eq!(smaller.size(), settled.size(), "the window grows back");
    }

    #[test]
    fn chart_labels_are_whole_and_inside_the_window() {
        let ctx = egui::Context::default();
        let (window, texts) = run_window(&ctx, idle(8));
        let ticks: Vec<_> = texts
            .iter()
            .filter(|drawn| {
                drawn
                    .text
                    .trim_end_matches(['k', 'M'])
                    .parse::<f64>()
                    .is_ok()
            })
            .filter(|drawn| drawn.rect.intersects(drawn.clip))
            .collect();
        assert!(ticks.len() >= 20, "too few tick labels: {}", ticks.len());
        for drawn in ticks {
            let allowed = window.intersect(drawn.clip).expand(1.0);
            // Rows may scroll out of view vertically; sideways there is no scrolling.
            assert!(
                drawn.rect.left() >= allowed.left() && drawn.rect.right() <= allowed.right(),
                "{:?} at {:?} is cut off by {allowed:?}",
                drawn.text,
                drawn.rect
            );
        }
    }
}
