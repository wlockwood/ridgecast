//! Active plot key and explicit layer controls for the Link Profile.

use egui::{Color32, Pos2, Rect, Stroke, Ui, Vec2};

use super::{
    ProfileLayer, ProfileLayers, ProfileLegendInput, ProfileMark, ProfileSymbol,
    SurfaceLegendEntry, mark_style,
};

/// One named mark in the plot key or layer controls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LegendEntry {
    pub label: String,
    pub mark: Option<ProfileMark>,
    pub surface_class: Option<u8>,
    pub enabled: bool,
    pub unavailable: bool,
}

/// Build the marks that are currently drawn, plus always-present endpoints and selected marks.
/// Layer controls use `layer_control_entries` so hidden layers remain discoverable there.
pub(crate) fn legend_entries(
    input: &ProfileLegendInput<'_>,
    layers: &ProfileLayers,
) -> Vec<LegendEntry> {
    let mut entries = Vec::new();
    add_active_entry(
        &mut entries,
        layers,
        "Ground terrain".into(),
        ProfileMark::Terrain,
        ProfileLayer::Terrain,
    );
    if layers.surface {
        entries.push(LegendEntry {
            label: "Obstacle surface".into(),
            mark: Some(ProfileMark::Terrain),
            surface_class: None,
            enabled: true,
            unavailable: false,
        });
    }
    add_active_entry(
        &mut entries,
        layers,
        "Line of sight".into(),
        ProfileMark::Los,
        ProfileLayer::Los,
    );
    add_active_entry(
        &mut entries,
        layers,
        "First Fresnel zone (100%)".into(),
        ProfileMark::Fresnel100,
        ProfileLayer::Fresnel100,
    );
    add_active_entry(
        &mut entries,
        layers,
        "60% Fresnel boundary".into(),
        ProfileMark::Fresnel60,
        ProfileLayer::Fresnel60,
    );
    if layers.beams {
        for (index, mark) in [ProfileMark::BeamA, ProfileMark::BeamB]
            .into_iter()
            .enumerate()
        {
            if input.beams_available[index] {
                let side = if index == 0 { 'A' } else { 'B' };
                entries.push(mark_entry(format!("{side} antenna beam"), mark));
            }
        }
    }
    add_active_entry(
        &mut entries,
        layers,
        "Sea-level reference".into(),
        ProfileMark::SeaLevel,
        ProfileLayer::SeaLevel,
    );
    if input.has_proposal {
        entries.push(mark_entry(
            "Proposed height geometry".into(),
            ProfileMark::Proposal,
        ));
    }
    entries.push(mark_entry("A endpoint".into(), ProfileMark::EndpointA));
    entries.push(mark_entry("B endpoint".into(), ProfileMark::EndpointB));
    if input.has_selected_point {
        entries.push(mark_entry(
            "Selected point".into(),
            ProfileMark::SelectedPoint,
        ));
    }
    if input.has_limiting_obstruction {
        entries.push(mark_entry(
            "Limiting obstruction".into(),
            ProfileMark::LimitingObstruction,
        ));
    }
    entries
}

fn add_active_entry(
    entries: &mut Vec<LegendEntry>,
    layers: &ProfileLayers,
    label: String,
    mark: ProfileMark,
    layer: ProfileLayer,
) {
    if layers.get(layer) {
        entries.push(mark_entry(label, mark));
    }
}

fn mark_entry(label: String, mark: ProfileMark) -> LegendEntry {
    LegendEntry {
        label,
        mark: Some(mark),
        surface_class: None,
        enabled: true,
        unavailable: false,
    }
}

