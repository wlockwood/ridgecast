use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};

use egui::{Key, Modifiers, PointerButton, Pos2, Rect, Vec2};
use walkers::Position;

use crate::app::RidgeCastApp;
use crate::app::coverage_workspace::ActiveCoverageOverlay;
use crate::app::packet_delivery::PacketMapInteraction;
use crate::engine::download_tracker::{self, DownloadControlState};
use crate::engine::terrain::RasterBounds;
use crate::graph::models::NodeId;
use crate::map::scene_3d::{
    camera::{
        DEFAULT_TILT_DEG, MAX_MERCATOR_LATITUDE, MAX_TILT_DEG, MAX_ZOOM, MIN_ZOOM, Relief,
        SceneCamera, SceneFrame, ViewAnchor, geo_to_world, world_to_geo,
    },
    imagery::ImageryCache,
    network::SceneTarget,
    render,
    terrain::{GeoPoint, TerrainCache, TerrainTile},
    tint::Tint,
};
use crate::map::tiles::BaseMap;

pub(crate) mod coverage;
mod measure;
mod network;
mod path;
#[cfg(test)]
mod qualification;

const ORBIT_DEGREES_PER_POINT: f64 = 0.25;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MapDimension {
    #[default]
    TwoD,
    ThreeD,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct CameraIntent {
    epoch: u64,
    anchor: [f64; 3],
    revision: u64,
}

impl CameraIntent {
    pub(crate) fn longitude(self) -> f64 {
        self.anchor[0]
    }
}

pub(crate) enum MapViewCommand {
    Center {
        position: Position,
        zoom: Option<f64>,
    },
}

struct ReliefTransition {
    from: f64,
    start: f64,
    duration: f64,
}

impl ReliefTransition {
    fn factor(&self, target: f64, now: f64) -> f64 {
        let progress = ((now - self.start) / self.duration).clamp(0.0, 1.0);
        if progress >= 1.0 {
            return target;
        }
        let eased = progress * progress * (3.0 - 2.0 * progress);
        (target - self.from).mul_add(eased, self.from)
    }
}

pub(crate) struct Map3dState {
    mode: MapDimension,
    support: Result<u32, String>,
    epoch: u64,
    revision: u64,
    pending_mode: Option<MapDimension>,
    pending_fit: Option<([f64; 4], CameraIntent)>,
    gpu_clear_pending: bool,
    bearing: f64,
    tilt: f64,
    relief: Relief,
    relief_transition: Option<ReliefTransition>,
    orbit_primary: bool,
    show_surface: bool,
    show_tint: bool,
    tint: Tint,
    target_elevation: f64,
    previous_anchor: Option<GeoPoint>,
    original_flat_view: Option<ViewAnchor>,
    cache_dir: PathBuf,
    terrain: TerrainCache,
    imagery: ImageryCache,
    network: network::NetworkCache,
    pub(crate) coverage: coverage::CoverageScene,
    selection_frame: Option<SceneFrame>,
    view_selection: Option<PendingViewSelection>,
    pub(super) path_start: Option<NodeId>,
    path_mesh: path::PathMeshCache,
    profile_display: path::Display,
    menu_target: Option<SceneTarget>,
    menu_point: Option<GeoPoint>,
    measurement: Option<measure::Measurement>,
    menu_pos: Option<Pos2>,
    next_pick: u64,
    pending_pick: Option<PendingScenePick>,
}

struct PendingViewSelection {
    camera: CameraIntent,
    frame: SceneFrame,
    topology: u64,
    document_revision: u64,
    previous: HashSet<NodeId>,
    replies: mpsc::Receiver<HashSet<NodeId>>,
}

struct PendingScenePick {
    sequence: u64,
    intent: ScenePickIntent,
    position: Pos2,
    toggle: bool,
    targets: Arc<[SceneTarget]>,
    replies: mpsc::Receiver<render::PickResult>,
    retries: u8,
}

#[derive(Clone, Copy, PartialEq)]
struct ScenePickIntent {
    camera: CameraIntent,
    terrain: u64,
    network: u64,
    rect: Rect,
    physical_size: [u32; 2],
    pixels_per_point: f32,
}

impl Map3dState {
    pub(crate) fn new(support: Result<u32, String>, cache_dir: PathBuf) -> Self {
        Self {
            mode: MapDimension::TwoD,
            support,
            epoch: 0,
            revision: 0,
            pending_mode: None,
            pending_fit: None,
            gpu_clear_pending: false,
            bearing: 0.0,
            tilt: DEFAULT_TILT_DEG,
            relief: Relief::TrueScale,
            relief_transition: None,
            orbit_primary: false,
            show_surface: false,
            show_tint: false,
            tint: Tint::default(),
            target_elevation: 0.0,
            previous_anchor: None,
            original_flat_view: None,
            cache_dir,
            terrain: TerrainCache::default(),
            imagery: ImageryCache::default(),
            network: network::NetworkCache::default(),
            coverage: coverage::CoverageScene::default(),
            selection_frame: None,
            view_selection: None,
            path_start: None,
            path_mesh: Default::default(),
            profile_display: Default::default(),
            menu_target: None,
            menu_point: None,
            measurement: None,
            menu_pos: None,
            next_pick: 0,
            pending_pick: None,
        }
    }

    pub(crate) fn active(&self) -> bool {
        self.mode == MapDimension::ThreeD
    }

    pub(super) fn screen_right(&self, distance: f32) -> Vec2 {
        let heading = if self.active() {
            self.bearing.to_radians() as f32
        } else {
            0.0
        };
        Vec2::angled(heading) * distance
    }
    pub(crate) fn scene_has_missing_terrain(&self) -> bool {
        let terrain = self.terrain.status();
        self.active() && (terrain.ready == 0 || terrain.missing > 0)
    }

    pub(crate) fn replace_document(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.gpu_clear_pending |= self.active();
        self.mode = MapDimension::TwoD;
        self.pending_mode = None;
        self.path_start = None;
        self.relief = Relief::TrueScale;
        self.show_surface = false;
        self.show_tint = false;
        self.original_flat_view = None;
        self.reset_angles();
        self.release_scene();
    }

    pub(crate) fn cache_directory(&self) -> PathBuf {
        self.cache_dir.clone()
    }
    pub(crate) fn rebind_cache(&mut self, cache_dir: PathBuf) {
        self.cache_dir = cache_dir;
        self.terrain.reset();
        self.imagery.reset();
        self.tint = Tint::default();
        self.measurement = None;
        self.network = Default::default();
        self.target_elevation = 0.0;
        self.previous_anchor = None;
        self.selection_frame = None;
        self.view_selection = None;
        self.pending_pick = None;
    }

    pub(super) fn clear_in_flat_pane(&mut self, ui: &egui::Ui, viewport: Rect) {
        if std::mem::take(&mut self.gpu_clear_pending) {
            ui.painter().add(render::clear_callback(viewport));
        }
    }

    fn release_scene(&mut self) {
        self.terrain.reset();
        self.imagery.reset();
        self.tint = Tint::default();
        self.measurement = None;
        self.network = Default::default();
        self.coverage = coverage::CoverageScene::default();
        self.selection_frame = None;
        self.view_selection = None;
        self.path_mesh = Default::default();
        self.target_elevation = 0.0;
        self.previous_anchor = None;
        self.menu_pos = None;
        self.menu_target = None;
        self.menu_point = None;
        self.orbit_primary = false;
        self.relief_transition = None;
        self.camera_changed();
    }

    fn camera_changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.pending_fit = None;
        self.pending_pick = None;
    }

    fn reset_angles(&mut self) {
        self.bearing = 0.0;
        self.tilt = DEFAULT_TILT_DEG;
        self.camera_changed();
    }

    fn orbit(&mut self, bearing: f64, tilt: f64) {
        self.bearing = (self.bearing + bearing).rem_euclid(360.0);
        self.tilt = (self.tilt + tilt).clamp(0.0, MAX_TILT_DEG);
        self.camera_changed();
    }

    fn camera(&self, anchor: ViewAnchor) -> SceneCamera {
        let mut camera = SceneCamera::new(anchor);
        camera.bearing_deg = self.bearing;
        camera.tilt_deg = self.tilt;
        camera.relief_factor = self.relief.factor();
        camera.target_elevation_m = self.target_elevation;
        camera
    }

    fn relief_factor(&self, now: f64) -> f64 {
        let target = self.relief.factor();
        self.relief_transition
            .as_ref()
            .map_or(target, |transition| transition.factor(target, now))
    }

    fn set_relief(&mut self, relief: Relief, now: f64, duration: f64) {
        let from = self.relief_factor(now);
        self.relief = relief;
        self.relief_transition =
            (duration > 0.0 && from != relief.factor()).then_some(ReliefTransition {
                from,
                start: now,
                duration,
            });
        self.camera_changed();
        self.view_selection = None;
    }

    fn update_anchor(&mut self, center: GeoPoint) {
        if self.previous_anchor != Some(center) {
            self.previous_anchor = Some(center);
            self.target_elevation = self.terrain.ground_elevation(center).unwrap_or_default();
        }
    }

    fn camera_frame(
        &self,
        mut camera: SceneCamera,
        rect: Rect,
        pixels_per_point: f32,
        size: [u32; 2],
    ) -> Option<SceneFrame> {
        let frame = camera.frame(rect, pixels_per_point, size, self.revision)?;
        let (eye, elevation) = world_to_geo(frame.eye());
        if let Some(ground) = self.terrain.ground_elevation(eye)
            && ground + 10.0 > elevation
        {
            camera.minimum_eye_elevation_m = Some(ground + 10.0);
            return camera.frame(rect, pixels_per_point, size, self.revision);
        }
        Some(frame)
    }
}

