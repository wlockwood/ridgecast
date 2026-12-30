//! Select map points and resolve a road line for the existing route study.
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::PathBuf;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::analysis::jobs::CancellationToken;
use crate::analysis::route_input::{RouteOrigin, RouteSample, RouteSegment, StudyRoute};
use crate::app::RidgeCastApp;
use crate::app::vector_render::{VectorRenderCache, route_point_visible};
use crate::vector_layers::VectorOverlay;
use eframe::egui;
use walkers::{Position, Projector};

mod offline;
mod road_controls;

const MAX_VIA: usize = 18;
const MAX_POINTS: usize = 100_000;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const ROUTING_HOST: &str = "https://routing.openstreetmap.de";
const ROUTE_NAME: &str = "Planned drive (OSRM / OpenStreetMap)";

type Point = (f64, f64); // Latitude, longitude.

#[derive(Clone, Copy, PartialEq)]
enum Pick {
    Start,
    Via,
    End,
}

#[derive(Default)]
pub(in crate::app::ui) struct RoutePlan {
    pub(super) selected: bool,
    epoch: u64,
    start: Option<Point>,
    via: Vec<Point>,
    end: Option<Point>,
    pick: Option<Pick>,
    route: Option<VectorOverlay>,
    render: VectorRenderCache,
    pending: Option<Pending>,
    error: Option<String>,
    local: bool,
    roads: road_controls::RoadData,
}

enum Directions {
    Local(PathBuf),
    Online,
}

struct Pending {
    cancel: CancellationToken,
    receiver: mpsc::Receiver<Result<VectorOverlay, String>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl RoutePlan {
    pub(in crate::app::ui) fn route(&self, epoch: u64) -> Option<&VectorOverlay> {
        (self.selected && self.epoch == epoch)
            .then_some(self.route.as_ref())
            .flatten()
    }

    fn points(&self) -> impl Iterator<Item = Point> + '_ {
        self.start
            .into_iter()
            .chain(self.via.iter().copied())
            .chain(self.end)
    }

    fn invalidate(&mut self) {
        self.pending = None;
        self.route = None;
        self.render = Default::default();
        self.error = None;
    }

    pub(in crate::app::ui) fn cancel_pick(&mut self) {
        self.pick = None;
    }

    pub(in crate::app::ui) fn picking(&self) -> bool {
        self.selected && self.pick.is_some()
    }

    pub(in crate::app::ui) fn place(&mut self, lat: f64, lon: f64) {
        if !route_point_visible(lat) || !(-180.0..=180.0).contains(&lon) {
            return;
        }
        let point = (lat, lon);
        match self.pick.take() {
            Some(Pick::Start) => self.start = Some(point),
            Some(Pick::Via) if self.via.len() < MAX_VIA => self.via.push(point),
            Some(Pick::End) => self.end = Some(point),
            _ => return,
        }
        self.invalidate();
    }

    pub(in crate::app::ui) fn paint(
        &mut self,
        ui: &egui::Ui,
        projector: &Projector,
        rect: egui::Rect,
    ) {
        if !self.selected {
            return;
        }
        if let Some(route) = &self.route
            && let Some(frame) =
                self.render
                    .frame(std::slice::from_ref(route), projector, rect, ui.ctx())
        {
            frame.paint(ui, rect);
        }
        let markers = self
            .start
            .map(|p| (p, "Start".into()))
            .into_iter()
            .chain(
                self.via
                    .iter()
                    .enumerate()
                    .map(|(i, &p)| (p, (i + 1).to_string())),
            )
            .chain(self.end.map(|p| (p, "End".into())));
        let color = egui::Color32::from_rgb(93, 222, 251);
        for ((lat, lon), label) in markers {
            let pos = projector.project(Position::new(lon, lat)).to_pos2();
            if rect.expand(10.0).contains(pos) {
                ui.painter().circle_filled(pos, 9.0, color);
                ui.painter().text(
                    pos + egui::vec2(0.0, -11.0),
                    egui::Align2::CENTER_BOTTOM,
                    label,
                    egui::FontId::proportional(13.0),
                    color,
                );
                ui.painter()
                    .circle_stroke(pos, 9.0, egui::Stroke::new(2.0, egui::Color32::BLACK));
            }
        }
    }

