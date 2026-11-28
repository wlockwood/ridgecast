use super::plot::ProfileFrame;
use super::{ProfileMark, mark_style};
use crate::app::units::UnitSystem;
use crate::graph::models::HeightReference;
use crate::link_profile::{ProfileEndpoint, ProfileGeometry};

pub(crate) fn reference_label(reference: HeightReference) -> &'static str {
    match reference {
        HeightReference::Ground => "above ground",
        HeightReference::Surface => "above surface",
    }
}

pub(crate) fn primary_height(units: UnitSystem, meters: f64) -> String {
    format!("{:.1} {}", units.height_unit(meters), units.short_unit())
}

pub(crate) fn primary_distance(units: UnitSystem, meters: f64) -> String {
    let value = units.distance_unit(meters);
    if meters.abs() < 1_000.0 && units == UnitSystem::Metric {
        format!("{meters:.0} m")
    } else if meters.abs() < UnitSystem::METERS_PER_MILE && units == UnitSystem::UsCustomary {
        format!("{:.0} ft", meters / UnitSystem::METERS_PER_FOOT)
    } else {
        format!("{value:.2} {}", units.long_unit())
    }
}
pub(crate) fn show_endpoint_captions(
    ui: &mut egui::Ui,
    endpoints: &[ProfileEndpoint; 2],
    units: UnitSystem,
) {
    let (stacked, card_width) =
        endpoint_card_layout(ui.available_width(), ui.spacing().item_spacing.x);
    let cards = |ui: &mut egui::Ui| {
        for (i, end) in endpoints.iter().enumerate() {
            let (letter, mark) = if i == 0 {
                ("A", ProfileMark::EndpointA)
            } else {
                ("B", ProfileMark::EndpointB)
            };
            let style = mark_style(mark);
            egui::Frame::group(ui.style())
                .fill(ui.visuals().faint_bg_color)
                .stroke(egui::Stroke::new(1.0, style.color.gamma_multiply(0.65)))
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    let content_width = (card_width - 18.0).max(0.0);
                    ui.set_width(content_width);
                    let height_text = format!(
                        "{} {}",
                        primary_height(units, end.configured_height_m()),
                        reference_label(end.height_reference())
                    );
                    let body_font = ui.style().text_styles[&egui::TextStyle::Body].clone();
                    let height_width = ui.fonts_mut(|fonts| {
                        fonts
                            .layout_no_wrap(
                                height_text.clone(),
                                body_font,
                                ui.visuals().text_color(),
                            )
                            .size()
                            .x
                    });
                    let single_row = content_width >= height_width + 160.0;
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        ui.horizontal(|ui| {
                            egui::Frame::NONE
                                .fill(style.color.gamma_multiply(0.18))
                                .corner_radius(egui::CornerRadius::same(4))
                                .inner_margin(egui::Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(letter)
                                            .strong()
                                            .color(style.color),
                                    );
                                });
                            let reserved = if single_row {
                                height_width + 52.0
                            } else {
                                42.0
                            };
                            let name_width = (content_width - reserved).max(0.0);
                            let name_font = egui::FontId::proportional(15.0);
                            let name = truncate_marker_name(
                                ui,
                                &end.node.name,
                                name_width,
                                name_font.clone(),
                            );
                            ui.add(
                                egui::Label::new(egui::RichText::new(name).font(name_font).strong())
                                    .wrap(),
                            );
                            if single_row {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(egui::RichText::new(&height_text).weak());
                                    },
                                );
                            }
                        });
                        if !single_row {
                            ui.label(egui::RichText::new(height_text).weak());
                        }
                    });
                })
                .response
                .on_hover_text(if crate::app::ui::interface_level::shows(
                    crate::app::InterfaceLevel::Advanced,
                ) {
                    format!(
                        "{letter} · {}\nConfigured mounting height: {} {}\nGround: {}\nSurface: {}\nAntenna elevation: {}",
                        end.node.name,
                        units.height(end.configured_height_m()),
                        reference_label(end.height_reference()),
                        units.height(end.ground_m),
                        units.height(end.surface_m),
                        units.height(end.antenna_m)
                    )
                } else {
                    format!(
                        "{letter} · {}\nConfigured mounting height: {} {}\nGround: {}\nAntenna elevation: {}",
                        end.node.name,
                        units.height(end.configured_height_m()),
                        reference_label(end.height_reference()),
                        units.height(end.ground_m),
                        units.height(end.antenna_m)
                    )
                });
        }
    };
    if stacked {
        ui.vertical(|ui| cards(ui));
    } else {
        ui.horizontal(|ui| cards(ui));
    }
}

