use super::AnalysisKindUi;
use crate::{analysis::areas::AreaStudy, app::RidgeCastApp, vector_layers::VectorOverlay};
use eframe::egui;

#[derive(Default)]
pub(super) struct AreaCatalog(Vec<LayerScan>);

#[derive(Default)]
struct LayerScan {
    features: std::sync::Weak<Vec<crate::vector_layers::VectorFeature>>,
    scanned: usize,
    polygon: bool,
}

impl AreaCatalog {
    // Embedded layers from old projects have no geometry index. Bound work per
    // frame even when many long point-only overlays are loaded together.
    fn prepare(&mut self, layers: &[VectorOverlay]) -> bool {
        self.0.resize_with(layers.len(), Default::default);
        let mut remaining = 256;
        let mut pending = false;
        for (entry, layer) in self.0.iter_mut().zip(layers) {
            let features = std::sync::Arc::downgrade(&layer.features);
            if !entry.features.ptr_eq(&features) {
                *entry = LayerScan {
                    features,
                    ..Default::default()
                };
            }
            if entry.polygon || layer.load_error.is_some() {
                continue;
            }
            let count = remaining.min(layer.features.len() - entry.scanned);
            entry.polygon = layer.features[entry.scanned..entry.scanned + count]
                .iter()
                .any(|feature| {
                    matches!(
                        feature.geometry,
                        crate::vector_layers::VectorGeometry::Polygon { .. }
                    )
                });
            entry.scanned += count;
            remaining -= count;
            pending |= !entry.polygon && entry.scanned < layer.features.len();
        }
        pending
    }

    fn available(&self, index: usize, layer: &VectorOverlay) -> bool {
        layer.load_error.is_none()
            && self.0.get(index).is_some_and(|entry| {
                entry.polygon
                    && entry
                        .features
                        .ptr_eq(&std::sync::Arc::downgrade(&layer.features))
            })
    }
}

#[test]
fn service_area_clipping_non_polygon_layers_are_disabled() {
    use crate::vector_layers::{VectorFeature, VectorGeometry};
    let mut catalog = AreaCatalog::default();
    let mut layers = [VectorOverlay {
        features: vec![
            VectorFeature {
                name: None,
                geometry: VectorGeometry::Point { lat: 1., lon: 1. }
            };
            300
        ]
        .into(),
        ..Default::default()
    }];
    assert!(catalog.prepare(&layers));
    assert!(!catalog.prepare(&layers));
    assert!(!catalog.available(0, &layers[0]));
    std::sync::Arc::make_mut(&mut layers[0].features).push(VectorFeature {
        name: None,
        geometry: VectorGeometry::Polygon {
            exterior: vec![(0., 0.), (0., 1.), (1., 0.)],
            interiors: vec![],
        },
    });
    assert!(catalog.prepare(&layers));
    assert!(!catalog.available(0, &layers[0]));
    assert!(!catalog.prepare(&layers));
    assert!(catalog.available(0, &layers[0]));
}

