//! Service along a traveled line, separate from graph routing between radios.
use super::AnalysisKindUi;
use crate::{
    analysis::routes::{Position, RouteStatus, RouteStudy},
    app::RidgeCastApp,
    vector_layers::VectorOverlay,
};
use eframe::egui;
type Routes = Vec<crate::analysis::route_input::StudyRoute>;
type Catalog = Vec<Vec<bool>>;

#[derive(Default)]
pub(super) struct Eligibility {
    keys: Vec<Option<std::sync::Weak<Routes>>>,
    flags: Catalog,
    pending: Option<std::sync::mpsc::Receiver<Catalog>>,
    cancel: crate::analysis::jobs::CancellationToken,
}

impl Drop for Eligibility {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn eligibility(
    routes: &[crate::analysis::route_input::StudyRoute],
    cancel: &crate::analysis::jobs::CancellationToken,
) -> Option<Vec<bool>> {
    if routes.len() > 100_000 {
        return Some(vec![]);
    }
    let mut result = Vec::with_capacity(routes.len());
    for route in routes {
        if cancel.is_canceled() {
            return None;
        }
        let mut travels = false;
        for segment in &route.segments {
            if cancel.is_canceled() {
                return None;
            }
            for pair in segment.samples.windows(2) {
                if cancel.is_canceled() {
                    return None;
                }
                if pair[0].lat != pair[1].lat
                    || !matches!((pair[0].lon - pair[1].lon).abs(), 0.0 | 360.0)
                {
                    travels = true;
                    break;
                }
            }
            if travels {
                break;
            }
        }
        result.push(travels);
    }
    Some(result)
}

impl Eligibility {
    fn prepare(&mut self, layers: &[VectorOverlay], ctx: &egui::Context) {
        use std::sync::Arc;
        if self.keys.len() != layers.len()
            || self
                .keys
                .iter()
                .zip(layers)
                .any(|(old, layer)| match (old, &layer.routes_v1) {
                    (Some(k), Some(routes)) => !k.ptr_eq(&Arc::downgrade(routes)),
                    (None, None) => false,
                    _ => true,
                })
        {
            self.cancel.cancel();
            self.cancel = Default::default();
            self.keys = layers
                .iter()
                .map(|v| v.routes_v1.as_ref().map(Arc::downgrade))
                .collect();
            self.flags.clear();
            let keys = self.keys.clone();
            let (send, receive) = std::sync::mpsc::channel();
            self.pending = Some(receive);
            let ctx = ctx.clone();
            let cancel = self.cancel.clone();
            std::thread::spawn(move || {
                let mut catalog = Vec::with_capacity(keys.len());
                for entry in keys {
                    if cancel.is_canceled() {
                        return;
                    }
                    let routes = entry.and_then(|v| v.upgrade());
                    let Some(flags) =
                        eligibility(routes.as_deref().map_or(&[], Vec::as_slice), &cancel)
                    else {
                        return;
                    };
                    catalog.push(flags);
                }
                let _ = send.send(catalog);
                ctx.request_repaint();
            });
        }
        if let Some(Ok(flags)) = self.pending.as_ref().map(|rx| rx.try_recv()) {
            self.flags = flags;
            self.pending = None;
        }
    }
    fn available(&self, layer: usize, index: usize) -> bool {
        self.flags
            .get(layer)
            .and_then(|v| v.get(index))
            .copied()
            .unwrap_or(false)
    }
}

fn label(layer: &VectorOverlay, index: usize) -> String {
    let Some(route) = layer
        .routes_v1
        .as_ref()
        .and_then(|routes| routes.get(index))
    else {
        return "Unavailable route".into();
    };
    let name = route.name.as_deref().unwrap_or(&route.feature_id);
    let selection = layer.route_selection.as_ref();
    let segment = selection
        .and_then(|s| s.segment)
        .map(|n| format!(" · Segment {}", n.saturating_add(1)))
        .unwrap_or_default();
    format!(
        "{} · {} · {}{segment}",
        layer.name,
        selection.map_or(index, |s| s.index).saturating_add(1),
        name.chars().take(128).collect::<String>()
    )
}

impl RidgeCastApp {
    pub(crate) fn route_preview(&self) -> Option<crate::app::vector_render::RoutePreview> {
        let state = &self.analysis;
        let super::AnalysisOutcome::RouteCoverage(study) = state.outcome.as_ref()? else {
            return None;
        };
        let index = state.route_focus.or(study.report.longest_gap_index)?;
        let interval = study.report.intervals.get(index)?;
        if !crate::app::vector_render::route_point_visible(interval.start.lat)
            || !state.show_window
            || self.study_changed(
                AnalysisKindUi::RouteCoverage,
                state.outcome_fingerprint,
                state.outcome_area.as_deref(),
                state.outcome_coverage_version,
                self.ready_service_data()?,
            )
        {
            return None;
        }
        Some(crate::app::vector_render::RoutePreview {
            start: interval.start,
            status: interval.status,
            cell: interval.spans.first()?.cell,
            radius: study.service_study.receipt?.radius_m,
        })
    }