fn layer_control_entries(
    input: &ProfileLegendInput<'_>,
    layers: &ProfileLayers,
) -> Vec<(LegendEntry, ProfileLayer)> {
    let mut entries = Vec::new();
    add_layer_control_entry(
        &mut entries,
        layers,
        "Ground terrain",
        ProfileMark::Terrain,
        ProfileLayer::Terrain,
    );
    entries.push((
        LegendEntry {
            label: "Obstacle surface".into(),
            mark: Some(ProfileMark::Terrain),
            surface_class: None,
            enabled: layers.surface,
            unavailable: false,
        },
        ProfileLayer::Surface,
    ));
    add_layer_control_entry(
        &mut entries,
        layers,
        "Line of sight",
        ProfileMark::Los,
        ProfileLayer::Los,
    );
    add_layer_control_entry(
        &mut entries,
        layers,
        "First Fresnel zone (100%)",
        ProfileMark::Fresnel100,
        ProfileLayer::Fresnel100,
    );
    add_layer_control_entry(
        &mut entries,
        layers,
        "60% Fresnel boundary",
        ProfileMark::Fresnel60,
        ProfileLayer::Fresnel60,
    );
    let beam_available = input.beams_available.iter().any(|available| *available);
    entries.push((
        LegendEntry {
            label: "A/B antenna beams".into(),
            mark: Some(ProfileMark::BeamA),
            surface_class: None,
            enabled: layers.beams,
            unavailable: !beam_available,
        },
        ProfileLayer::Beams,
    ));
    add_layer_control_entry(
        &mut entries,
        layers,
        "Sea-level reference",
        ProfileMark::SeaLevel,
        ProfileLayer::SeaLevel,
    );
    entries
}

fn add_layer_control_entry(
    entries: &mut Vec<(LegendEntry, ProfileLayer)>,
    layers: &ProfileLayers,
    label: &str,
    mark: ProfileMark,
    layer: ProfileLayer,
) {
    entries.push((
        LegendEntry {
            label: label.into(),
            mark: Some(mark),
            surface_class: None,
            enabled: layers.get(layer),
            unavailable: false,
        },
        layer,
    ));
}

/// Draw a compact, noninteractive key containing only currently visible marks.
pub(crate) fn show_active_key(
    ui: &mut Ui,
    input: &ProfileLegendInput<'_>,
    layers: &ProfileLayers,
    landcover_colors: bool,
) {
    let entries = active_key_entries(input, layers, landcover_colors);
    ui.horizontal_wrapped(|ui| {
        for entry in &entries {
            let full = match entry.mark {
                Some(ProfileMark::EndpointA) => format!("A endpoint · {}", input.endpoint_names[0]),
                Some(ProfileMark::EndpointB) => format!("B endpoint · {}", input.endpoint_names[1]),
                Some(ProfileMark::Fresnel100) => {
                    "The full Fresnel zone is shown as upper and lower envelopes.".into()
                }
                _ => entry.label.clone(),
            };
            let label = entry.label.clone();
            draw_key_item(ui, &label, full, entry, input.surface_classes);
        }
    });
}

fn active_key_entries(
    input: &ProfileLegendInput<'_>,
    layers: &ProfileLayers,
    landcover_colors: bool,
) -> Vec<LegendEntry> {
    let mut entries = legend_entries(input, layers);
    if layers.surface && landcover_colors {
        entries.extend(class_entries(input.surface_classes));
    }
    entries
}

/// Show native checkboxes for every display layer and the optional surface class colors.
pub(crate) fn show_layer_controls(
    ui: &mut Ui,
    input: &ProfileLegendInput<'_>,
    layers: &mut ProfileLayers,
    landcover_colors: &mut bool,
) {
    let columns = column_count(ui.available_width());
    egui::ScrollArea::vertical()
        .id_salt("link_profile_layer_controls")
        .max_height(160.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let controls = layer_control_entries(input, layers);
            ui.columns(columns, |column_uis| {
                for (index, (entry, layer)) in controls.iter().enumerate() {
                    let column = index % columns;
                    column_uis[column].vertical(|ui| {
                        show_layer_checkbox(ui, input, entry, *layer, layers);
                    });
                }
                let index = controls.len();
                column_uis[index % columns].vertical(|ui| {
                    show_landcover_checkbox(ui, layers.surface, landcover_colors);
                });
            });
            if layers.surface && *landcover_colors {
                ui.separator();
                ui.columns(columns, |column_uis| {
                    for (index, entry) in class_entries(input.surface_classes).iter().enumerate() {
                        column_uis[index % columns].vertical(|ui| {
                            draw_key_item(
                                ui,
                                &entry.label,
                                entry.label.clone(),
                                entry,
                                input.surface_classes,
                            );
                        });
                    }
                });
            }
        });
}

fn column_count(width: f32) -> usize {
    if width >= 800.0 {
        3
    } else if width >= 500.0 {
        2
    } else {
        1
    }
}