fn view_anchor(memory: &walkers::MapMemory) -> ViewAnchor {
    let position = memory
        .detached()
        .unwrap_or_else(crate::app::default_map_center);
    ViewAnchor {
        center: GeoPoint {
            lon: super::normalize_lon(position.x()),
            lat: position.y(),
        },
        zoom: memory.zoom(),
    }
}

fn return_to_flat_view(original: ViewAnchor, current: ViewAnchor) -> ViewAnchor {
    if original.center == current.center && original.zoom.clamp(MIN_ZOOM, MAX_ZOOM) == current.zoom
    {
        original
    } else {
        current
    }
}

fn scene_sites_in_view(
    mesh: &crate::graph::routing::MeshNetwork,
    tiles: &[Arc<TerrainTile>],
    frame: &SceneFrame,
) -> HashSet<NodeId> {
    mesh.nodes()
        .filter(|node| !node.hidden && (-90.0..=90.0).contains(&node.lat) && node.lon.is_finite())
        .filter_map(|node| {
            let point = GeoPoint {
                lat: node.lat,
                lon: node.lon,
            };
            let height = tiles
                .iter()
                .find_map(|tile| tile.elevation(point))
                .unwrap_or_default();
            frame.project(geo_to_world(point, height)).map(|_| node.id)
        })
        .collect()
}

fn position(point: GeoPoint) -> Position {
    Position::new(point.lon, point.lat)
}

/// Keep existing flat-map consumers on Walkers' top-down projection.
pub(super) fn flat_bounds(rect: Rect, memory: &walkers::MapMemory) -> (f64, f64, f64, f64) {
    let projector = walkers::Projector::new(rect, memory, crate::app::default_map_center());
    let northwest = projector.unproject(rect.min.to_vec2());
    let southeast = projector.unproject(rect.max.to_vec2());
    (
        northwest.x().min(southeast.x()),
        southeast.y().min(northwest.y()),
        southeast.x().max(northwest.x()),
        northwest.y().max(southeast.y()),
    )
}

pub(super) fn viewport_and_credit(
    ui: &egui::Ui,
    manager: &crate::map::tiles::MapManager,
    map_viewport_size: &mut Option<Vec2>,
) -> (Rect, Option<walkers::sources::Attribution>) {
    let credit = manager.attribution();
    let viewport = ui.available_rect_before_wrap();
    if viewport.width() > 10.0 && viewport.height() > 10.0 {
        *map_viewport_size = Some(viewport.size());
    }
    (viewport, credit)
}

impl RidgeCastApp {
    pub(crate) fn camera_intent(&self) -> CameraIntent {
        let anchor = view_anchor(&self.map_manager.memory);
        CameraIntent {
            epoch: self.network_document.epoch,
            anchor: [anchor.center.lon, anchor.center.lat, anchor.zoom],
            revision: self.map_3d.revision,
        }
    }

    fn map_3d_blocker(&self) -> Option<&str> {
        if let Err(reason) = &self.map_3d.support {
            return Some(reason);
        }
        let latitude = view_anchor(&self.map_manager.memory).center.lat;
        if !(-MAX_MERCATOR_LATITUDE..=MAX_MERCATOR_LATITUDE).contains(&latitude) {
            return Some("Center the map between 85° south and 85° north to enter 3D.");
        }
        if self.tile_manager.active {
            return Some("Finish managing terrain tiles to enter 3D.");
        }
        if crate::app::coverage_export::dialog_is_open() {
            return Some("Close the Coverage Image dialog to enter 3D.");
        }
        if self.packet_delivery.traffic_active() {
            return Some("Close Traffic Simulation to leave its 2D map and enter 3D.");
        }
        if self.packet_delivery.map_interaction != PacketMapInteraction::None {
            return Some("Finish choosing Packet Delivery locations to enter 3D.");
        }
        if self.active_coverage_overlay() != ActiveCoverageOverlay::Rf {
            return Some("Hide the active analysis overlay to enter 3D.");
        }
        if self.effective_view_mode() != crate::app::ViewMode::Global {
            return Some("Choose Normal Network View to enter 3D.");
        }
        if (self.effective_show_site_finder_overlay()
            && (self.site_finder_has_results() || self.site_scan.start_time.is_some()))
            || self.site_scan.site_workbench.picking_targets
            || (self.site_scan.show_site_finder_window
                && self.site_settings.show_resolution_preview)
        {
            return Some("Hide the Site Finder overlay and finish picking targets to enter 3D.");
        }
        if !self.ruler.points.is_empty() {
            return Some("Clear the current ruler to enter 3D.");
        }
        if self.effective_show_amateur_overlay() || self.waev_comparison.map_preview().is_some() {
            return Some("Hide amateur stations and Waev station previews to enter 3D.");
        }
        None
    }

    pub(crate) fn sync_map_dimension(&mut self, ctx: &egui::Context) {
        if self.map_3d.epoch != self.network_document.epoch {
            self.map_3d.replace_document(self.network_document.epoch);
        }
        if self.map_3d.active() && self.map_3d_blocker().is_some() {
            self.set_map_dimension(MapDimension::TwoD, ctx);
        } else if let Some(next_mode) = self.map_3d.pending_mode {
            self.set_map_dimension(next_mode, ctx);
        }
    }

    pub(crate) fn set_map_dimension(&mut self, mode: MapDimension, ctx: &egui::Context) {
        self.map_3d.pending_mode = None;
        if self.map_3d.mode == mode {
            return;
        }
        if mode == MapDimension::ThreeD {
            if self.dragging_node.is_some()
                || self.ruler.anchor_press.is_some()
                || self.lasso_points.is_some()
            {
                self.map_3d.pending_mode = Some(mode);
                return;
            }
            if self.map_3d_blocker().is_some() {
                return;
            }
        }
        let mut anchor = view_anchor(&self.map_manager.memory);
        if mode == MapDimension::TwoD
            && let Some(original) = self.map_3d.original_flat_view.take()
        {
            anchor = return_to_flat_view(original, anchor);
        }
        // center_at converts a Walkers gesture/inertia state to an exact center.
        self.map_manager.memory.center_at(position(anchor.center));
        let zoom = if mode == MapDimension::ThreeD {
            self.map_3d.original_flat_view = Some(anchor);
            anchor.zoom.clamp(MIN_ZOOM, MAX_ZOOM)
        } else {
            anchor.zoom
        };
        let _ = self.map_manager.memory.set_zoom(zoom);
        self.map_3d.gpu_clear_pending = mode == MapDimension::TwoD;
        self.map_3d.mode = mode;
        self.map_3d.release_scene();
        self.link_inspection.hovered_link = None;
        self.link_inspection.hovered_link_is_preview = false;
        self.visible_bounds = None;
        ctx.request_repaint();
    }

    pub(crate) fn apply_map_view(&mut self, command: MapViewCommand) {
        match command {
            MapViewCommand::Center { position, zoom } => {
                let before = view_anchor(&self.map_manager.memory);
                self.map_3d.camera_changed();
                self.map_manager.memory.center_at(position);
                if let Some(zoom) = zoom {
                    let zoom = if self.map_3d.active()
                        && (-MAX_MERCATOR_LATITUDE..=MAX_MERCATOR_LATITUDE).contains(&position.y())
                    {
                        zoom.clamp(MIN_ZOOM, MAX_ZOOM)
                    } else {
                        zoom
                    };
                    let _ = self.map_manager.memory.set_zoom(zoom);
                }
                if self.map_3d.active() && view_anchor(&self.map_manager.memory) != before {
                    self.map_3d.original_flat_view = None;
                }
            }
        }
    }