    pub(super) fn study_route(&self) -> Option<(&VectorOverlay, usize)> {
        if self.analysis.route_plan.selected {
            return self
                .analysis
                .route_plan
                .route(self.network_document.epoch)
                .map(|layer| (layer, 0));
        }
        let (id, index) = self.analysis.study_line.as_ref()?;
        let mut matches = self.vectors.overlays.iter().filter(|v| &v.id == id);
        let layer = matches.next()?;
        if id.trim().is_empty() || matches.next().is_some() || layer.load_error.is_some() {
            return None;
        }
        let route = layer.routes_v1.as_ref()?.get(*index)?;
        (!route.segments.is_empty()).then_some((layer, *index))
    }

    pub(super) fn route_ready(&self) -> bool {
        let Some((layer, index)) = self.study_route() else {
            return false;
        };
        if self.analysis.route_plan.selected {
            return true;
        }
        let Some(routes) = layer.routes_v1.as_ref() else {
            return false;
        };
        let key = std::sync::Arc::downgrade(routes);
        self.analysis
            .route_catalog
            .keys
            .iter()
            .enumerate()
            .any(|(i, k)| {
                k.as_ref().is_some_and(|v| v.ptr_eq(&key))
                    && self.analysis.route_catalog.available(i, index)
            })
    }

    pub(super) fn route_requirement(&self) -> &'static str {
        if self.analysis.route_plan.selected {
            "Get driving directions for the start and end points."
        } else {
            "Choose an imported route."
        }
    }

    fn imported_route_controls(&mut self, ui: &mut egui::Ui) {
        self.analysis
            .route_catalog
            .prepare(&self.vectors.overlays, ui.ctx());
        ui.label("Import a GPX, GeoJSON or KML line. Hidden routes are available too.");
        let selected = self
            .study_route()
            .map_or_else(|| "Choose route".into(), |(v, i)| label(v, i));
        egui::ComboBox::from_label("Imported route")
            .selected_text(selected)
            .show_ui(ui, |ui| {
                let row_height = ui.spacing().interact_size.y;
                for (layer_index,layer) in self.vectors.overlays.iter().enumerate() {
                    let Some(routes) = layer.routes_v1.as_ref()
                        .filter(|r| !r.is_empty() && layer.load_error.is_none()) else {
                        continue;
                    };
                    ui.push_id(&layer.id, |ui| {
                        egui::ScrollArea::vertical().max_height(200.)
                            .show_rows(ui, row_height, routes.len(), |ui, rows| {
                                for i in rows {
                                    ui.add_enabled_ui(self.analysis.route_catalog.available(layer_index,i), |ui| {
                                        ui.selectable_value(
                                            &mut self.analysis.study_line,
                                            Some((layer.id.clone(), i)),
                                            label(layer, i),
                                        )
                                        .on_hover_text("Measure each segment separately. Repeated travel counts again.")
                                        .on_disabled_hover_text("A route needs two distinct points within one segment. Wait while imported lines are checked.");
                                    });
                                }
                            });
                    });
                }
            })
            .response
            .on_hover_text("Choose one imported track or planned line. Reimport older overlays to recover original segments.");
    }