#[cfg(test)]
pub(super) fn exercise_controls(app: &mut RidgeCastApp, ctx: &egui::Context) {
    use crate::app::test_frame::RunTestFrame;
    ctx.set_pixels_per_point(2.);
    ctx.all_styles_mut(|s| {
        s.animation_time = 0.;
        s.interaction.tooltip_delay = 0.;
        s.interaction.tooltip_grace_time = 0.;
    });
    let frame = |app: &mut RidgeCastApp, events| {
        let mut button = None;
        let output = ctx.run_test_frame(
            egui::RawInput {
                time: Some(ctx.input(|i| i.time) + 0.2),
                events,
                ..Default::default()
            },
            |ui| {
                button = Some(app.area_controls(ui));
            },
        );
        (button.unwrap(), output)
    };
    assert!(!frame(app, vec![]).0.enabled());
    for label in ["Choose layer", "District"] {
        let output = frame(app, vec![]).1;
        let pos = output
            .shapes
            .iter()
            .find_map(|s| {
                if let egui::Shape::Text(t) = &s.shape
                    && t.galley.text() == label
                {
                    Some(t.visual_bounding_rect().center())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| panic!("missing {label}"));
        frame(app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            frame(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        }
    }
    assert_eq!(app.analysis.area_layer.as_deref(), Some("district"));
    let button = frame(app, vec![]).0;
    assert!(button.enabled());
    frame(app, vec![egui::Event::PointerMoved(button.rect.center())]);
    frame(app, vec![]);
    let (button, output) = frame(app, vec![]);
    assert!(output.shapes.iter().any(
        |s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("uniform density"))
    ));
    button.request_focus();
    frame(
        app,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert_eq!(app.analysis.running, Some(AnalysisKindUi::ServiceArea));
    assert!(!frame(app, vec![]).0.enabled());
}

impl RidgeCastApp {
    pub(super) fn selected_area_layer(&self) -> Option<(usize, &VectorOverlay)> {
        let id = self.analysis.area_layer.as_ref()?;
        let mut matches = self
            .vectors
            .overlays
            .iter()
            .enumerate()
            .filter(|(_, v)| v.id == *id);
        let (index, layer) = matches.next()?;
        (!id.trim().is_empty() && matches.next().is_none() && layer.load_error.is_none())
            .then_some((index, layer))
    }

    pub(super) fn area_layer(&self) -> Option<&VectorOverlay> {
        let (index, layer) = self.selected_area_layer()?;
        self.analysis
            .area_catalog
            .available(index, layer)
            .then_some(layer)
    }

    pub(super) fn area_controls(&mut self, ui: &mut egui::Ui) -> egui::Response {
        ui.label("Import polygons in Vector Overlays. All polygons in the selected layer count once, including when hidden.");
        if self.analysis.area_catalog.prepare(&self.vectors.overlays) {
            ui.weak("Checking layers for polygons…");
            ui.ctx().request_repaint();
        }
        let selected = self
            .area_layer()
            .map_or("Choose layer", |v| v.name.as_str())
            .to_owned();
        egui::ComboBox::from_label("Service boundary")
            .selected_text(selected)
            .show_ui(ui, |ui| {
                for (index, v) in self.vectors.overlays.iter().enumerate() {
                    ui.add_enabled_ui(self.analysis.area_catalog.available(index, v), |ui| {
                        ui.selectable_value(
                            &mut self.analysis.area_layer,
                            Some(v.id.clone()),
                            &v.name,
                        )
                        .on_hover_text(format!(
                            "Use polygons from {}. Ignore points and routes.",
                            v.id
                        ))
                        .on_disabled_hover_text("Choose a loaded layer containing polygons.");
                    });
                }
            })
            .response
            .on_hover_text("Use imported polygons. Exclude holes and count overlaps once.");
        let kind = AnalysisKindUi::ServiceArea;
        let blocked = self.analysis_blocker(kind);
        let effective = f64::from(self.analysis.policy().minimum_margin_db_tenths) / 10.;
        ui.weak(format!(
            "Local two-way RF from any contributing radio. Requested {} dB, effective {effective:.1} dB at 0.1 dB precision.",
            self.analysis.minimum_margin_db
        ));
        let button = ui
            .add_enabled(
                blocked.is_none() && self.analysis.running.is_none(),
                egui::Button::new("Summarize area"),
            )
            .on_hover_text(
                "Clip two-way coverage. Population assumes uniform density in each cell.",
            )
            .on_disabled_hover_text(
                blocked
                    .as_deref()
                    .unwrap_or("Wait for the active analysis or cancel it."),
            );
        if button.clicked() {
            self.start_analysis(ui.ctx(), kind)
        }
        button
    }
}

pub(super) fn display(ui: &mut egui::Ui, study: &AreaStudy) {
    let r = &study.totals;
    ui.label(format!(
        "{} · {} polygons · {:.6} km²",
        study.layer_name, r.polygons, r.union_km2
    ));
    ui.label(format!(
        "Served {:.6} km² · Unserved {:.6} km²",
        r.served_km2, r.unserved_km2
    ));
    ui.label(format!(
        "Missing evidence {:.6} km² · Outside the grid {:.6} km²",
        r.missing_km2, r.outside_domain_km2
    ));
    ui.label(format!(
        "Known population {} · Missing population data over {:.6} km²",
        r.known_population
            .map_or("unavailable".into(), |n| format!("{n:.1}")),
        r.population_missing_km2
    ));
    ui.weak(r.population_method);
    ui.label(format!(
        "Facilities in area {}",
        r.facilities.map_or("unavailable".into(), |n| n.to_string())
    ));
    ui.weak(r.facility_boundary);
}

pub(super) fn csv(study: &AreaStudy) -> String {
    use crate::analysis::export::csv_field;
    let r = &study.totals;
    let contributors = study
        .service_study
        .contributors
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(";");
    format!(
        "schema,polygons_sha256,receiver_height_agl_m,minimum_margin_db_tenths,union_km2,served_km2,unserved_km2,missing_km2,outside_domain_km2,known_population_uniform_density,population_missing_km2,facilities_excluding_hole_boundaries,mode,contributor_ids,radius_m,layer_id\n{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}\n",
        r.schema,
        study.polygons_sha256,
        study.receiver_height_agl_m,
        study.service_study.minimum_margin_db_tenths,
        r.union_km2,
        r.served_km2,
        r.unserved_km2,
        r.missing_km2,
        r.outside_domain_km2,
        r.known_population
            .map(|v| v.to_string())
            .unwrap_or_default(),
        r.population_missing_km2,
        r.facilities.map(|v| v.to_string()).unwrap_or_default(),
        csv_field(study.mode),
        csv_field(contributors),
        study
            .service_study
            .receipt
            .map(|receipt| receipt.radius_m.to_string())
            .unwrap_or_default(),
        csv_field(&study.layer_id)
    )
}
