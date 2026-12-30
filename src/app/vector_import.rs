//! Single active, cancellable vector import/relink with document epoch checks.
use super::{NetworkCommand, RidgeCastApp};
use crate::analysis::route_input::RouteOrigin;
use crate::vector_layers::{RouteSelection, VectorOverlay};
use eframe::egui;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

#[derive(Default)]
pub(crate) struct VectorImportState {
    cancel: Arc<AtomicBool>,
    pending: Option<VectorReply>,
    receiver: Option<mpsc::Receiver<VectorReply>>,
}
/// Worker result. `epoch` is the document epoch at launch; replies from an older document
/// are discarded. `relink` is the id of the overlay being re-pointed, if any.
struct VectorReply {
    chosen: bool,
    epoch: u64,
    relink: Option<String>,
    layers: Vec<VectorOverlay>,
    errors: Vec<String>,
}
impl VectorImportState {
    /// Signals the worker to stop and drops the receiver so a late reply is ignored.
    pub(crate) fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.receiver = None;
        self.pending = None;
    }
    pub(crate) fn busy(&self) -> bool {
        self.receiver.is_some() || self.pending.is_some()
    }
}
impl RidgeCastApp {
    /// Starts a file picker and import on a worker thread (no-op while one is active).
    /// With `relink` set, a single file replaces that overlay's source instead of adding layers.
    pub(crate) fn import_vector_layers(
        &mut self,
        ctx: &eframe::egui::Context,
        relink: Option<String>,
    ) {
        if self.vectors.import.busy() {
            return;
        }
        self.vectors.import.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.vectors.import.cancel.clone();
        let epoch = self.network_document.epoch;
        let (tx, rx) = mpsc::channel();
        self.vectors.import.receiver = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let picker = rfd::AsyncFileDialog::new()
                .add_filter("Vector Files", &["kml", "kmz", "geojson", "json", "gpx"]);
            let paths: Vec<PathBuf> = if relink.is_some() {
                pollster::block_on(picker.pick_file())
                    .map(|file| vec![file.path().to_path_buf()])
                    .unwrap_or_default()
            } else {
                pollster::block_on(picker.pick_files())
                    .unwrap_or_default()
                    .iter()
                    .map(|file| file.path().to_path_buf())
                    .collect()
            };
            let mut layers = Vec::new();
            let mut errors = Vec::new();
            // An over-limit pick imports nothing rather than an arbitrary prefix.
            if paths.len() > 64 {
                errors.push(
                    "Choose at most 64 vector files per import. No layers were imported.".into(),
                );
            }
            for path in paths
                .into_iter()
                .take(if errors.is_empty() { 64 } else { 0 })
            {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let path = path.canonicalize().unwrap_or(path);
                match crate::vector_layers::load_vector_file_cancellable(&path, &cancel) {
                    Ok(layer) => layers.push(layer),
                    Err(error) => errors.push(error),
                }
            }
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(VectorReply {
                    chosen: false,
                    epoch,
                    relink,
                    layers,
                    errors,
                });
                ctx.request_repaint();
            }
        });
    }
    /// Applies a finished import on the UI thread, unless the document changed since launch.
    pub(crate) fn poll_vector_import(&mut self, ctx: &eframe::egui::Context) {
        if self.vectors.import.pending.is_some() {
            self.vectors.import.choose(ctx, self.network_document.epoch);
            return;
        }
        let Some(rx) = &self.vectors.import.receiver else {
            return;
        };
        let reply = match rx.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.vectors.import.receiver = None;
                return;
            }
        };
        self.vectors.import.receiver = None;
        if reply.epoch != self.network_document.epoch {
            return;
        }
        if !reply.chosen
            && reply
                .layers
                .iter()
                .any(|l| l.routes_v1.as_ref().is_some_and(|r| !r.is_empty()))
        {
            self.vectors.import.pending = Some(reply);
            ctx.request_repaint();
            return;
        }
        let before = self.vectors.overlays.clone();
        if let Some(id) = reply.relink {
            if let (Some(old), Some(new)) = (
                self.vectors
                    .overlays
                    .iter_mut()
                    .find(|layer| layer.id == id),
                reply.layers.into_iter().next(),
            ) {
                old.source_path = new.source_path;
                old.storage_mode = new.storage_mode;
                old.features = new.features;
                old.routes_v1 = new.routes_v1;
                old.route_selection = new.route_selection;
                old.load_error = None;
            }
        } else {
            self.vectors.overlays.extend(reply.layers);
        }
        self.finish_vector_edit(before);
        if !reply.errors.is_empty() {
            self.error_dialog = Some(reply.errors.join("\n"));
        }
    }
    /// If overlays differ from `before`, records an undoable command and saves the network.
    pub(crate) fn finish_vector_edit(&mut self, before: Vec<VectorOverlay>) {
        if before != self.vectors.overlays {
            let after = self.vectors.overlays.clone();
            self.mesh.config.vector_overlays = after.clone();
            self.push_command(NetworkCommand::VectorLayersChanged { before, after });
            self.save_network();
        }
    }
}
fn route_selector(ui: &mut egui::Ui, layer: &mut VectorOverlay) {
    let Some(routes) = &layer.routes_v1 else {
        return;
    };
    ui.strong(&layer.name);
    ui.label("Lines are straight connections between supplied points. Waypoints stay separate.");
    if ui
        .selectable_label(layer.route_selection.is_none(), "All lines")
        .on_hover_text("Import every line and segment in this layer.")
        .clicked()
    {
        layer.route_selection = None;
    }
    let row = ui.spacing().interact_size.y;
    egui::ScrollArea::vertical()
        .id_salt("routes")
        .max_height(5. * row)
        .show_rows(ui, row, routes.len(), |ui, rows| {
            for index in rows {
                let route = &routes[index];
                let kind = match route.origin {
                    RouteOrigin::Track => "Track",
                    RouteOrigin::PlannedRoute => "Planned route",
                    RouteOrigin::GeoJson => "GeoJSON",
                    RouteOrigin::Kml => "KML",
                };
                let name = route.name.as_deref().unwrap_or(&route.feature_id);
                let selected = layer
                    .route_selection
                    .as_ref()
                    .is_some_and(|s| s.index == index);
                if ui
                    .add_enabled(
                        route.has_samples(),
                        egui::Button::selectable(
                            selected,
                            format!("{} · {kind} · {name}", index + 1),
                        )
                        .truncate(),
                    )
                    .on_hover_text(format!(
                        "Choose {name} ({}) and then select the segments to import.",
                        route.feature_id
                    ))
                    .on_disabled_hover_text("This track has no recorded samples.")
                    .clicked()
                    && !selected
                {
                    layer.route_selection = Some(RouteSelection {
                        index,
                        feature_id: route.feature_id.clone(),
                        segment: None,
                    });
                }
            }
        });
    let selection = &mut layer.route_selection;
    ui.add_enabled_ui(selection.is_some(), |ui| {
        if ui
            .selectable_label(
                selection.as_ref().is_some_and(|s| s.segment.is_none()),
                "All segments",
            )
            .on_hover_text("Keep all segments of this route separate.")
            .on_disabled_hover_text("Choose a route to select individual segments.")
            .clicked()
            && let Some(s) = selection
        {
            s.segment = None;
        }
    });
    if let Some(s) = selection {
        let segments = &routes[s.index].segments;
        egui::ScrollArea::vertical()
            .id_salt(("segments", s.index))
            .max_height(4. * row)
            .show_rows(ui, row, segments.len(), |ui, rows| {
                for i in rows {
                    let samples = segments[i].samples.len();
                    ui.add_enabled_ui(samples > 0, |ui| {
                        ui.selectable_value(
                            &mut s.segment,
                            Some(i),
                            format!("Segment {} ({} samples)", i + 1, samples),
                        )
                        .on_hover_text(
                            "Import this segment only. Repeated samples retain their timestamps.",
                        )
                        .on_disabled_hover_text("This segment has no recorded samples.");
                    });
                }
            });
    }
}