    pub(crate) fn defer_3d_fit(&mut self, bounds: [f64; 4]) -> bool {
        if !self.map_3d.active() || self.map_3d.epoch != self.network_document.epoch {
            return false;
        }
        self.map_3d.pending_fit = Some((bounds, self.camera_intent()));
        true
    }

    pub(super) fn show_map_dimension_control(&mut self, ui: &mut egui::Ui, menu: bool) {
        let active = self.map_3d.active();
        let blocker = self.map_3d_blocker().map(str::to_owned);
        if !menu {
            ui.horizontal(|ui| {
                if ui
                    .add(super::selection_button(!active, "2D"))
                    .on_hover_text("Show the top-down map for editing and measurement.")
                    .clicked()
                {
                    self.set_map_dimension(MapDimension::TwoD, ui.ctx());
                }
                if ui
                    .add_enabled(
                        active || blocker.is_none(),
                        super::selection_button(active, "3D"),
                    )
                    .on_hover_text("Inspect terrain, sites, and RF paths in 3D.")
                    .on_disabled_hover_text(blocker.as_deref().unwrap_or_default())
                    .clicked()
                {
                    self.set_map_dimension(MapDimension::ThreeD, ui.ctx());
                }
            });
            return;
        }
        let (label, help, target) = if active {
            (
                "Switch to 2D Map",
                "Return to the flat map at the current location and scale.",
                MapDimension::TwoD,
            )
        } else {
            (
                "Switch to 3D Map",
                "Inspect terrain, network sites, links, and RF coverage in perspective.",
                MapDimension::ThreeD,
            )
        };
        if ui
            .add_enabled(active || blocker.is_none(), egui::Button::new(label))
            .on_hover_text(help)
            .on_disabled_hover_text(blocker.as_deref().unwrap_or_default())
            .clicked()
        {
            self.set_map_dimension(target, ui.ctx());
            ui.close();
        }
        if active && reset_camera_button(ui) {
            self.map_3d.reset_angles();
            ui.ctx().request_repaint();
            ui.close();
        }
    }

    /// Explicit data preparation can use a regional perspective footprint if its
    /// existing bounds control can represent it as one unwrapped box.
    pub(crate) fn map_area_bounds(&self) -> Option<(f64, f64, f64, f64)> {
        if !self.map_3d.active() {
            return self.visible_bounds;
        }
        let [bounds] = self.map_3d.terrain.footprint() else {
            return None;
        };
        Some((bounds.west, bounds.south, bounds.east, bounds.north))
    }

    pub(crate) fn select_scene_nodes_in_view(&mut self, ctx: &egui::Context) {
        let Some(frame) = self
            .map_3d
            .selection_frame
            .clone()
            .filter(|frame| frame.generation == self.map_3d.revision)
        else {
            return;
        };
        let mesh = self.mesh.analysis_source_snapshot();
        let tiles = self.map_3d.terrain.tiles().to_vec();
        let worker_frame = frame.clone();
        let (sender, replies) = mpsc::channel();
        let wake = crate::app::repaint_wake(ctx);
        self.map_3d.view_selection = Some(PendingViewSelection {
            camera: self.camera_intent(),
            frame,
            topology: self.mesh.topology_revision(),
            document_revision: self.network_document.revision,
            previous: self.selection.selected_nodes.clone(),
            replies,
        });
        std::thread::spawn(move || {
            let nodes = scene_sites_in_view(&mesh, &tiles, &worker_frame);
            if sender.send(nodes).is_ok() {
                wake.notify();
            }
        });
    }

    fn poll_scene_selection(&mut self, frame: &SceneFrame) {
        let Some(selection) = self.map_3d.view_selection.take() else {
            return;
        };
        if selection.camera != self.camera_intent()
            || selection.frame.rect != frame.rect
            || selection.topology != self.mesh.topology_revision()
            || selection.document_revision != self.network_document.revision
            || selection.previous != self.selection.selected_nodes
        {
            return;
        }
        match selection.replies.try_recv() {
            Ok(sites) => self.selection.selected_nodes = sites,
            Err(mpsc::TryRecvError::Empty) => self.map_3d.view_selection = Some(selection),
            Err(mpsc::TryRecvError::Disconnected) => {}
        }
    }

    pub(crate) fn terrain_download_bounds(&self) -> Vec<RasterBounds> {
        if self.map_3d.active() {
            self.map_3d
                .terrain
                .footprint()
                .iter()
                .map(|&bounds| RasterBounds {
                    east: bounds.east.min(180.0_f64.next_down()),
                    ..bounds
                })
                .collect()
        } else {
            self.visible_bounds
                .map(|(west, south, east, north)| RasterBounds {
                    west,
                    south,
                    east,
                    north,
                })
                .into_iter()
                .collect()
        }
    }