fn show_layer_checkbox(
    ui: &mut Ui,
    input: &ProfileLegendInput<'_>,
    entry: &LegendEntry,
    layer: ProfileLayer,
    layers: &mut ProfileLayers,
) {
    ui.horizontal(|ui| {
        draw_swatch(ui, entry);
        let mut checked = layers.get(layer);
        let available = !entry.unavailable;
        let checkbox = ui.add_enabled(available, egui::Checkbox::new(&mut checked, &entry.label));
        let hint = if layer == ProfileLayer::Beams {
            let missing = input
                .beams_available
                .iter()
                .enumerate()
                .filter_map(|(index, available)| {
                    (!available).then_some(if index == 0 { 'A' } else { 'B' })
                })
                .collect::<Vec<_>>();
            if missing.is_empty() {
                "Show or hide the available A/B antenna beams.".to_owned()
            } else {
                format!(
                    "Unavailable for endpoint {} because its beam input is unavailable.",
                    missing
                        .iter()
                        .map(char::to_string)
                        .collect::<Vec<_>>()
                        .join(" and ")
                )
            }
        } else {
            "Show or hide this plotted layer. Display changes do not rerun the calculation."
                .to_owned()
        };
        let checkbox = checkbox
            .on_hover_text(hint.clone())
            .on_disabled_hover_text(hint);
        if checkbox.changed() {
            layers.set(layer, checked);
        }
    });
}

fn show_landcover_checkbox(ui: &mut Ui, surface_visible: bool, landcover_colors: &mut bool) {
    ui.horizontal(|ui| {
        let entry = LegendEntry {
            label: "Land-cover colors".into(),
            mark: None,
            surface_class: Some(0),
            enabled: *landcover_colors,
            unavailable: false,
        };
        draw_swatch(ui, &entry);
        ui.add_enabled(
            surface_visible,
            egui::Checkbox::new(landcover_colors, "Land-cover colors"),
        )
        .on_hover_text(
            "Color the obstacle surface by land-cover class. Surface visibility is controlled above.",
        )
        .on_disabled_hover_text("Enable Obstacle surface to use land-cover colors.");
    });
}

fn class_entries(surfaces: &[SurfaceLegendEntry]) -> Vec<LegendEntry> {
    let mut seen = std::collections::HashSet::new();
    surfaces
        .iter()
        .filter(|surface| seen.insert(surface.class))
        .map(|surface| LegendEntry {
            label: surface.label.clone(),
            mark: None,
            surface_class: Some(surface.class),
            enabled: true,
            unavailable: false,
        })
        .collect()
}

fn draw_key_item(
    ui: &mut Ui,
    label: &str,
    tooltip: String,
    entry: &LegendEntry,
    surfaces: &[SurfaceLegendEntry],
) {
    let font_id = ui.style().text_styles[&egui::TextStyle::Body].clone();
    let text_color = ui.visuals().text_color();
    let label = label.to_owned();
    let galley = ui.fonts_mut(|fonts| fonts.layout_no_wrap(label, font_id, text_color));
    let item_size = Vec2::new(galley.size().x + 25.0, galley.size().y.max(18.0));
    let (rect, response) = ui.allocate_exact_size(item_size, egui::Sense::hover());
    let swatch_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 8.0, rect.center().y),
        Vec2::new(16.0, 18.0),
    );
    draw_entry_swatch(ui, swatch_rect, entry, surfaces);
    ui.painter().galley(
        Pos2::new(rect.left() + 20.0, rect.center().y - galley.size().y * 0.5),
        galley,
        text_color,
    );
    response.on_hover_text(tooltip);
}

fn draw_swatch(ui: &mut Ui, entry: &LegendEntry) {
    let rect = ui.allocate_space(Vec2::new(16.0, 18.0)).1;
    draw_entry_swatch(ui, rect, entry, &[]);
}