impl VectorImportState {
    fn choose(&mut self, ctx: &egui::Context, epoch: u64) {
        let Some(reply) = &mut self.pending else {
            return;
        };
        if reply.epoch != epoch {
            self.cancel();
            return;
        }
        let mut apply = false;
        let mut cancel = false;
        egui::Window::new("Import route lines")
            .default_width(420.)
            .collapsible(false)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(420.)
                    .show(ui, |ui| {
                        for layer in &mut reply.layers {
                            if layer.routes_v1.as_ref().is_some_and(|r| !r.is_empty()) {
                                ui.push_id(layer.id.clone(), |ui| route_selector(ui, layer));
                                ui.separator();
                            }
                        }
                    });
                ui.label("Points and polygons stay in the layer.");
                ui.label("Embedded routes include recorded times and elevations.");
                ui.horizontal(|ui| {
                    apply = ui
                        .button("Import")
                        .on_hover_text("Import the selected lines and other geometry.")
                        .clicked();
                    cancel = ui
                        .button("Cancel")
                        .on_hover_text("Discard this import without changing the project.")
                        .clicked();
                });
            });
        if cancel {
            self.cancel();
            return;
        }
        if apply && let Some(mut reply) = self.pending.take() {
            let cancel = self.cancel.clone();
            let (tx, rx) = mpsc::channel();
            self.receiver = Some(rx);
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let mut layers = Vec::new();
                for layer in reply.layers {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    match layer.into_selected(&cancel) {
                        Ok(layer) => layers.push(layer),
                        Err(e) => reply.errors.push(e),
                    }
                }
                reply.layers = layers;
                reply.chosen = true;
                let _ = tx.send(reply);
                ctx.request_repaint();
            });
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;
    use egui::{Event, Key, Modifiers};

    #[test]
    fn route_selector_mouse_keyboard_help_and_high_dpi() {
        use crate::analysis::route_input::{RouteSource, read_routes};
        let routes = read_routes(
            &RouteSource::Gpx(
                r#"<gpx><trk><name>Empty</name><trkseg/></trk><trk><name>Trail</name>
        <trkseg><trkpt lat="1" lon="2"/><trkpt lat="1" lon="3"/></trkseg>
        <trkseg><trkpt lat="1" lon="4"/><trkpt lat="1" lon="5"/></trkseg><trkseg/></trk></gpx>"#,
            ),
            &Default::default(),
        )
        .unwrap();
        let mut layer = VectorOverlay {
            routes_v1: Some(routes.into()),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(2.);
        let mut n = 0;
        let mut frame = |events: Vec<Event>| {
            n += 1;
            let input = egui::RawInput {
                time: Some(n as f64 / 10.),
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600., 600.),
                )),
                ..Default::default()
            };
            let out = ctx.run_test_frame(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| route_selector(ui, &mut layer));
            });
            let labels = out
                .shapes
                .into_iter()
                .filter_map(|s| match s.shape {
                    egui::Shape::Text(t) => Some((
                        t.galley.text().to_owned(),
                        t.visual_bounding_rect().center(),
                    )),
                    _ => None,
                })
                .collect::<std::collections::HashMap<_, _>>();
            (labels, layer.route_selection.clone())
        };
        frame(vec![]);
        frame(vec![Event::PointerMoved(egui::pos2(500., 500.))]);
        let (labels, _) = frame(vec![]);
        let disabled = labels["All segments"];
        frame(vec![Event::PointerMoved(disabled)]);
        let mut help = false;
        for _ in 0..16 {
            help |= frame(vec![])
                .0
                .contains_key("Choose a route to select individual segments.");
        }
        assert!(
            help,
            "Pointer at {disabled:?}, labels {:?}",
            frame(vec![]).0
        );
        let click = |pos, pressed| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        assert!(
            frame(vec![click(disabled, true), click(disabled, false)])
                .1
                .is_none()
        );
        let blank = frame(vec![]).0["1 · Track · Empty"];
        frame(vec![Event::PointerMoved(blank)]);
        frame(vec![click(blank, true)]);
        assert!(frame(vec![click(blank, false)]).1.is_none());
        for label in ["2 · Track · Trail", "Segment 2 (2 samples)"] {
            let pos = frame(vec![]).0[label];
            frame(vec![Event::PointerMoved(pos)]);
            frame(vec![click(pos, true)]);
            frame(vec![click(pos, false)]);
        }
        let empty = frame(vec![]).0["Segment 3 (0 samples)"];
        frame(vec![Event::PointerMoved(empty)]);
        frame(vec![click(empty, true)]);
        frame(vec![click(empty, false)]);
        assert_eq!(frame(vec![]).1.unwrap().segment, Some(1));
        assert_eq!(frame(vec![]).1.unwrap().index, 1);
        for _ in 0..8 {
            if frame(vec![]).1.is_none() {
                break;
            }
            for key in [Key::Tab, Key::Enter] {
                for pressed in [true, false] {
                    frame(vec![Event::Key {
                        key,
                        physical_key: Some(key),
                        pressed,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    }]);
                }
            }
        }
        assert!(frame(vec![]).1.is_none());
        assert_eq!(ctx.pixels_per_point(), 2.);
    }
}