    pub(super) fn check_visible_terrain(&mut self, ctx: &egui::Context, areas: Vec<RasterBounds>) {
        if areas.is_empty()
            || self.downloads.download_area_count_rx.is_some()
            || self.terrain_manager.download_control_state() == DownloadControlState::Offline
        {
            return;
        }
        let terrain = self.terrain_manager.clone();
        let (tx, rx) = mpsc::channel();
        self.downloads.download_area_count_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let (missing, capped, applicable) = terrain.inspect_areas_tiles(&areas);
            let _ = tx.send(crate::app::VisibleTerrainAvailability {
                areas,
                missing,
                capped,
                applicable,
            });
            ctx.request_repaint();
        });
    }

    pub(super) fn show_map_3d(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            let (viewport, credit) =
                viewport_and_credit(ui, &self.map_manager, &mut self.map_viewport_size);
            let response = ui.allocate_rect(viewport, egui::Sense::click_and_drag());
            response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Other, ui.is_enabled(), "3D map"));
            let pixels_per_point = ui.ctx().pixels_per_point();
            let canvas_size = ui.ctx().viewport_rect().size() * pixels_per_point;
            let target_size = [canvas_size.x.round() as u32, canvas_size.y.round() as u32];
            let relief_factor = self.map_3d.relief_factor(ui.input(|input| input.time));
            let easing_relief = relief_factor != self.map_3d.relief.factor();
            if easing_relief {
                ui.ctx().request_repaint();
            } else {
                self.map_3d.relief_transition = None;
            }
            let displayed = |camera| SceneCamera { relief_factor, ..camera };
            let frame_at = |state: &Map3dState, camera| {
                state.camera_frame(camera, viewport, pixels_per_point, target_size)
            };
            let anchor = view_anchor(&self.map_manager.memory);
            self.map_3d.update_anchor(anchor.center);
            let camera = displayed(self.map_3d.camera(anchor));
            let Some(mut frame) = frame_at(&self.map_3d, camera) else {
                return;
            };
            if let Ok(limit) = self.map_3d.support
                && !render::supports_target_size(frame.physical_size, limit)
            {
                self.set_map_dimension(MapDimension::TwoD, ui.ctx());
                self.error_dialog = Some("The 3D map pane exceeds the renderer’s size limit. Resize the window to try 3D again.".into());
                return;
            }

            // A later map gesture supersedes a queued fit before it moves the camera.
            let keyboard_menu = self.apply_scene_navigation(ui, &response, &frame, target_size);
            if let Some((bounds, intent)) = self.map_3d.pending_fit.take()
                && self.camera_intent() == intent
            {
                if let Some(fitted) = fit_3d(camera, &frame, viewport, pixels_per_point, target_size, bounds) {
                    self.apply_map_view(MapViewCommand::Center {
                        position: position(fitted.center),
                        zoom: Some(fitted.zoom),
                    });
                } else {
                    self.set_map_dimension(MapDimension::TwoD, ui.ctx());
                    self.fit_flat_bounds(bounds[0], bounds[1], bounds[2], bounds[3]);
                    self.error_dialog = Some("This area is too large to frame in 3D. The 2D map shows the full extent.".into());
                    return;
                }
            }
            let anchor = view_anchor(&self.map_manager.memory);
            self.map_3d.update_anchor(anchor.center);
            let mut camera = self.map_3d.camera(anchor);
            if frame.generation != self.map_3d.revision
                && let Some(updated) = frame_at(&self.map_3d, displayed(camera))
            {
                frame = updated;
            }
            // Use the destination view to plan resources once. Intermediate
            // projections must not restart terrain, detail, and network work.
            let plan_at = |state: &Map3dState, camera| {
                easing_relief.then(|| frame_at(state, camera)).flatten()
            };
            let mut plan = plan_at(&self.map_3d, camera);
            let terrain_before = self.map_3d.terrain.generation();
            let surface_settings = self.map_3d.show_surface.then_some(&self.radio_settings.propagation_settings);
            self.map_3d.terrain.update(plan.as_ref().unwrap_or(&frame), &self.terrain_manager, surface_settings, ui.ctx());
            if terrain_before != self.map_3d.terrain.generation() {
                if let Some(elevation) = self.map_3d.terrain.ground_elevation(anchor.center) {
                    self.map_3d.target_elevation = elevation;
                    camera.target_elevation_m = elevation;
                }
                if let Some(updated) = frame_at(&self.map_3d, displayed(camera)) {
                    frame = updated;
                }
                plan = plan_at(&self.map_3d, camera);
            }
            let planning_frame = plan.as_ref().unwrap_or(&frame);
            self.visible_bounds = Some(flat_bounds(viewport, &self.map_manager.memory));
            let base = self.map_manager.base_map;
            let offline = download_tracker::control_state() == DownloadControlState::Offline;
            let coverage_inputs = coverage::inputs(self);
            let state = &mut self.map_3d;
            let tint_settings = state.show_tint.then_some(&self.radio_settings.propagation_settings);
            state.tint.update(&state.terrain, tint_settings, ui.ctx());
            let tiles = state.terrain.tiles();
            let patches = state.imagery.update(base, &state.cache_dir, offline, &state.terrain, planning_frame, ui.ctx());
            state.coverage.prepare(coverage_inputs, &state.terrain, planning_frame, ui.ctx());
            let mut meshes = Vec::with_capacity(patches.len() + 2);
            for patch in patches.iter() {
                let tile = &tiles[patch.terrain];
                let imagery = state.imagery.lookup(tile.key, patch.key);
                let material = state.coverage.material(tile.key);
                let (texture, opacity, multiply) = match material {
                    Some(material) => (Some(material.texture), material.opacity, material.multiply),
                    None => (None, 0.0, false),
                };
                let draw = tile.meshes(patch.key, imagery, texture, opacity, multiply);
                meshes.extend(draw.map(|mut mesh| {
                    if !mesh.reference_surface {
                        mesh.obstruction = state.tint.get(tile.key);
                    }
                    mesh
                }));
            }
            self.poll_scene_selection(&frame);
            let network_scene = network::build(self, &frame, planning_frame, ui.ctx());
            meshes.extend_from_slice(&network_scene.meshes);
            self.map_3d.selection_frame = network_scene.ready.then(|| frame.clone());
            let inspected_path = path::InspectedPath::from_app(self);
            if let Some(mesh) = self.map_3d.path_mesh.mesh(&frame, inspected_path.as_ref()) {
                meshes.push((*mesh).clone());
            }
            let background = egui::Color32::from_rgb(150, 175, 192);
            let mouse_pos = response.hover_pos().filter(|_| {
                !response.dragged() && !keyboard_menu && !response.secondary_clicked()
                    && !super::map::map_popup_open(ui.ctx())
            });
            let path_hover = mouse_pos.is_some_and(|pos| inspected_path.as_ref().is_some_and(|path| path.marker_contains(&frame, pos)));
            let pick = |pos| network_scene.pick(&frame, &self.map_3d.terrain, pos);
            let hover = mouse_pos.and_then(pick);
            let clicked = response.clicked_by(PointerButton::Primary);
            let menu = if keyboard_menu {
                Some(viewport.center())
            } else if response.secondary_clicked() {
                response.interact_pointer_pos()
            } else {
                None
            };
            let menu_target = menu.and_then(pick);
            let ground_hit = |pos| frame.pixel_ray(pos).and_then(|ray| self.map_3d.terrain.hit(ray));
            let menu_ground = menu.and_then(ground_hit).map(|hit| hit.point);
            let coverage_hover = if hover.is_none() && !path_hover && !clicked && menu.is_none()
                && self.map_3d.coverage.fit_source().is_some() {
                mouse_pos.and_then(ground_hit)
            } else {
                None
            };
            let pick_request = self.handle_scene_pick(ui, &response, &frame, &network_scene, menu.is_some());
            ui.painter().add(render::paint_callback(
                frame.clone(), meshes, background, ui.ctx().clone(), pick_request,
            ));
            if let Some(preview)=self.portfolios.preview(){
                let tiles=self.map_3d.terrain.tiles();
                preview.paint(&ui.painter().with_clip_rect(viewport),|(lat,lon)|{
                    let point=GeoPoint{lat,lon};
                    let height=tiles.iter().find_map(|tile|tile.elevation(point))?;
                    frame.project(geo_to_world(point,height))
                });
            }
            network_scene.paint(ui, &frame, hover);
            if let Some(marker) = &self.amateur.highlighted_find_point {
                let point = GeoPoint { lat: marker.lat, lon: marker.lon };
                let height = self.map_3d.terrain.tiles().iter()
                    .find_map(|tile| tile.elevation(point)).unwrap_or(0.0);
                if let Some(pos) = frame.project(geo_to_world(point, height))
                    && viewport.contains(pos)
                {
                    marker.paint(&ui.painter().with_clip_rect(viewport), pos);
                }
            }
            self.map_3d.coverage.paint_patterns(ui, &frame, &self.map_3d.terrain);
            if let Some(ruler) = &self.map_3d.measurement {
                ruler.paint(ui, &frame);
            }
            if let Some(county) = &self.amateur.highlighted_county {
                use super::county_outline::{COUNTY_COLOR, CountyGeometry};

                let painter = ui
                    .painter()
                    .with_clip_rect(frame.rect.intersect(ui.clip_rect()));
                let tiles = self.map_3d.terrain.tiles();
                let ground_world = |lat: f64, lon: f64| {
                    let pt = GeoPoint { lat, lon };
                    let height = tiles
                        .iter()
                        .find_map(|tile| tile.elevation(pt))
                        .unwrap_or(0.0);
                    geo_to_world(pt, height)
                };
                let mut rings = Vec::new();
                let mut segments = Vec::new();
                let mut budget = 4_000usize;
                for ring in &county.rings {
                    if ring.len() < 3 || budget == 0 {
                        continue;
                    }
                    let stride = ring.len().div_ceil(budget);
                    let sampled: Vec<_> = ring.iter().step_by(stride)
                        .map(|&(lat, lon)| ground_world(lat, lon)).collect();
                    if sampled.len() < 3 {
                        continue;
                    }
                    budget = budget.saturating_sub(sampled.len());
                    let projected = frame.project_fill_ring(&sampled);
                    if projected.len() >= 3 {
                        rings.push(projected);
                    }
                    for i in 0..sampled.len() {
                        if let Some([(a, _), (b, _)]) = frame
                            .clip_segment([sampled[i], sampled[(i + 1) % sampled.len()]])
                        {
                            segments.push([a, b]);
                        }
                    }
                }
                let geometry = Arc::new(CountyGeometry { rings, segments: Some(segments) });
                self.county_glow.paint(&painter, geometry.clone());
                for &segment in geometry.segments.iter().flatten() {
                    painter.line_segment(segment, egui::Stroke::new(2.0, COUNTY_COLOR));
                }
            } else {
                self.county_glow.clear();
            }
            if let Some(path) = &inspected_path {
                path.paint_marker(ui, &frame, mouse_pos.filter(|_| !clicked && menu.is_none()));
            }
            if show_scene_status(ui, viewport, &self.map_3d, base, offline, self.downloads.download_area_count_rx.is_some()) {
                self.check_visible_terrain(ui.ctx(), self.terrain_download_bounds());
            }
            self.show_scene_orientation(ui, &frame,inspected_path.as_ref());
            self.map_3d.coverage.show_legend(ui, viewport);
            super::map_attribution::show(ui, viewport, credit, false, false);
            if response.has_focus() {
                ui.painter().rect_stroke(
                    viewport,
                    0.0,
                    egui::Stroke::new(1.5, ui.visuals().selection.stroke.color),
                    egui::StrokeKind::Inside,
                );
            }
            if !path_hover && !clicked && menu.is_none() && let Some(target) = hover {
                network::show_hover(self, ui, target, &network_scene);
            } else if let Some(hit) = coverage_hover {
                self.map_3d.coverage.show_hover(ui, &hit);
            }
            if let Some(pos) = menu {
                if let Some(SceneTarget::Node(id)) = menu_target {
                    super::map::retarget_node_menu(&mut self.selection.selected_nodes, id);
                }
                self.map_3d.menu_target = menu_target;
                self.map_3d.menu_point = menu_ground;
                self.map_3d.menu_pos = Some(pos);
            }
            self.show_scene_context_menu(&response, keyboard_menu);
        });
    }

    fn handle_scene_pick(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        frame: &SceneFrame,
        network: &network::NetworkFrame,
        opening_menu: bool,
    ) -> Option<render::PickRequest> {
        let aborted = opening_menu
            || !ui.is_enabled()
            || super::map::map_popup_open(ui.ctx())
            || !response.has_focus()
            || response.dragged()
            || (ui.input(|input| input.pointer.any_pressed())
                && !response.clicked_by(PointerButton::Primary))
            || !ui.memory(|memory| memory.allows_interaction(response.layer_id));
        if aborted {
            self.map_3d.pending_pick = None;
            return None;
        }
        let intent = ScenePickIntent {
            camera: self.camera_intent(),
            terrain: self.map_3d.terrain.generation(),
            network: network.pick_revision(),
            rect: frame.rect,
            physical_size: frame.physical_size,
            pixels_per_point: ui.ctx().pixels_per_point(),
        };
        if response.clicked_by(PointerButton::Primary)
            && !ui.input(|input| input.modifiers.shift)
            && let Some(position) = response.interact_pointer_pos()
        {
            self.map_3d.pending_pick = None;
            if let Some(ruler) = &mut self.map_3d.measurement
                && ruler.waiting()
            {
                ruler.finish(frame, &self.map_3d.terrain, position);
                return None;
            }
            let toggle = ui.input(|input| input.modifiers.ctrl);
            let icon = network.pick_icon(position);
            if icon.is_some() || network.pick_targets.is_empty() {
                self.apply_scene_selection(ui, icon, toggle);
                return None;
            }
            // A GPU reply belongs to a projection that will have moved by the next frame.
            if frame.relief_factor != self.map_3d.relief.factor() {
                let target = network.pick(frame, &self.map_3d.terrain, position);
                self.apply_scene_selection(ui, target, toggle);
                return None;
            }
            self.map_3d.next_pick = self.map_3d.next_pick.wrapping_add(1);
            let sequence = self.map_3d.next_pick;
            let (request, replies) = render::PickRequest::new(sequence, position);
            self.map_3d.pending_pick = Some(PendingScenePick {
                sequence,
                intent,
                position,
                toggle,
                targets: network.pick_targets.clone(),
                replies,
                retries: 0,
            });
            return Some(request);
        }

        let mut pending = self.map_3d.pending_pick.take()?;
        if pending.intent != intent
            || pending.targets.as_ref() != network.pick_targets.as_ref()
            || ui.ctx().layer_id_at(pending.position) != Some(response.layer_id)
        {
            return None;
        }
        match pending.replies.try_recv() {
            Ok(result) if result.sequence == pending.sequence => match result.outcome {
                render::PickOutcome::Hit(id) => {
                    if let Some(target) = id
                        .checked_sub(1)
                        .and_then(|id| pending.targets.get(id as usize))
                    {
                        self.apply_scene_selection(ui, Some(*target), pending.toggle);
                    }
                }
                render::PickOutcome::Empty => self.apply_scene_selection(ui, None, pending.toggle),
                render::PickOutcome::Retry if pending.retries < 4 => {
                    let (request, replies) =
                        render::PickRequest::new(pending.sequence, pending.position);
                    pending.replies = replies;
                    pending.retries += 1;
                    self.map_3d.pending_pick = Some(pending);
                    return Some(request);
                }
                render::PickOutcome::Retry | render::PickOutcome::Failed => {}
            },
            Err(mpsc::TryRecvError::Empty) => self.map_3d.pending_pick = Some(pending),
            Ok(_) | Err(mpsc::TryRecvError::Disconnected) => {}
        }
        None
    }

    /// Return whether the focused map requested a keyboard context menu.
    fn apply_scene_navigation(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        frame: &SceneFrame,
        target_size: [u32; 2],
    ) -> bool {
        if response.is_pointer_button_down_on() || response.clicked() {
            response.request_focus();
        }
        if response.has_focus() {
            ui.memory_mut(|memory| {
                memory.set_focus_lock_filter(
                    response.id,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        ..Default::default()
                    },
                );
            });
        }
        if super::map::map_popup_open(ui.ctx()) || !ui.is_enabled() {
            return false;
        }
        let map_hovered = response.hovered();
        let map_focused = response.has_focus();
        let (keyboard, wheel) = ui.input_mut(|input| {
            let wheel = if map_hovered {
                let pinch = input.zoom_delta().log2();
                if pinch.abs() > f32::EPSILON {
                    f64::from(pinch)
                } else {
                    let scroll = input.smooth_scroll_delta.y;
                    input.smooth_scroll_delta.y = 0.0;
                    f64::from(scroll) / 180.0
                }
            } else {
                0.0
            };
            let keyboard = map_focused.then(|| scene_keys(input));
            (keyboard.unwrap_or_default(), wheel)
        });
        let drag = response.drag_delta();
        if response.drag_started_by(PointerButton::Primary) {
            self.map_3d.orbit_primary = ui.input(|input| input.modifiers.shift);
        }
        let primary_drag = response.dragged_by(PointerButton::Primary);
        let mut pan = keyboard.pan;
        if primary_drag && !self.map_3d.orbit_primary {
            pan -= drag;
        }
        let anchor = frame.anchor;
        let delta = wheel + keyboard.zoom;
        let minimum_zoom = frame.minimum_zoom();
        let zoom = (anchor.zoom.max(minimum_zoom) + delta).clamp(minimum_zoom, MAX_ZOOM);
        let zoom_changed = delta != 0.0 && (zoom - anchor.zoom.max(minimum_zoom)).abs() > 1e-8;
        if zoom_changed {
            let center = response.hover_pos().map_or(anchor.center, |cursor| {
                let state = &self.map_3d;
                let hit = frame
                    .ray(cursor)
                    .and_then(|ray| state.terrain.ground_hit(ray));
                frame.zoom_center(
                    cursor,
                    hit.map(|hit| hit.distance_m),
                    state.target_elevation,
                    |center| {
                        let mut camera = state.camera(ViewAnchor { center, zoom });
                        camera.relief_factor = frame.relief_factor;
                        camera.target_elevation_m =
                            state.terrain.ground_elevation(center).unwrap_or_default();
                        state.camera_frame(
                            camera,
                            frame.rect,
                            ui.ctx().pixels_per_point(),
                            target_size,
                        )
                    },
                )
            });
            self.apply_map_view(MapViewCommand::Center {
                position: position(center),
                zoom: Some(zoom),
            });
        } else if pan != Vec2::ZERO {
            let center = pan_center(
                anchor,
                self.map_3d.bearing,
                self.map_3d.target_elevation,
                frame,
                pan,
            );
            self.apply_map_view(MapViewCommand::Center {
                position: position(center),
                zoom: None,
            });
        }
        let mut orbit = keyboard.orbit;
        if response.dragged_by(PointerButton::Secondary)
            || (primary_drag && self.map_3d.orbit_primary)
        {
            orbit += drag * ORBIT_DEGREES_PER_POINT as f32;
        }
        if keyboard.reset {
            self.map_3d.reset_angles();
        } else if orbit != Vec2::ZERO {
            self.map_3d.orbit(f64::from(orbit.x), f64::from(orbit.y));
        }
        keyboard.menu
    }

    fn show_scene_orientation(
        &mut self,
        ui: &egui::Ui,
        frame: &SceneFrame,
        inspected: Option<&path::InspectedPath>,
    ) {
        let viewport = frame.rect;
        egui::Area::new(egui::Id::new("map_3d_orientation"))
            .order(egui::Order::Background)
            .enabled(ui.is_enabled())
            .fixed_pos(egui::pos2(viewport.right() - 8.0, viewport.top() + 50.0))
            .pivot(egui::Align2::RIGHT_TOP)
            .constrain_to(viewport)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    let heading = self.map_3d.bearing.round().rem_euclid(360.0) as u16;
                    ui.vertical_centered(|ui| {
                        ui.set_width(105.0);
                        if ui.button(format!("N · {heading:03}°"))
                            .on_hover_text("Current heading clockwise from north. Click to face north. Shift-drag horizontally or press Q / E to rotate.")
                            .clicked()
                        {
                            self.map_3d.orbit(-self.map_3d.bearing, 0.0);
                        }
                        ui.horizontal(|ui| {
                            if ui.button("↶").on_hover_text("Rotate left 15° (Q).").clicked() {
                                self.map_3d.orbit(-15.0, 0.0);
                            }
                            ui.label("Rotate");
                            if ui.button("↷").on_hover_text("Rotate right 15° (E).").clicked() {
                                self.map_3d.orbit(15.0, 0.0);
                            }
                        });
                        ui.horizontal(|ui| {
                            if ui.button("−").on_hover_text("Tilt toward an overhead view (S).").clicked() {
                                self.map_3d.orbit(0.0, -10.0);
                            }
                            ui.label(format!("Tilt {:.0}°", self.map_3d.tilt)).on_hover_text("Shift-drag vertically to tilt. Zero degrees looks straight down.");
                            if ui.button("+").on_hover_text("Tilt toward the horizon (W).").clicked() {
                                self.map_3d.orbit(0.0, 10.0);
                            }
                        });
                        self.show_scene_relief(ui);
                        let label = egui::RichText::new("LiDAR / DSM");
                        let label = if self.map_3d.show_surface {
                            label.color(if ui.visuals().dark_mode {
                                egui::Color32::from_rgb(124, 229, 226)
                            } else {
                                egui::Color32::from_rgb(0, 105, 112)
                            })
                        } else { label };
                        if ui.checkbox(&mut self.map_3d.show_surface, label)
                            .on_hover_text("Raise cached trees and buildings in teal at close range. This turns off DSM tint. The camera stays referenced to bare earth. RF calculations use their own settings.")
                            .changed() && self.map_3d.show_surface {
                            self.map_3d.show_tint = false;
                        }
                        if ui.checkbox(&mut self.map_3d.show_tint, "DSM tint")
                            .on_hover_text("Color bare ground by cached obstruction height, from blue at 0 m to red at 40 m or taller. Gaps stay clear. This turns off raised surfaces and leaves RF calculations unchanged.")
                            .changed() && self.map_3d.show_tint {
                            self.map_3d.show_surface = false;
                        }
                        self.map_3d.profile_display.select(ui,inspected);
                        if self.map_3d.measurement.as_ref().is_some_and(|ruler| ruler.panel(ui, self.unit_system)) {
                            self.map_3d.measurement = None;
                        }
                        if ui.button("Look down").on_hover_text("Look straight down while keeping the 3D terrain and current heading.").clicked() {
                            self.map_3d.orbit(0.0, -self.map_3d.tilt);
                        }
                        if frame.anchor.zoom <= frame.minimum_zoom() + 0.01 {
                            ui.small("Regional limit").on_hover_text("This is the widest 3D extent at this pane size. Switch to 2D for a broader overview.");
                        }
                        if let Some(node) = self.map_3d.path_start.and_then(|id| self.mesh.get_node(id)) {
                            ui.label("Pick path target").on_hover_text(format!("Path starts at {}. Right-click another radio site and choose Inspect Path to This Site.", node.active_name()));
                        }
                    });
                });
            });
    }

    fn show_scene_relief(&mut self, ui: &mut egui::Ui) {
        let current = self.map_3d.relief;
        let mut selected = current;
        let label = match current {
            Relief::TrueScale => "Relief".to_owned(),
            _ => format!("Relief {}×", current.factor()),
        };
        egui::ComboBox::from_id_salt("scene_relief")
            .width(80.0)
            .selected_text(label)
            .show_ui(ui, |ui| {
                for relief in Relief::ALL {
                    let (label, tooltip) = match relief {
                        Relief::TrueScale => {
                            ("1× True scale".to_owned(), "Show true-scale heights.")
                        }
                        _ => (
                            format!("{}×", relief.factor()),
                            "Stretch the scene vertically by this factor.",
                        ),
                    };
                    ui.selectable_value(&mut selected, relief, label)
                        .on_hover_text(tooltip);
                }
            })
            .response
            .on_hover_text(
                "Exaggerate heights in the 3D view. Measurements and RF results use true scale.",
            );
        if selected != current {
            self.map_3d.set_relief(
                selected,
                ui.input(|input| input.time),
                f64::from(ui.style().animation_time),
            );
            ui.ctx().request_repaint();
        }
    }

    fn apply_scene_selection(&mut self, ui: &egui::Ui, target: Option<SceneTarget>, toggle: bool) {
        match target {
            Some(SceneTarget::Node(id))
                if self.mesh.get_node(id).is_some_and(|site| !site.hidden) =>
            {
                self.link_inspection.selected_link = None;
                self.link_inspection.selected_link_eval = None;
                if toggle {
                    if !self.selection.selected_nodes.remove(&id) {
                        self.selection.selected_nodes.insert(id);
                    }
                } else {
                    self.selection.selected_nodes.clear();
                    self.selection.selected_nodes.insert(id);
                }
            }
            Some(SceneTarget::Link { source, target })
                if self.mesh.directed_link(source, target).is_some() =>
            {
                self.link_inspection.selected_link = Some((source, target));
                self.link_inspection.selected_link_eval = None;
            }
            None => {
                self.link_inspection.selected_link = None;
                self.link_inspection.selected_link_eval = None;
                self.selection.selected_nodes.clear();
            }
            Some(_) => {}
        }
        ui.ctx().request_repaint();
    }

    pub(super) fn show_profile_scene_action(&mut self, ui: &mut egui::Ui) {
        let point = path::InspectedPath::from_app(self).and_then(|path| path.focus_point());
        let blocker = self.map_3d_blocker();
        if ui
            .add_enabled(
                point.is_some() && blocker.is_none(),
                egui::Button::new("Locate Sample in 3D"),
            )
            .on_hover_text(
                "Center the 3D map on the selected profile sample or the limiting obstruction.",
            )
            .on_disabled_hover_text(
                blocker.unwrap_or("Choose a sample or prepare the link profile first."),
            )
            .clicked()
            && let Some(point) = point
        {
            self.set_map_dimension(MapDimension::ThreeD, ui.ctx());
            if self.map_3d.active() {
                self.profile.ui.guide.dismiss();
                self.apply_map_view(MapViewCommand::Center {
                    position: position(point),
                    zoom: None,
                });
            }
        }
    }

    fn show_scene_context_menu(&mut self, response: &egui::Response, keyboard: bool) {
        let mut popup = egui::Popup::context_menu(response);
        if keyboard {
            popup = popup.open_memory(egui::SetOpenCommand::Bool(true));
        }
        if let Some(pos) = self.map_3d.menu_pos {
            popup = popup.at_position(pos);
        }
        if let Some(SceneTarget::Node(id)) = self.map_3d.menu_target {
            self.show_scene_node_popup(popup, id);
            return;
        }
        popup.show(|ui| {
            use crate::app::packet_delivery::PacketDeliveryScope;
            if let Some(SceneTarget::Link { source, target }) = self.map_3d.menu_target
                && self.mesh.directed_link(source, target).is_some()
                && ui
                    .button("Show Link Profile")
                    .on_hover_text(
                        "Open the terrain and propagation profile for this directed link.",
                    )
                    .clicked()
            {
                crate::app::actions::select_link_profile(
                    &mut self.link_inspection.evaluate_link,
                    source,
                    target,
                );
                ui.close();
            }
            let ground = self.map_3d.menu_point.and_then(|point| {
                measure::GroundPoint::measured(&self.map_3d.terrain, point)
            });
            let can_edit = self.can_edit_shared_nodes();
            let missing = "Right-click measured terrain. Sky, missing elevations and estimated ocean surfaces cannot anchor a ground point.";
            if ui.add_enabled(ground.is_some() && can_edit, egui::Button::new("Add Node Here"))
                .on_hover_text("Add a radio site at this location and select it. You can undo the placement.")
                .on_disabled_hover_text(if can_edit { missing } else { super::windows::VIEW_ONLY_NETWORK })
                .clicked() && let Some(ground) = ground {
                self.place_map_node(ui.ctx(), position(ground.point));
                ui.close();
            }
            if ui.add_enabled(ground.is_some(), egui::Button::new("Measure in 3D from Here"))
                .on_hover_text("Set A on bare ground, then click B to measure direct distance and elevation change. This replaces any previous 3D ruler.")
                .on_disabled_hover_text(missing)
                .clicked() && let Some(ground) = ground {
                self.map_3d.measurement = Some(measure::Measurement::new(ground));
                ui.close();
            }
            if let Some(point) = self.map_3d.menu_point {
                super::copy_coordinates_menu_item(ui, position(point));
                super::google_maps_menu_item(ui, position(point));
                if ui.button("Viewshed from Here in 2D…")
                    .on_hover_text("Center the 2D map here and open the line-of-sight and 360° horizon calculator.")
                    .clicked()
                {
                    self.center_2d_handoff(ui.ctx(), point);
                    self.viewshed.open_at(point);
                    ui.close();
                }
                if ui
                    .button("Start Ruler in 2D")
                    .on_hover_text("Return to 2D and start measuring at this ground point.")
                    .clicked()
                {
                    self.center_2d_handoff(ui.ctx(), point);
                    self.ruler.points = vec![(point.lat, point.lon)];
                    self.ruler.profile_visible = false;
                    self.refresh_ruler_profile(ui.ctx());
                    ui.close();
                }
                if self
                    .surface_level(crate::app::UiSurface::MapViewport)
                    .allows(crate::app::InterfaceLevel::Advanced)
                    && ui
                        .button("Use as Packet Target in 2D")
                        .on_hover_text(
                            "Return to 2D and use this ground point as the Packet Delivery target.",
                        )
                        .clicked()
                {
                    self.center_2d_handoff(ui.ctx(), point);
                    self.open_packet_delivery_window();
                    self.packet_delivery.scope = PacketDeliveryScope::SingleTargetPoint;
                    self.packet_delivery.set_target_point(point.lat, point.lon);
                    self.packet_delivery.map_interaction = PacketMapInteraction::None;
                    ui.close();
                }
            }
            if self.map_3d.path_start.is_some()
                && ui
                    .button("Cancel Path Start")
                    .on_hover_text("Clear the starting radio for the next path inspection.")
                    .clicked()
            {
                self.map_3d.path_start = None;
                ui.close();
            }
            if reset_camera_button(ui) {
                self.map_3d.reset_angles();
                ui.close();
            }
        });
    }

    fn center_2d_handoff(&mut self, ctx: &egui::Context, point: GeoPoint) {
        let zoom = self.map_manager.memory.zoom();
        self.set_map_dimension(MapDimension::TwoD, ctx);
        self.apply_map_view(MapViewCommand::Center {
            position: position(point),
            zoom: Some(zoom),
        });
    }
}