fn draw_entry_swatch(ui: &Ui, rect: Rect, entry: &LegendEntry, surfaces: &[SurfaceLegendEntry]) {
    let center = rect.center();
    if entry.label == "Obstacle surface" {
        ui.painter().rect_filled(
            Rect::from_center_size(center, Vec2::splat(9.0)),
            1.0,
            Color32::from_rgba_unmultiplied(150, 155, 160, 110),
        );
        return;
    }
    if let Some(class) = entry.surface_class {
        let color = surfaces
            .iter()
            .find(|s| s.class == class)
            .map(|s| s.color)
            .unwrap_or(Color32::from_rgba_unmultiplied(150, 155, 160, 110));
        ui.painter()
            .rect_filled(Rect::from_center_size(center, Vec2::splat(9.0)), 1.0, color);
        return;
    }
    let Some(mark) = entry.mark else {
        return;
    };
    let style = mark_style(mark);
    let color = if entry.unavailable {
        ui.visuals().weak_text_color()
    } else {
        style.color
    };
    if matches!(mark, ProfileMark::BeamA | ProfileMark::BeamB) {
        for y in [-3.0, 3.0] {
            ui.painter().line_segment(
                [center + Vec2::new(-5.0, y), center + Vec2::new(5.0, y)],
                Stroke::new(style.width, color),
            );
        }
        ui.painter().line_segment(
            [center + Vec2::new(-5.0, 0.0), center + Vec2::new(-2.0, 0.0)],
            Stroke::new(style.width, color),
        );
        ui.painter().line_segment(
            [center + Vec2::new(1.0, 0.0), center + Vec2::new(5.0, 0.0)],
            Stroke::new(style.width, color),
        );
    } else if style.symbol != ProfileSymbol::None {
        paint_symbol(ui.painter(), center, style.symbol, color);
    } else {
        let stroke = Stroke::new(style.width, color);
        if style.dashed {
            for x in [-4.0, 1.0] {
                ui.painter().line_segment(
                    [center + Vec2::new(x, 0.0), center + Vec2::new(x + 3.0, 0.0)],
                    stroke,
                );
            }
        } else {
            ui.painter().line_segment(
                [center + Vec2::new(-5.0, 0.0), center + Vec2::new(5.0, 0.0)],
                stroke,
            );
        }
    }
}