    fn request(&mut self, ctx: &egui::Context, source: Directions) {
        let points: Vec<_> = self.points().collect();
        let (sender, receiver) = mpsc::channel();
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let ctx = ctx.clone();
        self.invalidate();
        self.local = matches!(source, Directions::Local(_));
        self.pending = Some(Pending { cancel, receiver });
        std::thread::spawn(move || {
            let result = match source {
                Directions::Local(root) => {
                    offline::exclusive(|| offline::route(&root, &points, &worker_cancel))
                }
                Directions::Online => fetch_route(&points, &worker_cancel),
            };
            if !worker_cancel.is_canceled() {
                let _ = sender.send(result);
                ctx.request_repaint();
            }
        });
    }
}

impl RidgeCastApp {
    pub(super) fn route_plan_controls(&mut self, ui: &mut egui::Ui) {
        let can_pick = !self.tile_manager.active && !self.map_3d.active();
        let plan = &mut self.analysis.route_plan;
        let mut pick = None;
        ui.horizontal_wrapped(|ui| {
            for (label, kind, allowed, help) in [
                ("Set start", Pick::Start, true, "Pick the start on the map."),
                ("Set end", Pick::End, true, "Pick the destination on the map."),
                ("Add midpoint", Pick::Via, plan.via.len() < MAX_VIA, "Add a stop before the destination. Midpoints are visited in the order you add them."),
            ] {
                if ui.add_enabled(can_pick && allowed, egui::Button::new(label).selected(plan.pick == Some(kind)))
                    .on_hover_text(help)
                    .on_disabled_hover_text(if can_pick { "This route has the maximum of 18 midpoints." } else { "Use the 2D map with Tile Manager closed to place points." })
                    .clicked()
                {
                    pick = Some(kind);
                }
            }
            if ui.add_enabled(plan.points().next().is_some(), egui::Button::new("Clear points"))
                .on_hover_text("Remove the start, destination, midpoints and driving route.")
                .clicked()
            {
                plan.start = None;
                plan.end = None;
                plan.via.clear();
                plan.cancel_pick();
                plan.invalidate();
            }
        });
        if let Some(pick) = pick {
            plan.pick = (plan.pick != Some(pick)).then_some(pick);
            self.packet_delivery.map_interaction = Default::default();
            self.site_scan.site_workbench.picking_targets = false;
        }
        if let Some(pick) = plan.pick {
            let target = match pick {
                Pick::Start => "the start",
                Pick::Via => "a midpoint",
                Pick::End => "the destination",
            };
            ui.label(format!(
                "Click the 2D map to place {target}. Press Esc to cancel."
            ));
        }
        let show_point = |ui: &mut egui::Ui, label: &str, (lat, lon): Point| {
            ui.label(format!("{label}  {lat:.5}, {lon:.5}"));
        };
        if let Some(start) = plan.start {
            show_point(ui, "Start", start);
        }
        let mut remove = None;
        for (i, &point) in plan.via.iter().enumerate() {
            ui.push_id(i, |ui| {
                ui.horizontal(|ui| {
                    show_point(ui, &format!("Midpoint {}", i + 1), point);
                    if ui
                        .button("Remove")
                        .on_hover_text("Remove this midpoint from the route.")
                        .clicked()
                    {
                        remove = Some(i);
                    }
                });
            });
        }
        if let Some(i) = remove {
            plan.via.remove(i);
            plan.invalidate();
        }
        if let Some(end) = plan.end {
            show_point(ui, "End", end);
        }
        plan.roads.show(ui, plan.pending.is_some());
        ui.weak("Using online routing sends these coordinates to FOSSGIS, which logs requests.");
        ui.hyperlink_to(
            "Routing service",
            "https://routing.openstreetmap.de/about.html",
        )
        .on_hover_text("See information about the OSRM service operated by FOSSGIS.");
        if plan.pending.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Getting directions…");
                if ui
                    .button("Cancel directions")
                    .on_hover_text("Discard the pending directions request.")
                    .clicked()
                {
                    plan.pending = None;
                }
            });
        } else {
            if let Some(layer) = &plan.route {
                ui.label(&layer.name);
            }
            let points_ready = plan.start.is_some() && plan.end.is_some() && !plan.picking();
            let online = !road_controls::work_offline();
            let root = plan.roads.available_root();
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(points_ready && root.is_some(), egui::Button::new("Get directions"))
                    .on_hover_text("Find a driving route through these points using the installed OpenStreetMap roads.")
                    .on_disabled_hover_text(if points_ready { "Install regional road data and wait for it to be ready." } else { "Set the start and end and finish placing points." })
                    .clicked()
                    && let Some(root) = root
                {
                    plan.request(ui.ctx(), Directions::Local(root));
                }
                if ui.add_enabled(points_ready && online && plan.pending.is_none(), egui::Button::new("Use online routing"))
                    .on_hover_text("Send these points to FOSSGIS and preview the returned driving route.")
                    .on_disabled_hover_text(if online { "Set the start and end and finish placing points." } else { "Turn off Work offline to use the FOSSGIS service." })
                    .clicked()
                {
                    plan.request(ui.ctx(), Directions::Online);
                }
            });
        }
        if let Some(error) = &plan.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
    }

    pub(super) fn poll_route_plan(&mut self, ctx: &egui::Context) {
        let plan = &mut self.analysis.route_plan;
        if plan.epoch != self.network_document.epoch {
            *plan = RoutePlan {
                epoch: self.network_document.epoch,
                roads: std::mem::take(&mut plan.roads),
                ..Default::default()
            };
        }
        if plan.roads.poll(
            &self.active_cache_root,
            self.analysis.show_window && plan.selected,
            ctx,
        ) && plan.local
        {
            plan.invalidate();
        }
        if !self.analysis.show_window
            || self.tile_manager.active
            || self.map_3d.active()
            || self.packet_delivery.map_interaction != Default::default()
            || self.site_scan.site_workbench.picking_targets
        {
            plan.cancel_pick();
        }
        let Some(pending) = &plan.pending else { return };
        match pending.receiver.try_recv() {
            Ok(Ok(route)) => {
                plan.pending = None;
                plan.route = Some(route);
            }
            Ok(Err(error)) => {
                plan.pending = None;
                plan.error = Some(error);
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                plan.pending = None;
                plan.error = Some("The directions request ended unexpectedly. Try again.".into());
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
}

fn validate_points(points: &[Point]) -> Result<(), String> {
    if !(2..=MAX_VIA + 2).contains(&points.len())
        || points
            .iter()
            .any(|&(lat, lon)| !route_point_visible(lat) || !(-180.0..=180.0).contains(&lon))
    {
        return Err("Choose a valid start, destination and up to 18 midpoints.".into());
    }
    if points.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err("Consecutive route points must be different.".into());
    }
    Ok(())
}

fn route_url(points: &[Point]) -> Result<String, String> {
    validate_points(points)?;
    let mut url = format!("{ROUTING_HOST}/routed-car/route/v1/driving/");
    for (index, &(lat, lon)) in points.iter().enumerate() {
        if index > 0 {
            url.push(';');
        }
        let _ = write!(url, "{lon:.7},{lat:.7}");
    }
    url.push_str("?overview=full&geometries=geojson&steps=false&generate_hints=false");
    Ok(url)
}

fn fetch_route(points: &[Point], cancel: &CancellationToken) -> Result<VectorOverlay, String> {
    let url = route_url(points)?;
    let client = reqwest::blocking::Client::builder()
        .user_agent(concat!(
            "RidgeCast/",
            env!("CARGO_PKG_VERSION"),
            " (https://github.com/wlockwood/ridgecast)"
        ))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| "Could not start the directions request.")?;
    // Serialize requests across windows and canceled workers. Keep coordinates out of errors.
    static LAST_REQUEST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST_REQUEST
        .try_lock()
        .map_err(|_| "A directions request is still in progress. Try again shortly.")?;
    if last.is_some_and(|time| time.elapsed() < Duration::from_secs(1)) {
        return Err("Wait a second before requesting directions again.".into());
    }
    cancel.check().map_err(|e| e.to_string())?;
    if road_controls::work_offline() {
        return Err("RidgeCast is offline. Install regional roads or use an imported line.".into());
    }
    let started = Instant::now();
    let response = client.get(url).send();
    *last = Some(Instant::now());
    let mut response = response.map_err(
        |_| "Could not reach the directions service. Check your connection and try again.",
    )?;
    let status = response.status();
    if !status.is_success() && status != reqwest::StatusCode::BAD_REQUEST {
        return Err(format!(
            "Directions service returned HTTP {}. Try again later.",
            status.as_u16()
        ));
    }
    let mut data = Vec::new();
    let mut chunk = [0; 16 * 1024];
    loop {
        cancel.check().map_err(|e| e.to_string())?;
        if started.elapsed() >= Duration::from_secs(15) {
            return Err("The directions request timed out. Try again.".into());
        }
        let count = response
            .read(&mut chunk)
            .map_err(|_| "Could not download the full driving route. Try again.")?;
        if count == 0 {
            break;
        }
        if data.len() + count > MAX_RESPONSE_BYTES {
            return Err("The driving route is too large. Choose closer points.".into());
        }
        data.extend_from_slice(&chunk[..count]);
    }
    drop(last);
    decode_route(&data, points.len(), cancel)
}