fn endpoint_card_layout(available_width: f32, item_spacing: f32) -> (bool, f32) {
    let width = available_width.max(0.0);
    if width < 430.0 {
        (true, width)
    } else {
        (false, (width - item_spacing) / 2.0)
    }
}
pub(crate) fn paint_endpoint_markers(
    ui: &egui::Ui,
    transform: &egui_plot::PlotTransform,
    frame: ProfileFrame,
    endpoints: &[ProfileEndpoint; 2],
) {
    let painter = ui.painter().with_clip_rect(*transform.frame());
    for (i, end) in endpoints.iter().enumerate() {
        let x = if i == 0 { 0. } else { frame.path_length_m };
        let point = transform
            .position_from_point(&egui_plot::PlotPoint::new(x, frame.ray_y(x, end.antenna_m)));
        if !transform.frame().contains(point) {
            continue;
        }
        let ground = transform.position_from_point(&egui_plot::PlotPoint::new(
            x,
            frame.terrain_y(x, end.ground_m),
        ));
        let style = mark_style(if i == 0 {
            ProfileMark::EndpointA
        } else {
            ProfileMark::EndpointB
        });
        painter.line_segment([ground, point], egui::Stroke::new(style.width, style.color));
        painter.add(egui::Shape::convex_polygon(
            vec![
                point + egui::vec2(0., -6.),
                point + egui::vec2(-5., 4.),
                point + egui::vec2(5., 4.),
            ],
            style.color,
            egui::Stroke::NONE,
        ));
        let left = i == 0;
        let anchor = if left {
            egui::Align2::LEFT_CENTER
        } else {
            egui::Align2::RIGHT_CENTER
        };
        let label_x = point.x + if left { 8.0 } else { -8.0 };
        let rect = *transform.frame();
        let mut available = if left {
            rect.right() - label_x
        } else {
            label_x - rect.left()
        };
        let other = &endpoints[1 - i];
        let other_x = if left { frame.path_length_m } else { 0. };
        let other_point = transform.position_from_point(&egui_plot::PlotPoint::new(
            other_x,
            frame.ray_y(other_x, other.antenna_m),
        ));
        if rect.contains(other_point) && (point.y - other_point.y).abs() < 20. {
            available = available.min((point.x - other_point.x).abs() * 0.5 - 12.);
        }
        let font = egui::FontId::proportional(12.0);
        let marker_name = format!("{} · {}", if left { "A" } else { "B" }, end.node.name);
        let label = truncate_marker_name(ui, &marker_name, available.max(0.0), font.clone());
        painter.text(
            egui::pos2(label_x, point.y),
            anchor,
            label,
            font,
            style.color,
        );
    }
}