fn reset_camera_button(ui: &mut egui::Ui) -> bool {
    ui.button("Reset 3D Camera")
        .on_hover_text("Restore north-up and the initial tilt at the current location and scale. Press R when the map has keyboard focus.")
        .clicked()
}

#[derive(Default)]
struct SceneKeys {
    pan: Vec2,
    orbit: Vec2,
    zoom: f64,
    reset: bool,
    menu: bool,
}

fn scene_keys(input: &mut egui::InputState) -> SceneKeys {
    let mut key = |key| i16::from(input.consume_key(Modifiers::NONE, key));
    SceneKeys {
        pan: egui::vec2(
            f32::from(key(Key::ArrowRight) - key(Key::ArrowLeft)),
            f32::from(key(Key::ArrowDown) - key(Key::ArrowUp)),
        ) * 56.0,
        orbit: egui::vec2(
            f32::from(key(Key::E) - key(Key::Q)),
            f32::from(key(Key::W) - key(Key::S)),
        ) * 5.0,
        zoom: f64::from(key(Key::Plus).max(key(Key::Equals)) - key(Key::Minus)),
        reset: key(Key::R) != 0,
        menu: key(Key::Enter) != 0,
    }
}

fn pan_center(
    anchor: ViewAnchor,
    bearing: f64,
    elevation: f64,
    frame: &SceneFrame,
    offset: Vec2,
) -> GeoPoint {
    let center = frame.rect.center();
    let next_pos = (center + offset).clamp(frame.rect.min, frame.rect.max);
    if let Some(ground) = frame.ground_position(next_pos, elevation) {
        return GeoPoint {
            lat: ground
                .lat
                .clamp(-MAX_MERCATOR_LATITUDE, MAX_MERCATOR_LATITUDE),
            lon: super::normalize_lon(ground.lon),
        };
    }
    // A pan toward the sky still moves the anchor at the current map scale.
    let mut memory = walkers::MapMemory::default();
    memory.center_at(position(anchor.center));
    let _ = memory.set_zoom(anchor.zoom);
    let heading = (bearing as f32).to_radians();
    let north_up = egui::emath::Rot2::from_angle(-heading) * offset;
    let next = walkers::Projector::new(frame.rect, &memory, position(anchor.center))
        .unproject(center.to_vec2() + north_up);
    GeoPoint {
        lat: next
            .y()
            .clamp(-MAX_MERCATOR_LATITUDE, MAX_MERCATOR_LATITUDE),
        lon: super::normalize_lon(next.x()),
    }
}