    pub(super) fn route_controls(&mut self, ui: &mut egui::Ui) -> egui::Response {
        ui.horizontal_wrapped(|ui| {
            let selected = &mut self.analysis.route_plan.selected;
            ui.radio_value(selected, false, "Imported line")
                .on_hover_text("Measure a line imported from GPX, GeoJSON or KML.");
            ui.radio_value(selected, true, "Driving route")
                .on_hover_text("Set start, end and optional midpoints on the 2D map and get driving directions.");
        });
        if self.analysis.route_plan.selected {
            self.route_plan_controls(ui);
        } else {
            self.analysis.route_plan.cancel_pick();
            self.imported_route_controls(ui);
        }
        let blocked = self.analysis_blocker(AnalysisKindUi::RouteCoverage);
        let effective = f64::from(self.analysis.policy().minimum_margin_db_tenths) / 10.;
        ui.weak(format!(
            "Local two-way RF · requested {} dB, effective {effective:.1} dB at 0.1 dB precision.",
            self.analysis.minimum_margin_db
        ));
        let response = ui
            .add_enabled(
                blocked.is_none() && self.analysis.running.is_none(),
                egui::Button::new("Measure route"),
            )
            .on_hover_text("Find the longest continuous two-way service gap. Missing evidence interrupts a confirmed gap.")
            .on_disabled_hover_text(blocked.as_deref().unwrap_or("Wait for the active analysis or cancel it."));
        if response.clicked() {
            self.start_analysis(ui.ctx(), AnalysisKindUi::RouteCoverage);
        }
        response
    }
}

pub(super) fn display(ui: &mut egui::Ui, study: &RouteStudy) -> Option<(usize, Position)> {
    let r = &study.report;
    let receipt = study.service_study.receipt?;
    let radius = receipt.radius_m;
    let unit = (radius / 10.).round().max(1.);
    let distance = |v: f64| {
        if v > 0. && v < unit {
            format!("< {unit:.0} m")
        } else {
            format!("{:.0} m", (v / unit).round() * unit)
        }
    };
    ui.label(format!(
        "{} · {} traveled · receiver {:.1} m AGL",
        study.name.as_deref().unwrap_or(&study.feature_id),
        distance(r.total_m),
        study.receiver_height_agl_m
    ));
    ui.weak(format!(
        "Requested {:.1} m hex radius · solved {radius:.1} m · approximate distances",
        receipt.requested_radius_m
    ));
    let unresolved = r.missing_m + r.outside_m;
    if r.served_m + r.failed_m > 0. {
        let percent = 100. * r.served_m / r.total_m;
        let percent = if percent >= 99.95 && unresolved + r.failed_m > 0. {
            ">99.9%".to_owned()
        } else if percent < 0.05 && r.served_m > 0. {
            "<0.1%".to_owned()
        } else {
            format!("{percent:.1}%")
        };
        ui.label(format!(
            "Confirmed served {} ({percent} of route) · failed {}",
            distance(r.served_m),
            distance(r.failed_m)
        ));
    } else {
        ui.label("Service unavailable for the entire route.");
    }
    ui.label(format!(
        "Unresolved {} · missing evidence {} · outside grid {}",
        distance(unresolved),
        distance(r.missing_m),
        distance(r.outside_m)
    ));
    let mut target = None;
    if let Some(index) = r.longest_gap_index
        && let Some(gap) = r.intervals.get(index)
    {
        let text = format!(
            "Longest confirmed gap {} · segment {} · starts at {}",
            distance(gap.end.route_m - gap.start.route_m),
            gap.segment,
            distance(gap.start.route_m)
        );
        if ui
            .add_enabled(crate::app::vector_render::route_point_visible(gap.start.lat),egui::Button::new(text))
            .on_disabled_hover_text("The gap starts beyond the latitude range of the map. See the coordinates in the report.")
            .on_hover_text("Zoom to the start of the longest modeled gap. Distances start at the beginning of the route.")
            .clicked()
        {
            target = Some((index,gap.start));
        }
    } else {
        ui.label("No confirmed gap in the evaluated distance.");
    }
    let page = ui.make_persistent_id(("route_intervals", &study.route_sha256));
    for row in super::analysis_result_page(ui, page, r.intervals.len()) {
        let item = &r.intervals[row];
        let label = match item.status {
            RouteStatus::Served => "Served",
            RouteStatus::Failed => "Failed",
            RouteStatus::Missing => "Missing evidence",
            RouteStatus::Outside => "Outside grid",
        };
        if ui
            .add_enabled(crate::app::vector_render::route_point_visible(item.start.lat),egui::Button::new(format!(
                "Segment {} · {} to {} · {label}",
                item.segment,
                distance(item.start.route_m),
                distance(item.end.route_m)
            )))
            .on_disabled_hover_text("This interval starts outside the map's latitude range. See the coordinates in the report.")
            .on_hover_text(format!(
                "Zoom to {:.5}°, {:.5}° · {} from segment start",
                item.start.lat,
                item.start.lon,
                distance(item.start.segment_m)
            ))
            .clicked()
        {
            target = Some((row, item.start));
        }
    }
    target
}