fn decode_route(
    data: &[u8],
    point_count: usize,
    cancel: &CancellationToken,
) -> Result<VectorOverlay, String> {
    #[derive(serde::Deserialize)]
    struct Reply {
        code: String,
        #[serde(default)]
        routes: Vec<Directions>,
    }
    #[derive(serde::Deserialize)]
    struct Directions {
        geometry: Geometry,
        legs: Vec<serde::de::IgnoredAny>,
    }
    #[derive(serde::Deserialize)]
    struct Geometry {
        #[serde(rename = "type")]
        kind: String,
        coordinates: Vec<[f64; 2]>,
    }
    cancel.check().map_err(|e| e.to_string())?;
    let invalid = "The directions service returned an invalid driving route.";
    let reply: Reply = serde_json::from_slice(data).map_err(|_| invalid)?;
    match reply.code.as_str() {
        "Ok" => {}
        "NoRoute" => {
            return Err(
                "No driving route connects these points. Move a point and try again.".into(),
            );
        }
        "NoSegment" => {
            return Err(
                "A route point could not be matched to a drivable road. Move it closer to a road."
                    .into(),
            );
        }
        _ => return Err("The directions service could not route these points.".into()),
    }
    let [route] = reply.routes.as_slice() else {
        return Err(invalid.into());
    };
    let geometry = &route.geometry;
    if route.legs.len() + 1 != point_count || geometry.kind != "LineString" {
        return Err(invalid.into());
    }
    build_route(
        geometry.coordinates.iter().map(|&[lon, lat]| (lat, lon)),
        "osrm-driving",
        ROUTE_NAME,
        cancel,
    )
}