fn fit_3d(
    mut camera: SceneCamera,
    frame: &SceneFrame,
    viewport: Rect,
    pixels_per_point: f32,
    size: [u32; 2],
    [west, east, south, north]: [f64; 4],
) -> Option<ViewAnchor> {
    let east = if east < west { east + 360.0 } else { east };
    if [west, east, south, north]
        .iter()
        .any(|value| !value.is_finite())
        || south > north
        || south < -MAX_MERCATOR_LATITUDE
        || north > MAX_MERCATOR_LATITUDE
        || east - west >= 180.0
    {
        return None;
    }
    let (lon, lat, _) = RidgeCastApp::calculate_fit_viewport(
        west,
        east,
        south,
        north,
        f64::from(viewport.width()),
        f64::from(viewport.height()),
    );
    camera.anchor.center = GeoPoint {
        lat,
        lon: super::normalize_lon(lon),
    };
    camera.target_elevation_m = 0.0;
    let padded = Rect::from_center_size(viewport.center(), viewport.size() * 0.76);
    let corners = [(south, west), (north, west), (south, east), (north, east)];
    let mut fits_at = |zoom| {
        camera.anchor.zoom = zoom;
        camera
            .frame(viewport, pixels_per_point, size, frame.generation)
            .is_some_and(|fitted| {
                corners.iter().all(|&(lat, lon)| {
                    fitted
                        .project(geo_to_world(GeoPoint { lat, lon }, 0.0))
                        .is_some_and(|point| padded.contains(point))
                })
            })
    };
    let mut low = MIN_ZOOM;
    let mut high = 15.0;
    if !fits_at(low) {
        return None;
    }
    for _ in 0..16 {
        let mid = (low + high) / 2.0;
        if fits_at(mid) {
            low = mid;
        } else {
            high = mid;
        }
    }
    Some(ViewAnchor {
        center: camera.anchor.center,
        zoom: low,
    })
}