/// Serialize the interval stream directly. Only completed output is returned
/// to the worker. Do not stage a JSON value tree or embed the separate CSV.
pub(super) fn json(
    metadata: &serde_json::Value,
    study: &RouteStudy,
    mut canceled: impl FnMut() -> bool,
) -> Result<String, String> {
    use std::io::{BufWriter, Write};

    #[derive(serde::Serialize)]
    struct Report<'a> {
        #[serde(flatten)]
        metadata: &'a serde_json::Value,
        route_coverage: &'a RouteStudy,
    }
    struct Chunks<'a, F> {
        data: Vec<u8>,
        canceled: &'a mut F,
    }
    impl<F: FnMut() -> bool> Write for Chunks<'_, F> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if (self.canceled)() {
                return Err(std::io::Error::other("Route export canceled."));
            }
            if self.data.len().saturating_add(bytes.len()) > 64 * 1024 * 1024 {
                return Err(std::io::Error::other(
                    "Route report exceeds 64 MiB. Select a shorter segment.",
                ));
            }
            self.data.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut chunks = Chunks {
        data: Vec::new(),
        canceled: &mut canceled,
    };
    {
        let mut writer = BufWriter::new(&mut chunks);
        let serialized = serde_json::to_writer(
            &mut writer,
            &Report {
                metadata,
                route_coverage: study,
            },
        )
        .map_err(|e| e.to_string())
        .and_then(|_| writer.flush().map_err(|e| e.to_string()));
        // On error discard buffered bytes without retrying the failed flush.
        let _ = writer.into_parts();
        serialized?;
    }
    if (chunks.canceled)() {
        return Err("Route export canceled.".into());
    }
    String::from_utf8(chunks.data).map_err(|e| e.to_string())
}

fn spreadsheet_id(value: &str) -> String {
    use crate::analysis::export::csv_field;
    let mut text = String::with_capacity(value.len());
    if value
        .trim_start_matches(|c: char| c.is_whitespace() || c.is_control() || c == '\u{feff}')
        .starts_with(['=', '+', '-', '@', '＝', '＋', '－', '＠'])
        || value.starts_with(['\t', '\r', '\n'])
    {
        text.push('\'');
    }
    // Plain-text clipboard paste may split cells or rows before CSV parsing.
    for c in value.chars() {
        match c {
            '\\' => text.push_str(r"\\"),
            '\t' => text.push_str(r"\t"),
            '\r' => text.push_str(r"\r"),
            '\n' => text.push_str(r"\n"),
            _ => text.push(c),
        }
    }
    csv_field(text)
}

#[test]
fn route_clipboard_ids_keep_one_cell_and_one_row() {
    assert_eq!(spreadsheet_id("run\t=1\r\n+2"), r"run\t=1\r\n+2");
    assert_eq!(spreadsheet_id(r"run\t=1\r\n+2"), r"run\\t=1\\r\\n+2");
    assert_eq!(spreadsheet_id(" \t=1"), r"' \t=1");
    assert_eq!(spreadsheet_id("Park, \"NW\""), "\"Park, \"\"NW\"\"\"");
}