fn build_route(
    geometry: impl IntoIterator<IntoIter: ExactSizeIterator<Item = Point>, Item = Point>,
    id: &str,
    title: &str,
    cancel: &CancellationToken,
) -> Result<VectorOverlay, String> {
    let geometry = geometry.into_iter();
    if !(2..=MAX_POINTS).contains(&geometry.len()) {
        return Err(
            "The driving route has too few or too many points. Adjust the route points.".into(),
        );
    }
    let mut samples = Vec::with_capacity(geometry.len());
    for (lat, lon) in geometry {
        cancel.check().map_err(|e| e.to_string())?;
        if !route_point_visible(lat) || !(-180.0..=180.0).contains(&lon) {
            return Err("The driving route contains invalid coordinates.".into());
        }
        samples.push(RouteSample {
            lat,
            lon,
            elevation_m: None,
            time: None,
        });
    }
    let segment = RouteSegment { samples };
    if segment.geometry().nth(1).is_none() {
        return Err("The selected points resolve to a driving route with no distance. Move them farther apart.".into());
    }
    let mut layer = VectorOverlay::from_route(
        StudyRoute {
            feature_id: id.into(),
            name: Some(title.into()),
            origin: RouteOrigin::PlannedRoute,
            segments: vec![segment],
        },
        cancel,
    )?;
    layer.stroke_color = [93, 222, 251, 255];
    layer.stroke_width = 3.0;
    Ok(layer)
}