fn show_scene_status(
    ui: &egui::Ui,
    viewport: Rect,
    state: &Map3dState,
    base: BaseMap,
    offline: bool,
    checking_terrain: bool,
) -> bool {
    let terrain = state.terrain.status();
    let imagery = state.imagery.status();
    let terrain_status = if terrain.pending > 0 {
        Some("Loading cached terrain…")
    } else if terrain.ready == 0 {
        Some("Hatched ground marks missing elevations")
    } else if terrain.missing > 0 {
        Some("Hatched ground marks gaps in elevation data")
    } else {
        None
    };
    let imagery_status = if base == BaseMap::None {
        None
    } else if imagery.pending > 0 {
        Some("Loading basemap…")
    } else if imagery.missing > 0 {
        Some(if offline {
            "Basemap unavailable offline"
        } else if imagery.ready == 0 {
            "Basemap unavailable"
        } else {
            "Basemap unavailable in part of this view"
        })
    } else if imagery.fallback > 0 {
        Some(if offline {
            "Basemap detail unavailable offline"
        } else {
            "Showing lower-detail basemap tiles"
        })
    } else {
        None
    };
    let surface_status = if (state.show_surface || state.show_tint) && terrain.pending == 0 {
        if !terrain.surface_scale {
            Some("Zoom in to see LiDAR / DSM")
        } else if state.show_tint {
            state.tint.status()
        } else if !terrain.surface_ready {
            Some("No cached LiDAR / DSM in view")
        } else {
            None
        }
    } else {
        None
    };
    let statuses = [
        terrain_status,
        surface_status,
        imagery_status,
        state.coverage.status(),
    ];
    if statuses.iter().all(Option::is_none) && !checking_terrain {
        return false;
    }
    let can_offer_download = terrain.pending == 0 && (terrain.ready == 0 || terrain.missing > 0);
    egui::Area::new(egui::Id::new("map_3d_status"))
            .order(egui::Order::Background)
            .enabled(ui.is_enabled())
            .default_width(260.0)
            .fixed_pos(viewport.left_bottom() + egui::vec2(8.0, -8.0))
            .pivot(egui::Align2::LEFT_BOTTOM)
            .constrain_to(viewport)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_max_width((viewport.width() - 32.0).clamp(40.0, 295.0));
                    for status in statuses.into_iter().flatten() {
                        ui.label(status);
                    }
                    if checking_terrain {
                        ui.label("Checking terrain downloads…");
                    } else if can_offer_download {
                        return ui.add_enabled(!offline, egui::Button::new("Load Terrain…"))
                            .on_hover_text("Check what elevation data is missing in this view and review the download before it starts.")
                            .on_disabled_hover_text("Turn off Work Offline in Downloads to fetch elevation data.")
                            .clicked();
                    }
                    false
                }).inner
            }).inner
}