pub(super) fn csv(study: &RouteStudy, cancel: &crate::analysis::jobs::CancellationToken) -> String {
    use crate::analysis::export::csv_field;
    use std::fmt::Write;
    let mut output = String::from(
        "schema,interval,segment,status,route_start_m,route_end_m,segment_start_m,segment_end_m,start_lat,start_lon,end_lat,end_lon,q,r,longest_confirmed_gap,layer_id,feature_id,route_index,route_sha256,receiver_height_agl_m,minimum_margin_db_tenths,radius_m,mode,contributor_ids\n",
    );
    let s = &study.service_study;
    let ids = s
        .contributors
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(";");
    let prefix = format!(
        "{},{},{},{},{},{},{},{}",
        spreadsheet_id(&study.layer_id),
        spreadsheet_id(&study.feature_id),
        study.route_index,
        study.route_sha256,
        study.receiver_height_agl_m,
        s.minimum_margin_db_tenths,
        s.receipt
            .map(|v| v.radius_m.to_string())
            .unwrap_or_default(),
        csv_field(study.mode)
    );
    let mut contributors = csv_field(ids);
    for (index, interval) in study.report.intervals.iter().enumerate() {
        for span in &interval.spans {
            if cancel.is_canceled() {
                return String::new();
            }
            let (a, b) = (span.start, span.end);
            let id = span
                .cell
                .map_or_else(|| ",".into(), |(q, r)| format!("{q},{r}"));
            let _ = writeln!(
                output,
                "{},{},{},{:?},{},{},{},{},{},{},{},{},{},{},{prefix},{contributors}",
                study.report.schema,
                index + 1,
                interval.segment,
                interval.status,
                a.route_m,
                b.route_m,
                a.segment_m,
                b.segment_m,
                a.lat,
                a.lon,
                b.lat,
                b.lon,
                id,
                study.report.longest_gap_index == Some(index)
            );
            contributors.clear();
        }
    }
    output
}

#[cfg(test)]
#[test]
fn route_coverage_selection_keeps_original_ordinal() {
    let layer = test_layer();
    assert_eq!(layer.route_selection.unwrap().segment, Some(1));
    let lines = layer.routes_v1.unwrap();
    assert_eq!(lines[0].segments.len(), 1);
    assert_eq!(lines[0].segments[0].samples.len(), 2);
}

#[test]
fn route_selection_shows_source_ordinals() {
    let mut layer = test_layer();
    layer.route_selection.as_mut().unwrap().index = 8;
    assert_eq!(label(&layer, 0), "Event · 9 · Run · Segment 2");
}

#[cfg(test)]
pub(super) fn test_layer() -> VectorOverlay {
    use crate::analysis::{
        jobs::CancellationToken,
        route_input::{RouteSource, read_routes},
    };
    let routes=read_routes(&RouteSource::Gpx(r#"<gpx><trk><name>Run</name><trkseg/><trkseg><trkpt lat="43.25" lon="-78.754"/><trkpt lat="43.25" lon="-78.746"/></trkseg></trk></gpx>"#), &CancellationToken::new()).unwrap();
    VectorOverlay {
        id: "course".into(),
        name: "Event".into(),
        enabled: false,
        route_selection: Some(crate::vector_layers::RouteSelection {
            index: 0,
            feature_id: routes[0].feature_id.clone(),
            segment: Some(1),
        }),
        routes_v1: Some(routes.into()),
        ..Default::default()
    }
    .into_selected(&Default::default())
    .unwrap()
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
                button = Some(app.route_controls(ui));
            },
        );
        (button.unwrap(), output)
    };
    assert!(!frame(app, vec![]).0.enabled());
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.analysis.route_catalog.pending.is_some() {
        assert!(std::time::Instant::now() < until);
        frame(app, vec![]);
        std::thread::yield_now();
    }
    let click = |app: &mut RidgeCastApp, label| {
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
    };
    click(app, "Driving route");
    assert!(app.analysis.route_plan.selected);
    click(app, "Set start");
    assert!(app.analysis.route_plan.picking());
    click(app, "Imported line");
    assert!(!app.analysis.route_plan.selected);
    click(app, "Driving route");
    assert!(!app.analysis.route_plan.picking());
    click(app, "Imported line");
    click(app, "Choose route");
    click(app, "Event · 1 · Run · Segment 2");
    let button = frame(app, vec![]).0;
    assert!(button.enabled());
    frame(app, vec![egui::Event::PointerMoved(button.rect.center())]);
    frame(app, vec![]);
    let (button, output) = frame(app, vec![]);
    assert!(output.shapes.iter().any(|s|matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("continuous two-way"))));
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
    assert_eq!(app.analysis.running, Some(AnalysisKindUi::RouteCoverage));
    assert!(!frame(app, vec![]).0.enabled());
}