fn truncate_marker_name(ui: &egui::Ui, name: &str, width: f32, font: egui::FontId) -> String {
    let fits = |text: &str| {
        let text = text.to_owned();
        let font = font.clone();
        let color = egui::Color32::WHITE;
        ui.fonts_mut(|fonts| fonts.layout_no_wrap(text, font, color).size().x <= width)
    };
    if fits(name) {
        return name.to_owned();
    }
    let chars = name.chars().collect::<Vec<_>>();
    let mut low = 0;
    let mut high = chars.len();
    while low < high {
        let middle = (low + high).div_ceil(2);
        let candidate = format!("{}…", chars[..middle].iter().collect::<String>());
        if fits(&candidate) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    if low == 0 {
        String::new()
    } else {
        format!("{}…", chars[..low].iter().collect::<String>())
    }
}
pub(crate) fn paint_sample_markers(
    ui: &egui::Ui,
    transform: &egui_plot::PlotTransform,
    frame: ProfileFrame,
    geometry: &ProfileGeometry,
    selected: Option<usize>,
) {
    let painter = ui.painter().with_clip_rect(*transform.frame());
    for (index, mark) in [
        (selected, ProfileMark::SelectedPoint),
        (
            geometry.limiting_gap_index,
            ProfileMark::LimitingObstruction,
        ),
    ] {
        let Some(sample) = index.and_then(|i| geometry.samples.get(i)) else {
            continue;
        };
        let point = transform.position_from_point(&egui_plot::PlotPoint::new(
            sample.distance_from_a_m,
            frame.terrain_y(sample.distance_from_a_m, sample.surface_m),
        ));
        if !transform.frame().contains(point) {
            continue;
        }
        let style = mark_style(mark);
        if mark == ProfileMark::SelectedPoint {
            painter.circle_filled(point, 4., style.color);
        } else {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    point + egui::vec2(0., -6.),
                    point + egui::vec2(6., 0.),
                    point + egui::vec2(0., 6.),
                    point + egui::vec2(-6., 0.),
                ],
                style.color,
                egui::Stroke::NONE,
            ));
        }
    }
}
pub(crate) fn sample_at_distance(geometry: &ProfileGeometry, distance_m: f64) -> Option<usize> {
    let samples = &geometry.samples;
    if !distance_m.is_finite()
        || samples.is_empty()
        || distance_m < 0.
        || distance_m > samples.last()?.distance_from_a_m
    {
        return None;
    }
    let next = samples.partition_point(|sample| sample.distance_from_a_m < distance_m);
    if next == 0 {
        Some(0)
    } else if next == samples.len()
        || distance_m - samples[next - 1].distance_from_a_m
            <= samples[next].distance_from_a_m - distance_m
    {
        Some(next - 1)
    } else {
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        endpoint_card_layout, primary_distance, primary_height, reference_label,
        truncate_marker_name,
    };
    use crate::app::test_frame::RunTestFrame;
    use crate::app::units::UnitSystem;
    use crate::graph::models::HeightReference;

    #[test]
    fn compact_readouts_use_the_preferred_unit() {
        assert_eq!(primary_height(UnitSystem::Metric, 3.048), "3.0 m");
        assert_eq!(primary_height(UnitSystem::UsCustomary, 3.048), "10.0 ft");
        assert_eq!(primary_distance(UnitSystem::Metric, 1_609.344), "1.61 km");
        assert_eq!(
            primary_distance(UnitSystem::UsCustomary, 1_609.344),
            "1.00 mi"
        );
    }

    #[test]
    fn compact_endpoint_reference_names_ground_and_surface() {
        assert_eq!(reference_label(HeightReference::Ground), "above ground");
        assert_eq!(reference_label(HeightReference::Surface), "above surface");
    }

    #[test]
    fn endpoint_cards_stay_within_available_width_at_wide_and_narrow_sizes() {
        for available in [900.0, 700.0, 320.0] {
            let item_spacing = 8.0;
            let (stacked, card_width) = endpoint_card_layout(available, item_spacing);
            if stacked {
                assert!(card_width <= available);
                assert!(available < 430.0);
            } else {
                assert!(2.0 * card_width + item_spacing <= available);
                assert!(available >= 430.0);
            }

            let ctx = egui::Context::default();
            let long_name = "A very long imported site name with a long unbroken identifier 12345678901234567890";
            ctx.run_test_frame(egui::RawInput::default(), |ui| {
                let title_width = (card_width - 62.0).max(0.0);
                let font = egui::FontId::proportional(17.0);
                let title = truncate_marker_name(ui, long_name, title_width, font.clone());
                let title_width_actual = ui.fonts_mut(|fonts| {
                    fonts
                        .layout_no_wrap(title, font, egui::Color32::WHITE)
                        .size()
                        .x
                });
                assert!(title_width_actual <= title_width + 0.1);
            });
        }
    }

    #[test]
    fn endpoint_captions_show_surface_reference_in_both_modes() {
        use crate::app::InterfaceLevel;
        use crate::app::ui::interface_level;
        use eframe::egui;

        let make_end = |id, name: &str| crate::link_profile::ProfileEndpoint {
            node: crate::graph::models::NodeProfile {
                id,
                name: name.into(),
                antenna_height_agl: Some(12.0),
                antenna_height_reference: Some(HeightReference::Surface),
                ..Default::default()
            }
            .resolve(None),
            ground_m: 100.0,
            surface_m: 115.0,
            antenna_m: 127.0,
        };
        let endpoints = [make_end(1, "Ridge A"), make_end(2, "Ridge B")];

        let render = |level: InterfaceLevel| -> Vec<String> {
            let ctx = egui::Context::default();
            let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
                interface_level::with_level(level, || {
                    super::show_endpoint_captions(ui, &endpoints, UnitSystem::Metric);
                });
            });
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect()
        };

        let basic_text = render(InterfaceLevel::Basic);
        assert!(
            basic_text
                .iter()
                .any(|label| label == "12.0 m above surface")
        );

        let adv_text = render(InterfaceLevel::Advanced);
        assert!(adv_text.iter().any(|l| l == "12.0 m above surface"));
    }
}