#[cfg(test)]
impl Map3dState {
    pub(crate) fn mock_renderer(&mut self) {
        self.support = Ok(4096);
    }
    pub(crate) fn turn_camera(&mut self) {
        self.orbit(30., 5.);
    }
    pub(crate) fn is_north_up(&self) -> bool {
        self.bearing == 0.
    }
}

#[cfg(test)]
impl RidgeCastApp {
    pub(crate) fn fresnel_ready(&self) -> bool {
        self.map_3d.path_mesh.fresnel_ready()
    }
    pub(crate) fn preview_fresnel(&mut self) -> bool {
        self.map_3d.profile_display = path::Display::Fresnel;
        path::InspectedPath::from_app(self).is_some()
    }
}

#[cfg(test)]
mod map_dimension_tests {
    use super::*;

    #[test]
    fn relief_eases_from_the_current_view_and_plans_at_the_selected_scale() {
        let mut state = Map3dState::new(Ok(4096), PathBuf::new());
        let anchor = ViewAnchor {
            center: GeoPoint {
                lat: 47.0,
                lon: -122.0,
            },
            zoom: 14.0,
        };
        state.set_relief(Relief::Triple, 1.0, 0.25);
        assert_eq!(state.relief_factor(1.0), 1.0);
        let first = state.relief_factor(1.03125);
        let midpoint = state.relief_factor(1.125);
        assert!(first > 1.0 && first < 1.25);
        assert_eq!(midpoint, 2.0);
        assert_eq!(state.relief_factor(1.25), 3.0);
        assert_eq!(state.camera(anchor).relief_factor, 3.0);

        state.set_relief(Relief::TrueScale, 1.125, 0.25);
        assert_eq!(state.relief_factor(1.125), midpoint);
        assert_eq!(state.relief_factor(1.25), 1.5);
        assert_eq!(state.relief_factor(1.375), 1.0);
        assert_eq!(state.camera(anchor).relief_factor, 1.0);

        state.set_relief(Relief::Double, 2.0, 0.0);
        assert_eq!(state.relief_factor(2.0), 2.0);
    }

    #[test]
    fn document_replacement_returns_to_2d_and_resets_orbit() {
        let mut state = Map3dState::new(Ok(4096), PathBuf::new());
        state.mode = MapDimension::ThreeD;
        state.orbit(-15.0, 35.0);
        state.relief = Relief::Double;
        state.pending_mode = Some(MapDimension::ThreeD);
        assert_eq!((state.bearing, state.tilt), (345.0, 70.0));
        state.replace_document(7);
        assert!(!state.active());
        assert_eq!(state.epoch, 7);
        assert_eq!((state.bearing, state.tilt), (0.0, DEFAULT_TILT_DEG));
        assert_eq!(state.relief, Relief::TrueScale);
        assert!(state.pending_mode.is_none());
    }

    #[test]
    fn flat_bounds_keep_walkers_center_and_scale() {
        let mut memory = walkers::MapMemory::default();
        memory.center_at(Position::new(-122.4, 47.6));
        memory.set_zoom(12.4).unwrap();
        let rect = Rect::from_min_size(egui::pos2(201.0, 76.0), egui::vec2(930.0, 531.0));
        let (west, south, east, north) = flat_bounds(rect, &memory);
        let anchor = view_anchor(&memory);
        assert!(west < anchor.center.lon && anchor.center.lon < east);
        assert!(south < anchor.center.lat && anchor.center.lat < north);
        assert!(((west + east) / 2.0 - anchor.center.lon).abs() < 1e-9);
        assert_eq!(anchor.zoom, 12.4);

        memory.center_at(Position::new(14.0, 86.0));
        assert_eq!(view_anchor(&memory).center.lat, 86.0);
    }

    #[test]
    fn regional_fit_wraps_and_keeps_the_current_heading() {
        let mut camera = SceneCamera::new(ViewAnchor {
            center: GeoPoint {
                lat: 47.0,
                lon: 179.9,
            },
            zoom: 12.0,
        });
        camera.bearing_deg = 125.0;
        camera.tilt_deg = 53.0;
        let rect = Rect::from_min_size(egui::pos2(80.25, 47.0), egui::vec2(920.0, 545.0));
        let size = [1800, 1000];
        let frame = camera.frame(rect, 1.5, size, 3).unwrap();
        let fitted = fit_3d(
            camera,
            &frame,
            rect,
            1.5,
            size,
            [179.9, -179.9, 46.95, 47.05],
        )
        .unwrap();
        assert!((fitted.center.lon.abs() - 180.0).abs() < 1e-8);
        camera.anchor = fitted;
        let frame = camera.frame(rect, 1.5, size, 3).unwrap();
        for (lat, lon) in [
            (46.95, 179.9),
            (46.95, -179.9),
            (47.05, 179.9),
            (47.05, -179.9),
        ] {
            let point = frame
                .project(geo_to_world(GeoPoint { lat, lon }, 0.0))
                .unwrap();
            assert!(rect.shrink(44.0).contains(point));
        }
        assert!(fit_3d(camera, &frame, rect, 1.5, size, [-168.0, -105.0, 7.0, 60.0]).is_none());
    }

    #[test]
    fn coverage_fit_includes_missing_rf_data_and_skips_transparent_cells() {
        use crate::jobs::HexCell;
        let cell = |polygon, snr_db, alpha, unavailable_offline| HexCell {
            polygon,
            color_rgba: (100, 75, 150, alpha),
            snr_db,
            unavailable_offline,
            best_unit: None,
        };
        let cells = [
            cell(
                vec![(41.0, 179.98), (41.0, -179.98), (41.02, 179.99)],
                8.0,
                255,
                false,
            ),
            cell(
                vec![(41.1, -179.98), (41.1, 179.98), (41.12, -179.99)],
                -999.0,
                255,
                true,
            ),
            cell(vec![(48.0, -135.0)], 20.0, 0, false),
        ];
        let (west, east, south, north) = coverage::fit_bounds(&cells, 0.0).unwrap();
        assert!((east - west - 0.04).abs() < 1e-9);
        assert_eq!((south, north), (41.0, 41.12));
    }

    #[test]
    fn flat_overview_zoom_is_restored_only_if_the_3d_anchor_did_not_move() {
        let center = GeoPoint {
            lat: 47.5,
            lon: -122.2,
        };
        let flat = ViewAnchor { center, zoom: 4.0 };
        let initial_scene = ViewAnchor {
            center,
            zoom: MIN_ZOOM,
        };
        assert_eq!(return_to_flat_view(flat, initial_scene), flat);
        let moved = ViewAnchor {
            center: GeoPoint {
                lat: 48.0,
                ..center
            },
            ..initial_scene
        };
        assert_eq!(return_to_flat_view(flat, moved), moved);
        let zoomed = ViewAnchor {
            zoom: 11.0,
            ..initial_scene
        };
        assert_eq!(return_to_flat_view(flat, zoomed), zoomed);
    }

    #[test]
    fn selecting_sites_in_3d_uses_the_whole_view_beyond_the_icon_budget() {
        use crate::graph::{models::NodeProfile, routing::MeshNetwork};

        let center = GeoPoint {
            lat: 47.5,
            lon: -122.2,
        };
        let camera = SceneCamera::new(ViewAnchor { center, zoom: 15.0 });
        let rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 650.0));
        let frame = camera.frame(rect, 1.0, [900, 650], 0).unwrap();
        let mut mesh = MeshNetwork::new();
        for id in 1..=601 {
            mesh.add_node(NodeProfile {
                id,
                lat: center.lat,
                lon: center.lon,
                hidden: id == 601,
                ..Default::default()
            });
        }
        mesh.add_node(NodeProfile {
            id: 602,
            lat: 40.0,
            lon: -120.0,
            ..Default::default()
        });
        let selected = scene_sites_in_view(&mesh, &[], &frame);
        assert_eq!(selected.len(), 600);
        assert!(!selected.contains(&601));
        assert!(!selected.contains(&602));
    }
}