#[cfg(test)]
pub(super) fn check_result(app: &mut RidgeCastApp, ctx: &egui::Context, expected: &RouteStudy) {
    use crate::app::test_frame::RunTestFrame;
    use std::sync::Arc;
    assert!(app.analysis.error.is_none(), "{:?}", app.analysis.error);
    let accepted = app.analysis.outcome_json.clone();
    let output: serde_json::Value = serde_json::from_str(&accepted).unwrap();
    let study = &output["route_coverage"];
    assert_eq!(study["route_sha256"], expected.route_sha256);
    assert_eq!(study["report"]["intervals"][0]["segment"], 2);
    assert!((study["report"]["total_m"].as_f64().unwrap() - expected.report.total_m).abs() < 1e-6);
    assert!(study["report"]["served_m"].as_f64().unwrap() > 0.);
    let mut csv = csv::Reader::from_reader(app.analysis.outcome_csv.as_bytes());
    let rows: Vec<std::collections::HashMap<String, String>> =
        csv.deserialize().map(Result::unwrap).collect();
    assert_eq!(rows[0]["contributor_ids"], "3;7");
    assert_eq!(rows[0]["segment"], "2");
    assert_eq!(rows[0]["radius_m"], "100");
    assert!(rows.len() > 1);
    let length: f64 = rows
        .iter()
        .map(|row| {
            row["route_end_m"].parse::<f64>().unwrap()
                - row["route_start_m"].parse::<f64>().unwrap()
        })
        .sum();
    assert!((length - expected.report.total_m).abs() < 1e-6);
    let frame = |app: &mut RidgeCastApp, events| {
        ctx.run_test_frame(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| app.analysis_result_ui(ui),
        )
    };
    let out = frame(app, vec![]);
    let pos = out
        .shapes
        .iter()
        .find_map(|s| {
            if let egui::Shape::Text(t) = &s.shape
                && t.galley.text().starts_with("Segment 2 ·")
            {
                Some(t.visual_bounding_rect().center())
            } else {
                None
            }
        })
        .unwrap();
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
    assert!(app.map_manager.memory.zoom() >= 15.);
    assert!(app.route_preview().is_some());
    let stale = |app: &RidgeCastApp| {
        app.study_changed(
            AnalysisKindUi::RouteCoverage,
            app.analysis.outcome_fingerprint,
            app.analysis.outcome_area.as_deref(),
            app.analysis.outcome_coverage_version,
            app.ready_service_data().unwrap(),
        )
    };
    assert!(!stale(app));
    app.analysis.minimum_margin_db += 1.;
    assert!(stale(app));
    assert!(app.route_preview().is_none());
    app.analysis.minimum_margin_db -= 1.;
    let initial = app.mesh.frequency_mhz;
    app.mesh.frequency_mhz += 1.;
    assert!(stale(app));
    app.mesh.frequency_mhz = initial;
    app.start_analysis(ctx, AnalysisKindUi::RouteCoverage);
    Arc::make_mut(app.vectors.overlays[0].routes_v1.as_mut().unwrap())[0].segments[0]
        .samples
        .reverse();
    assert!(stale(app));
    app.poll_analysis(ctx);
    assert!(app.analysis.running.is_none());
    assert!(Arc::ptr_eq(&accepted, &app.analysis.outcome_json));
}