#[cfg(test)]
pub(super) fn exercise_planned_drive(app: &mut RidgeCastApp, ctx: &egui::Context) {
    let plan = &mut app.analysis.route_plan;
    plan.selected = true;
    plan.pick = Some(Pick::Start);
    plan.place(43.25, -78.754);
    plan.pick = Some(Pick::End);
    plan.place(43.25, -78.746);
    plan.pick = Some(Pick::Via);
    plan.place(43.252, -78.75);
    assert_eq!(
        route_url(&plan.points().collect::<Vec<_>>()).unwrap(),
        concat!(
            "https://routing.openstreetmap.de/routed-car/route/v1/driving/",
            "-78.7540000,43.2500000;-78.7500000,43.2520000;-78.7460000,43.2500000",
            "?overview=full&geometries=geojson&steps=false&generate_hints=false"
        )
    );
    assert!(!app.route_ready());
    let (sender, receiver) = mpsc::channel();
    let cancel = CancellationToken::new();
    let reply = br#"{"code":"Ok","routes":[{"legs":[{},{}],"geometry":{"type":"LineString",
        "coordinates":[[-78.754,43.25],[-78.754,43.252],[-78.75,43.252],[-78.746,43.25]]}}]}"#;
    sender.send(decode_route(reply, 3, &cancel)).unwrap();
    app.analysis.route_plan.pending = Some(Pending { cancel, receiver });
    app.poll_route_plan(ctx);
    assert!(app.route_ready());
    app.start_analysis(ctx, super::AnalysisKindUi::RouteCoverage);
    assert_eq!(
        app.analysis.running,
        Some(super::AnalysisKindUi::RouteCoverage)
    );
}

#[cfg(test)]
pub(super) fn exercise_offline_drive(
    app: &mut RidgeCastApp,
    ctx: &egui::Context,
    root: &std::path::Path,
) {
    let extract = root.join("offline-coverage-test.osm.pbf");
    let offset = (43.25, -78.754);
    std::fs::write(&extract, offline::road_extract(offset)).unwrap();
    offline::import(root, &extract, &CancellationToken::new(), |_| {}).unwrap();
    let plan = &mut app.analysis.route_plan;
    plan.selected = true;
    plan.start = Some(offset);
    plan.via = vec![(offset.0, offset.1 + 0.005)];
    plan.end = Some((offset.0, offset.1 + 0.01));
    plan.request(ctx, Directions::Local(root.to_owned()));
    let start = Instant::now();
    while app.analysis.route_plan.pending.is_some() && start.elapsed() < Duration::from_secs(5) {
        app.poll_route_plan(ctx);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(app.route_ready(), "{:?}", app.analysis.route_plan.error);
    app.start_analysis(ctx, super::AnalysisKindUi::RouteCoverage);
    assert_eq!(
        app.analysis.running,
        Some(super::AnalysisKindUi::RouteCoverage)
    );
}

#[cfg(test)]
pub(super) fn edit_planned_drive(app: &mut RidgeCastApp) {
    app.analysis.route_plan.pick = Some(Pick::End);
    app.analysis.route_plan.place(43.25, -78.745);
    assert!(!app.route_ready());
    assert!(app.route_preview().is_none());
}

#[test]
fn route_plan_rejects_unsnapped_and_zero_length_routes() {
    let cancel = CancellationToken::new();
    assert!(
        decode_route(br#"{"code":"NoSegment"}"#, 2, &cancel)
            .unwrap_err()
            .contains("drivable road")
    );
    assert!(
        decode_route(
            br#"{"code":"Ok","routes":[{"legs":[{}],"geometry":{"type":"LineString","coordinates":[[-78,43],[-78,43]]}}]}"#,
            2,
            &cancel
        )
        .unwrap_err()
        .contains("no distance")
    );
}