fn paint_symbol(painter: &egui::Painter, center: Pos2, symbol: ProfileSymbol, color: Color32) {
    match symbol {
        ProfileSymbol::Triangle => {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    center + Vec2::new(0.0, -5.0),
                    center + Vec2::new(-5.0, 4.0),
                    center + Vec2::new(5.0, 4.0),
                ],
                color,
                Stroke::NONE,
            ));
        }
        ProfileSymbol::Circle => {
            painter.circle_filled(center, 4.0, color);
        }
        ProfileSymbol::Diamond => {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    center + Vec2::new(0.0, -5.0),
                    center + Vec2::new(5.0, 0.0),
                    center + Vec2::new(0.0, 5.0),
                    center + Vec2::new(-5.0, 0.0),
                ],
                color,
                Stroke::NONE,
            ));
        }
        ProfileSymbol::None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input<'a>(
        names: [&'a str; 2],
        surfaces: &'a [SurfaceLegendEntry],
        beams: [bool; 2],
        proposal: bool,
    ) -> ProfileLegendInput<'a> {
        ProfileLegendInput {
            endpoint_names: names,
            surface_classes: surfaces,
            beams_available: beams,
            has_proposal: proposal,
            has_selected_point: true,
            has_limiting_obstruction: true,
        }
    }

    #[test]
    fn key_contains_active_marks_only_and_names_optional_marks() {
        let input = input(
            ["a very long northern site", "South"],
            &[],
            [true, false],
            true,
        );
        let layers = ProfileLayers {
            terrain: false,
            beams: true,
            ..Default::default()
        };
        let entries = legend_entries(&input, &layers);
        assert!(!entries.iter().any(|e| e.label == "Ground terrain"));
        assert!(entries.iter().any(|e| e.label == "A antenna beam"));
        assert!(!entries.iter().any(|e| e.label.contains("B antenna beam")));
        for name in [
            "Proposed height geometry",
            "A endpoint",
            "B endpoint",
            "Selected point",
            "Limiting obstruction",
        ] {
            assert!(entries.iter().any(|e| e.label == name));
        }
    }

    #[test]
    fn controls_include_hidden_layers_and_explain_unavailable_grouped_beams() {
        let input = input(["North", "South"], &[], [false, true], false);
        let layers = ProfileLayers::default();
        let controls = layer_control_entries(&input, &layers);
        assert_eq!(controls.len(), 7);
        assert!(controls.iter().any(|(e, _)| e.label == "Ground terrain"));
        let beam = controls
            .iter()
            .find(|(e, _)| e.label == "A/B antenna beams")
            .unwrap();
        assert!(!beam.0.unavailable);
    }

    #[test]
    fn class_key_is_bounded_to_unique_classes() {
        let surfaces = [
            SurfaceLegendEntry {
                class: 3,
                label: "Forest".into(),
                color: Color32::GREEN,
            },
            SurfaceLegendEntry {
                class: 3,
                label: "Duplicate".into(),
                color: Color32::RED,
            },
            SurfaceLegendEntry {
                class: 7,
                label: "Water".into(),
                color: Color32::BLUE,
            },
        ];
        let input = input(["A", "B"], &surfaces, [true, true], false);
        let entries = class_entries(input.surface_classes);
        assert_eq!(
            entries
                .iter()
                .filter_map(|e| e.surface_class)
                .collect::<Vec<_>>(),
            [3, 7]
        );
    }

    #[test]
    fn classes_appear_only_when_surface_and_class_colors_are_visible() {
        let surfaces = [SurfaceLegendEntry {
            class: 3,
            label: "Forest".into(),
            color: Color32::GREEN,
        }];
        let input = input(["A", "B"], &surfaces, [true, true], false);
        let layers = ProfileLayers::default();
        assert!(
            !active_key_entries(&input, &layers, false)
                .iter()
                .any(|entry| entry.surface_class.is_some())
        );
        assert!(
            active_key_entries(&input, &layers, true)
                .iter()
                .any(|entry| entry.label == "Forest")
        );
        let mut hidden_surface = layers;
        hidden_surface.surface = false;
        assert!(
            !active_key_entries(&input, &hidden_surface, true)
                .iter()
                .any(|entry| entry.label == "Forest")
        );
    }

    #[test]
    fn layer_controls_use_adaptive_columns() {
        assert_eq!(column_count(1024.0), 3);
        assert_eq!(column_count(640.0), 2);
        assert_eq!(column_count(420.0), 1);
    }

    fn text_position(output: &egui::FullOutput, text: &str) -> egui::Pos2 {
        output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(shape) if shape.galley.text() == text => {
                    Some(shape.pos + egui::vec2(3.0, shape.galley.size().y * 0.5))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing rendered text: {text}"))
    }

    fn screen() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 240.0),
            )),
            ..Default::default()
        }
    }

    #[test]
    fn layer_checkbox_responds_to_pointer_and_space() {
        use crate::app::test_frame::RunTestFrame;

        let ctx = egui::Context::default();
        let input = input(["North", "South"], &[], [true, true], false);
        let mut layers = ProfileLayers::default();
        let mut colors = false;
        let output = ctx.run_test_frame(screen(), |ui| {
            show_layer_controls(ui, &input, &mut layers, &mut colors);
        });
        let point = text_position(&output, "Ground terrain");
        for pressed in [true, false] {
            ctx.run_test_frame(
                egui::RawInput {
                    events: vec![
                        egui::Event::PointerMoved(point),
                        egui::Event::PointerButton {
                            pos: point,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..screen()
                },
                |ui| show_layer_controls(ui, &input, &mut layers, &mut colors),
            );
        }
        assert!(
            !layers.terrain,
            "pointer activation should toggle the checkbox"
        );

        // Pointer activation need not retain keyboard focus. Enter the native
        // focus order with Tab, then activate the first checkbox with Space.
        ctx.run_test_frame(
            egui::RawInput {
                events: vec![egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..screen()
            },
            |ui| show_layer_controls(ui, &input, &mut layers, &mut colors),
        );

        ctx.run_test_frame(
            egui::RawInput {
                events: vec![egui::Event::Key {
                    key: egui::Key::Space,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..screen()
            },
            |ui| show_layer_controls(ui, &input, &mut layers, &mut colors),
        );
        assert!(layers.terrain, "focused checkbox should toggle with Space");
    }

    #[test]
    fn active_key_labels_do_not_toggle_layers_when_clicked() {
        use crate::app::test_frame::RunTestFrame;

        let ctx = egui::Context::default();
        let input = input(["North", "South"], &[], [true, true], false);
        let layers = ProfileLayers::default();
        let output = ctx.run_test_frame(screen(), |ui| {
            show_active_key(ui, &input, &layers, false);
        });
        let point = text_position(&output, "A endpoint");
        for pressed in [true, false] {
            ctx.run_test_frame(
                egui::RawInput {
                    events: vec![
                        egui::Event::PointerMoved(point),
                        egui::Event::PointerButton {
                            pos: point,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..screen()
                },
                |ui| show_active_key(ui, &input, &layers, false),
            );
        }
        assert!(layers.terrain);
    }
}