#[test]
fn route_export_near_cap_formula_safety_and_cancellation() {
    use crate::analysis::{
        jobs::CancellationToken,
        readiness::ServiceStudy,
        routes::{CellSpan, RouteInterval, RouteReport},
        sweep::ServiceDirection,
    };
    use std::time::Instant;
    let point = |n: usize| Position {
        route_m: n as f64 * 10.,
        segment_m: n as f64 * 10.,
        lat: 40.123456789,
        lon: -78. + n as f64 * 0.0001174,
    };
    let mut report = RouteReport {
        schema: 1,
        ..Default::default()
    };
    for i in 0..32768 {
        let (start, end) = (point(i), point(i + 1));
        let status = if i % 2 == 0 {
            RouteStatus::Served
        } else {
            RouteStatus::Failed
        };
        report.intervals.push(RouteInterval {
            segment: 1,
            status,
            start,
            end,
            spans: vec![CellSpan {
                start,
                end,
                cell: Some((i as i32, 100)),
            }],
        });
    }
    let study = RouteStudy {
        layer_id: "run\t=SUM(1,2)\r\n+2\\t".into(),
        feature_id: "@site,\"A\"".into(),
        route_index: 0,
        name: None,
        route_sha256: "a".repeat(64),
        mode: "Local two-way RF service from any contributing radio",
        receiver_height_agl_m: 2.,
        service_study: ServiceStudy {
            schema: 2,
            direction: ServiceDirection::TwoWay,
            minimum_margin_db_tenths: 10,
            contributors: Some(vec![1, 7].into()),
            omitted_contributors: vec![],
            receipt: Some(crate::jobs::ServiceReceipt {
                schema: 2,
                version: 1,
                input_digest: [1; 32],
                data_digest: [2; 32],
                method: crate::jobs::CoverageAlgorithm::VertexGrid,
                requested_radius_m: 10.,
                radius_m: 10.,
                cells: 32768,
                live_data: None,
            }),
            extent: None,
            missing_directions: None,
        },
        report,
    };
    let begin = Instant::now();
    let table = csv(&study, &CancellationToken::new());
    let csv_time = begin.elapsed();
    let mut reader = csv::Reader::from_reader(table.as_bytes());
    let record: std::collections::HashMap<String, String> =
        reader.deserialize().next().unwrap().unwrap();
    assert!(!table.contains(['\t', '\r']));
    assert_eq!(table.lines().count(), 32769);
    assert_eq!(record["layer_id"], r"run\t=SUM(1,2)\r\n+2\\t");
    assert_eq!(record["feature_id"], "'@site,\"A\"");
    let now = Instant::now();
    let metadata = serde_json::json!({"analysis":"Route Coverage"});
    let text = json(&metadata, &study, || false).unwrap();
    let elapsed = now.elapsed();
    assert!(text.contains(r#""feature_id":"@site,\"A\"""#));
    assert!(text.contains(r#""layer_id":"run\t=SUM(1,2)\r\n+2\\t""#));
    assert!(!text.contains("result_csv"));
    assert_eq!(text.matches("\"spans\":[").count(), 32768);
    let cancel = CancellationToken::new();
    let mut blocks = 0;
    let mut canceled_at = None;
    let partial = json(&metadata, &study, || {
        blocks += 1;
        if blocks == 256 {
            cancel.cancel();
            canceled_at = Some(Instant::now());
        }
        cancel.is_canceled()
    });
    let latency = canceled_at.unwrap().elapsed();
    assert!(partial.is_err());
    assert_eq!(blocks, 256);
    eprintln!(
        "32,768 spans. CSV {} bytes in {:?}, JSON {} bytes in {:?}, cancel detected at block 256 and returned in {:?}",
        table.len(),
        csv_time,
        text.len(),
        elapsed,
        latency
    );
}

#[test]
fn route_eligibility_skips_empty_tracks_and_stops() {
    use crate::analysis::{
        jobs::CancellationToken,
        route_input::{RouteSource, read_routes},
    };
    let cancel = CancellationToken::new();
    let lines=read_routes(&RouteSource::Gpx(r#"<gpx><trk><trkseg/><trkseg/></trk><trk><trkseg><trkpt lat="1" lon="3"/><trkpt lat="1" lon="3"/></trkseg></trk><trk><trkseg/><trkseg><trkpt lat="1" lon="3"/><trkpt lat="2" lon="3"/></trkseg></trk></gpx>"#),&cancel).unwrap();
    assert_eq!(eligibility(&lines, &cancel).unwrap(), [false, false, true]);
    cancel.cancel();
    assert!(eligibility(&lines, &cancel).is_none());
}
