//! Finished RF publication and the visible drape for the 3D pane.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use crate::app::{RidgeCastApp, STALE_COVERAGE_DIM};
use crate::coverage_bands::{CoverageColorScale, SignalBand};
use crate::coverage_run::CoverageRun;
use crate::jobs::{CoverageMergeMode, HexCell};
use crate::map::scene_3d::camera::SceneFrame;
use crate::map::scene_3d::coverage::{
    CoverageIndex, CoverageTile, RfDisplayId, RfDisplaySnapshot, RfDisplayStyle, has_drawable_fill,
};
use crate::map::scene_3d::render::{COVERAGE_PIXEL_BUDGET, MAX_COVERAGE_UPLOADS, SceneTexture};
use crate::map::scene_3d::terrain::{TerrainCache, TerrainHit, TileKey};

const PATTERN_COLUMNS: usize = 12;
const PATTERN_ROWS: usize = 6;

#[derive(Default)]
pub(crate) struct RfCoveragePublication {
    started: Option<(RfDisplayId, RfDisplayStyle)>,
    run_palette: Vec<crate::coverage_run::Rgba>,
    accepted: Option<(RfDisplayId, RfDisplayStyle)>,
    current: Option<Arc<RfDisplaySnapshot>>,
    visual_job: Option<RfVisualJob>,
    revision: u64,
}

struct RfVisualJob {
    id: RfDisplayId,
    cancel: Arc<AtomicBool>,
    result: Receiver<RfVisualResult>,
}

#[derive(Default)]
pub(crate) struct RfVisualResult {
    pub cells: Arc<Vec<HexCell>>,
    pub solved_margins: Vec<f64>,
}

impl Drop for RfVisualJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Ok(result) = self.result.try_recv() {
            rayon::spawn(move || drop(result));
        }
    }
}

impl RfCoveragePublication {
    pub(crate) fn start(&mut self, document: u64, run: &CoverageRun) {
        let id = RfDisplayId {
            document,
            run: run.version,
            visual: 0,
        };
        self.started = Some((
            id,
            RfDisplayStyle {
                thresholds: (run.snr_marginal, run.best_unit_threshold, run.merge_mode),
                mode: run.mode,
                colors: CoverageColorScale {
                    good: run.snr_good,
                    fair: run.snr_fair,
                    marginal: run.snr_marginal,
                    smooth: run.smooth_coverage_colors,
                },
                fade_color_fill: crate::app::coverage_visual::CoverageVisualStyle::from_run(run)
                    .color_scale
                    .is_some(),
                grid_resolution_m: run.hex_resolution_m,
            },
        ));
        self.run_palette.clone_from(&run.best_unit_palette);
    }

    pub(crate) fn run_palette_changed(
        &self,
        version: u64,
        palette: &[crate::coverage_run::Rgba],
    ) -> bool {
        self.started.is_some_and(|(id, _)| id.run == version) && self.run_palette != palette
    }

    pub(crate) fn clear(&mut self) {
        self.started = None;
        self.accepted = None;
        self.visual_job = None;
        retire(self.current.take());
    }

    pub(crate) fn accept(
        &mut self,
        document: u64,
        version: u64,
        empty: bool,
        grid_resolution: Option<f64>,
    ) {
        if let Some((id, mut style)) = self
            .started
            .filter(|(id, _)| id.document == document && id.run == version)
        {
            if let Some(resolution) =
                grid_resolution.filter(|resolution| resolution.is_finite() && *resolution > 0.0)
            {
                style.grid_resolution_m = resolution;
            }
            self.accepted = Some((id, style));
            if empty {
                self.visual_job = None;
                self.publish(document, RfVisualResult::default());
            }
        }
    }

    fn publish(&mut self, document: u64, result: RfVisualResult) {
        let Some((mut id, style)) = self.accepted.filter(|(id, _)| id.document == document) else {
            return;
        };
        self.revision = self.revision.wrapping_add(1);
        id.visual = self.revision;
        self.accepted = Some((id, style));
        retire(self.current.replace(Arc::new(RfDisplaySnapshot {
            id,
            cells: result.cells,
            solved_margins: result.solved_margins,
            style,
        })));
    }

    pub(crate) fn accepts_visual(&self, document: u64, version: u64) -> bool {
        self.accepted
            .is_some_and(|(id, _)| id.document == document && id.run == version)
    }

    pub(crate) fn tracks_visual(&self, cancel: &Arc<AtomicBool>) -> bool {
        self.visual_job
            .as_ref()
            .is_some_and(|job| Arc::ptr_eq(&job.cancel, cancel))
    }

    pub(crate) fn begin_visual(
        &mut self,
        document: u64,
        cancel: Arc<AtomicBool>,
    ) -> Option<mpsc::Sender<RfVisualResult>> {
        let (id, _) = self.accepted.filter(|(id, _)| id.document == document)?;
        let (sender, result) = mpsc::channel();
        self.visual_job = Some(RfVisualJob { id, cancel, result });
        Some(sender)
    }

    pub(crate) fn poll(&mut self, document: u64) {
        let Some(job) = &self.visual_job else {
            return;
        };
        let id = job.id;
        match job.result.try_recv() {
            Ok(result) => {
                self.visual_job = None;
                if id.document == document && self.accepts_visual(document, id.run) {
                    self.publish(document, result);
                }
            }
            Err(TryRecvError::Disconnected) => self.visual_job = None,
            Err(TryRecvError::Empty) => {}
        }
    }
}

fn retire(snapshot: Option<Arc<RfDisplaySnapshot>>) {
    if let Some(snapshot) = snapshot {
        rayon::spawn(move || drop(snapshot));
    }
}

pub(crate) struct CoverageInputs {
    snapshot: Option<Arc<RfDisplaySnapshot>>,
    requested: u64,
    preparing_visual: bool,
    opacity: f32,
    multiply: bool,
    patterns: bool,
}

pub(super) fn inputs(app: &RidgeCastApp) -> CoverageInputs {
    let publication = &app.coverage_display.rf_3d_publication;
    let document = app.network_document.epoch;
    let snapshot = publication
        .current
        .as_ref()
        .filter(|snapshot| snapshot.id.document == document);
    CoverageInputs {
        snapshot: snapshot.cloned(),
        requested: app.coverage_run.active_coverage_version,
        preparing_visual: publication.accepted.is_some_and(|(id, _)| {
            id.document == document && snapshot.is_none_or(|snapshot| snapshot.id.run != id.run)
        }) || publication.visual_job.is_some(),
        opacity: if app.active_coverage_overlay()
            == crate::app::coverage_workspace::ActiveCoverageOverlay::Rf
        {
            app.coverage_settings.opacity.clamp(0.0, 1.0)
        } else {
            0.0
        },
        multiply: app.coverage_settings.blend_mode == crate::map::tiles::OverlayBlendMode::Multiply,
        patterns: app.coverage_settings.use_patterns,
    }
}

pub(crate) fn fit_bounds(cells: &[HexCell], longitude: f64) -> Option<(f64, f64, f64, f64)> {
    let mut south = f64::INFINITY;
    let mut north = f64::NEG_INFINITY;
    let mut longitude_bounds = [(f64::INFINITY, f64::NEG_INFINITY); 3];
    for cell in cells.iter().filter(|cell| has_drawable_fill(cell)) {
        for &(lat, lon) in &cell.polygon {
            south = south.min(lat);
            north = north.max(lat);
            for ((west, east), center) in longitude_bounds.iter_mut().zip([0.0, 180.0, longitude]) {
                let wrapped = center + (lon - center + 180.0).rem_euclid(360.0) - 180.0;
                *west = west.min(wrapped);
                *east = east.max(wrapped);
            }
        }
    }
    let (west, east) = longitude_bounds
        .into_iter()
        .min_by(|a, b| (a.1 - a.0).total_cmp(&(b.1 - b.0)))?;
    (south <= north).then_some((west, east, south, north))
}

struct Tiles {
    snapshot: Arc<RfDisplaySnapshot>,
    index: Arc<CoverageIndex>,
    tiles: HashMap<TileKey, CoverageTile>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct MaskRequest {
    key: TileKey,
    side: usize,
}

// Start with the old detail floor. Spend the remaining upload budget on the
// most magnified texels first. Discrete sizes let masks survive small motions.
fn mask_plan(tiles: impl Iterator<Item = (TileKey, f32)>) -> Vec<MaskRequest> {
    let mut tiles: Vec<_> = tiles.take(MAX_COVERAGE_UPLOADS).collect();
    tiles.sort_unstable_by_key(|&(key, _)| key);
    tiles.dedup_by_key(|entry| entry.0);
    let mut plan: Vec<_> = tiles
        .iter()
        .map(|&(key, _)| MaskRequest { key, side: 128 })
        .collect();
    let mut remaining = COVERAGE_PIXEL_BUDGET - plan.len() * 128 * 128;
    loop {
        let best = plan
            .iter()
            .zip(&tiles)
            .enumerate()
            .filter_map(|(i, (request, &(_, span)))| {
                let side = request.side;
                let next = match side {
                    128 | 256 => side * 2,
                    512 | 768 => side + 256,
                    _ => side + 512,
                };
                let cost = next * next - side * side;
                (span > side as f32 && cost <= remaining).then_some((
                    i,
                    next,
                    cost,
                    span / side as f32,
                ))
            })
            .max_by(|a, b| a.3.total_cmp(&b.3));
        let Some((i, next, cost, _)) = best else {
            break;
        };
        plan[i].side = next;
        remaining -= cost;
    }
    plan
}

struct TileJob {
    id: RfDisplayId,
    keys: Vec<MaskRequest>,
    cancel: Arc<AtomicBool>,
    result: Receiver<Option<Tiles>>,
}

struct TileFailure {
    id: RfDisplayId,
    keys: Vec<MaskRequest>,
    attempts: u8,
}

struct PatternView {
    frame: SceneFrame,
    terrain_generation: u64,
    marks: Vec<(egui::Pos2, &'static str)>,
}

impl PatternView {
    fn sample(frame: &SceneFrame, terrain: &TerrainCache, ready: &Tiles) -> Self {
        // Sample in screen space to bound both intersection and text work on dense runs.
        let mut marks = Vec::with_capacity(PATTERN_COLUMNS * PATTERN_ROWS);
        let mut drawn = HashSet::with_capacity(PATTERN_COLUMNS * PATTERN_ROWS);
        for row in 0..PATTERN_ROWS {
            for col in 0..PATTERN_COLUMNS {
                let cursor = frame.rect.min
                    + egui::vec2(
                        frame.rect.width() * (col as f32 + 0.5) / PATTERN_COLUMNS as f32,
                        frame.rect.height() * (row as f32 + 0.5) / PATTERN_ROWS as f32,
                    );
                let Some(hit) = frame.ray(cursor).and_then(|ray| terrain.hit(ray)) else {
                    continue;
                };
                let Some(CoverageTile::Mask(mask)) = ready.tiles.get(&hit.tile) else {
                    continue;
                };
                let Some(ordinal) = mask
                    .ordinal(hit.uv)
                    .filter(|ordinal| drawn.insert(*ordinal))
                else {
                    continue;
                };
                marks.push((
                    cursor,
                    crate::app::coverage_mesh::pattern_glyph(&ready.snapshot.cells[ordinal]),
                ));
            }
        }
        Self {
            frame: frame.clone(),
            terrain_generation: terrain.generation(),
            marks,
        }
    }
}

impl Drop for TileJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        while let Ok(result) = self.result.try_recv() {
            rayon::spawn(move || drop(result));
        }
    }
}

#[derive(Default)]
pub(crate) struct CoverageScene {
    presented: Option<Tiles>,
    staged: Option<Tiles>,
    pending: Option<TileJob>,
    failed: Option<TileFailure>,
    visible: Vec<MaskRequest>,
    mask_view: Option<(SceneFrame, u64)>,
    opacity: f32,
    multiply: bool,
    patterns: bool,
    previous: bool,
    preparing: bool,
    pattern_view: Option<PatternView>,
}

impl Drop for CoverageScene {
    fn drop(&mut self) {
        self.replace(None);
        self.stage(None);
    }
}

type PresentedCoverage<'a> = (&'a Arc<Vec<HexCell>>, (f64, f64, CoverageMergeMode));

pub(crate) struct CoverageMaterial {
    pub texture: Arc<SceneTexture>,
    pub opacity: f32,
    pub multiply: bool,
}

impl CoverageScene {
    fn replace(&mut self, tiles: Option<Tiles>) {
        self.pattern_view = None;
        if let Some(previous) = std::mem::replace(&mut self.presented, tiles) {
            rayon::spawn(move || drop(previous));
        }
    }

    fn stage(&mut self, tiles: Option<Tiles>) {
        if let Some(previous) = std::mem::replace(&mut self.staged, tiles) {
            rayon::spawn(move || drop(previous));
        }
    }

    pub(crate) fn prepare(
        &mut self,
        inputs: CoverageInputs,
        terrain: &TerrainCache,
        frame: &SceneFrame,
        ctx: &egui::Context,
    ) {
        if inputs
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| !snapshot.cells.is_empty())
            && self
                .mask_view
                .as_ref()
                .is_none_or(|(old, generation)| old != frame || *generation != terrain.generation())
        {
            self.visible = mask_plan(
                terrain
                    .tiles()
                    .iter()
                    .map(|tile| (tile.key, tile.coverage_span_px(frame))),
            );
            self.mask_view = Some((frame.clone(), terrain.generation()));
        }
        self.prepare_visible(inputs, ctx);
    }

    fn prepare_visible(&mut self, inputs: CoverageInputs, ctx: &egui::Context) {
        self.opacity = inputs.opacity;
        self.multiply = inputs.multiply;
        self.patterns = inputs.patterns;
        self.previous = false;
        self.preparing = inputs.preparing_visual;
        let Some(snapshot) = inputs
            .snapshot
            .filter(|snapshot| !snapshot.cells.is_empty())
        else {
            self.replace(None);
            self.stage(None);
            self.pending = None;
            self.failed = None;
            self.visible.clear();
            self.mask_view = None;
            return;
        };
        if self
            .presented
            .as_ref()
            .is_some_and(|ready| ready.snapshot.id.document != snapshot.id.document)
        {
            self.replace(None);
        }
        if self
            .staged
            .as_ref()
            .is_some_and(|ready| ready.snapshot.id != snapshot.id)
        {
            self.stage(None);
        }
        if self
            .failed
            .as_ref()
            .is_some_and(|failed| failed.id != snapshot.id || failed.keys != self.visible)
        {
            self.failed = None;
        }
        let mut failed = false;
        if let Some(job) = &self.pending {
            if job.id != snapshot.id {
                job.cancel.store(true, Ordering::Relaxed);
            }
            match job.result.try_recv() {
                Ok(Some(ready)) => {
                    self.pending = None;
                    if ready.snapshot.id == snapshot.id {
                        self.stage(Some(ready));
                    } else {
                        rayon::spawn(move || drop(ready));
                    }
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    failed = job.id == snapshot.id && job.keys == self.visible;
                    self.pending = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        // A camera move can change the desired detail while the worker runs.
        // Present a complete geographic set and refine it without leaving gaps.
        if self.staged.as_ref().is_some_and(|ready| {
            ready.snapshot.id == snapshot.id
                && self
                    .visible
                    .iter()
                    .all(|request| ready.tiles.contains_key(&request.key))
        }) {
            let complete = self.staged.take();
            self.replace(complete);
        }
        let covered = self.presented.as_ref().is_some_and(|ready| {
            ready.snapshot.id == snapshot.id
                && self.visible.iter().all(|request| {
                    ready
                        .tiles
                        .get(&request.key)
                        .is_some_and(|tile| tile.side() == request.side)
                })
        });
        if failed {
            let failure = self.failed.get_or_insert_with(|| TileFailure {
                id: snapshot.id,
                keys: self.visible.clone(),
                attempts: 0,
            });
            failure.attempts += 1;
        }
        if covered {
            self.failed = None;
        } else if self
            .failed
            .as_ref()
            .is_some_and(|failed| failed.attempts >= 2)
        {
            self.replace(None);
        } else if self.pending.is_none() && !self.visible.is_empty() && self.opacity > 0.0 {
            self.start(snapshot.clone(), self.visible.clone(), ctx);
        }
        self.preparing |= !covered && self.pending.is_some();
        self.previous = self.presented.as_ref().is_some_and(|ready| {
            ready.snapshot.id.run != inputs.requested
                || ready.snapshot.id != snapshot.id
                || inputs.preparing_visual
        });
    }

    fn start(
        &mut self,
        snapshot: Arc<RfDisplaySnapshot>,
        keys: Vec<MaskRequest>,
        ctx: &egui::Context,
    ) {
        let (tx, result) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.pending = Some(TileJob {
            id: snapshot.id,
            keys: keys.clone(),
            cancel: cancel.clone(),
            result,
        });
        let existing = self
            .staged
            .as_ref()
            .or(self.presented.as_ref())
            .filter(|ready| ready.snapshot.id == snapshot.id);
        let index = existing.map(|ready| ready.index.clone());
        let reuse: HashMap<_, _> = existing
            .into_iter()
            .flat_map(|ready| {
                keys.iter().filter_map(|request| {
                    ready
                        .tiles
                        .get(&request.key)
                        .filter(|tile| tile.side() == request.side)
                        .map(|tile| (request.key, tile.clone()))
                })
            })
            .collect();
        let wake = crate::app::repaint_wake(ctx);
        std::thread::spawn(move || {
            let build = || {
                let index = match index {
                    Some(index) => index,
                    None => Arc::new(CoverageIndex::build(&snapshot.cells, &cancel)?),
                };
                let mut tiles = reuse;
                for MaskRequest { key, side } in keys {
                    if cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    if let std::collections::hash_map::Entry::Vacant(entry) = tiles.entry(key) {
                        entry.insert(index.rasterize(&snapshot.cells, key, side, &cancel)?);
                    }
                }
                Some(Tiles {
                    snapshot,
                    index,
                    tiles,
                })
            };
            if tx.send(build()).is_ok() {
                wake.notify();
            }
        });
    }

    pub(crate) fn material(&self, key: TileKey) -> Option<CoverageMaterial> {
        if self.opacity <= 0.0 {
            return None;
        }
        let CoverageTile::Mask(mask) = self.presented.as_ref()?.tiles.get(&key)? else {
            return None;
        };
        let dim = if self.previous {
            STALE_COVERAGE_DIM
        } else {
            1.0
        };
        Some(CoverageMaterial {
            texture: mask.texture.clone(),
            opacity: self.opacity * dim,
            multiply: self.multiply,
        })
    }

    pub(crate) fn fit_source(&self) -> Option<PresentedCoverage<'_>> {
        let ready = self.presented.as_ref().filter(|_| self.opacity > 0.0)?;
        Some((&ready.snapshot.cells, ready.snapshot.style.thresholds))
    }

    pub(crate) fn status(&self) -> Option<&'static str> {
        if self.opacity <= 0.0 {
            return None;
        }
        match (self.preparing, self.previous, self.presented.is_some()) {
            (true, true, _) => Some("Previous coverage · Preparing coverage display"),
            (true, false, _) => Some("Preparing coverage display"),
            (false, true, _) => Some("Previous coverage"),
            (false, false, false) if self.failed.is_some() => Some("Coverage display unavailable"),
            _ => None,
        }
    }

    /// An elevated antenna can project over a different cell than its site.
    /// Look up the node's own coordinates in the displayed coverage masks.
    pub(crate) fn node_coverage(&self, lat: f64, lon: f64) -> (&[HexCell], Option<usize>) {
        let Some(ready) = self.presented.as_ref().filter(|_| self.opacity > 0.0) else {
            return (&[], None);
        };
        let point = crate::engine::terrain::GeoPoint { lat, lon };
        let ordinal = ready.tiles.iter().find_map(|(key, tile)| {
            let CoverageTile::Mask(mask) = tile else {
                return None;
            };
            mask.ordinal(key.uv(point)?)
        });
        (&ready.snapshot.cells, ordinal)
    }

    pub(crate) fn show_hover(&self, ui: &mut egui::Ui, hit: &TerrainHit) {
        let Some(ready) = self.presented.as_ref().filter(|_| self.opacity > 0.0) else {
            return;
        };
        let Some(CoverageTile::Mask(mask)) = ready.tiles.get(&hit.tile) else {
            return;
        };
        let Some(ordinal) = mask.ordinal(hit.uv) else {
            return;
        };
        let id = egui::Id::new("coverage_hover_3d");
        crate::app::ui::map::show_tooltip_at_pointer(
            ui.ctx(),
            egui::LayerId::new(egui::Order::Tooltip, id),
            id.with("card"),
            |ui| {
                if self.previous {
                    ui.strong("Previous coverage");
                }
                show_cell_result(ui, &ready.snapshot, ordinal);
            },
        );
    }

    pub(crate) fn paint_patterns(
        &mut self,
        ui: &egui::Ui,
        frame: &SceneFrame,
        terrain: &TerrainCache,
    ) {
        let Some(ready) = self
            .presented
            .as_ref()
            .filter(|_| self.opacity > 0.0 && self.patterns && !self.previous)
        else {
            return;
        };
        let meters_per_point = 156_543.0 * frame.anchor.center.lat.to_radians().cos()
            / 2.0_f64.powf(frame.anchor.zoom);
        if ready.snapshot.style.grid_resolution_m < 12.0 * meters_per_point {
            return;
        }
        let view = if let Some(view) = &self.pattern_view
            && view.frame == *frame
            && view.terrain_generation == terrain.generation()
        {
            view
        } else {
            self.pattern_view
                .insert(PatternView::sample(frame, terrain, ready))
        };
        if view.marks.is_empty() {
            return;
        }
        let painter = ui.painter().with_clip_rect(frame.rect);
        let color = egui::Color32::from_white_alpha((210.0 * self.opacity).round() as u8);
        let font = egui::FontId::monospace(10.0);
        let mut galleys = HashMap::with_capacity(6);
        for &(center, glyph) in &view.marks {
            let galley = galleys
                .entry(glyph)
                .or_insert_with(|| painter.layout_no_wrap(glyph.to_owned(), font.clone(), color));
            painter.galley(center - galley.size() * 0.5, Arc::clone(galley), color);
        }
    }

    pub(crate) fn show_legend(&self, ui: &egui::Ui, viewport: egui::Rect) {
        let Some(ready) = self.presented.as_ref().filter(|ready| {
            self.opacity > 0.0
                && self.visible.iter().any(|request| {
                    matches!(ready.tiles.get(&request.key), Some(CoverageTile::Mask(_)))
                })
        }) else {
            return;
        };
        let style = ready.snapshot.style;
        let mode = match style.mode {
            crate::jobs::CoverageMode::TxCoverage => "Transmit coverage",
            crate::jobs::CoverageMode::RxCoverage => "Receive coverage",
            crate::jobs::CoverageMode::TwoWayCoverage => "Two-way coverage",
        };
        let swatch = |ui: &mut egui::Ui, [r, g, b, a]: [u8; 4], label: &str| {
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(11.0, 8.0), egui::Sense::hover());
                ui.painter().rect_filled(
                    rect,
                    1.0,
                    egui::Color32::from_rgba_unmultiplied(r, g, b, a),
                );
                ui.label(label);
            });
        };
        egui::Area::new(egui::Id::new("map_3d_rf_legend"))
            .order(egui::Order::Middle)
            .interactable(false)
            .fixed_pos(viewport.right_bottom() - egui::vec2(8.0, 38.0))
            .pivot(egui::Align2::RIGHT_BOTTOM)
            .constrain_to(viewport)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.strong(mode);
                    match style.thresholds.2 {
                        CoverageMergeMode::BestUnit | CoverageMergeMode::UniqueCoverage
                            if !style.fade_color_fill =>
                        {
                            ui.label(if style.thresholds.2 == CoverageMergeMode::BestUnit {
                                "Best Unit"
                            } else {
                                "Unique Coverage"
                            });
                            for (label, color) in ready.index.owners.iter().take(5) {
                                swatch(ui, *color, label);
                            }
                            if ready.index.owners.len() > 5 {
                                ui.weak("Hover a cell to identify its owner.");
                            }
                        }
                        CoverageMergeMode::Redundancy => {
                            for (count, label) in [
                                "No serving sites",
                                "One serving site",
                                "Two serving sites",
                                "Three or more sites",
                            ]
                            .into_iter()
                            .enumerate()
                            {
                                let (r, g, b, a) =
                                    crate::coverage_bands::redundancy_color_rgba(count);
                                swatch(ui, [r, g, b, a], label);
                            }
                        }
                        _ => {
                            ui.label(if style.colors.smooth {
                                "Fade margin · continuous ramp"
                            } else {
                                "Fade margin"
                            });
                            let labels = [
                                format!("Good ≥ {:.1} dB", style.colors.good),
                                format!("Fair ≥ {:.1} dB", style.colors.fair),
                                format!("Marginal > {:.1} dB", style.colors.marginal),
                                format!("Poor ≤ {:.1} dB", style.colors.marginal),
                            ];
                            for (band, label) in SignalBand::ALL.into_iter().zip(labels) {
                                let (r, g, b) = band.rgb();
                                swatch(ui, [r, g, b, 255], &label);
                            }
                        }
                    }
                    if ready.index.missing_rf {
                        let (r, g, b, a) = crate::coverage_bands::MISSING_TERRAIN_RGBA;
                        swatch(ui, [r, g, b, a], "RF terrain unavailable");
                    }
                });
            });
    }
}

fn serving_site_count(cell: &HexCell, threshold_db: f64) -> usize {
    cell.best_unit.as_ref().map_or(0, |details| {
        details
            .margins
            .iter()
            .filter(|margin| f64::from(margin.fade_margin_db) >= threshold_db)
            .count()
    })
}

fn show_cell_result(ui: &mut egui::Ui, snapshot: &RfDisplaySnapshot, ordinal: usize) {
    let Some(cell) = snapshot.cells.get(ordinal) else {
        return;
    };
    if cell.unavailable_offline {
        ui.strong("Coverage unavailable · Missing terrain");
        ui.label("The coverage calculation had no usable terrain for this cell.");
        return;
    }

    let (marginal, _, merge) = snapshot.style.thresholds;
    let solved = snapshot.solved_margins.get(ordinal).copied();
    let details = cell.best_unit.as_ref();
    let owner_label = || {
        details.map(|details| {
            crate::app::ui::map::rf_coverage_node_label(details, details.winner_index)
        })
    };
    match merge {
        CoverageMergeMode::Redundancy => {
            ui.strong(format!(
                "Serving sites · {}",
                serving_site_count(cell, marginal)
            ));
            ui.label(format!(
                "Counts sites with a solved margin of at least {marginal:.1} dB."
            ));
        }
        CoverageMergeMode::UniqueCoverage => {
            ui.strong("Unique coverage");
            if let Some(name) = owner_label() {
                ui.label(format!("Serving site · {name}"));
            }
        }
        CoverageMergeMode::BestUnit if !snapshot.style.fade_color_fill => {
            let owner = owner_label().unwrap_or_else(|| "Unknown node".to_owned());
            ui.strong(format!("Best Unit · {owner}"));
        }
        CoverageMergeMode::BestUnit | CoverageMergeMode::MaxFadeMargin => {}
    }
    let margin = match (snapshot.style.mode, merge) {
        (crate::jobs::CoverageMode::TwoWayCoverage, _) => "Solved two-way margin",
        (_, CoverageMergeMode::Redundancy) => "Best solved fade margin",
        _ => "Solved fade margin",
    };
    ui.label(format!(
        "{margin} · {:.1} dB",
        solved.unwrap_or(cell.snr_db)
    ));
    if solved.is_some() {
        if snapshot.style.fade_color_fill {
            ui.label(format!("Smoothed display margin · {:.1} dB", cell.snr_db));
        } else {
            ui.label("The display blends neighboring cell colors.");
        }
    }
    if let Some(details) = details {
        crate::app::ui::map::show_rf_coverage_margin_rows(
            ui,
            details,
            merge != CoverageMergeMode::Redundancy,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    fn id(run: u64) -> RfDisplayId {
        RfDisplayId {
            document: 7,
            run,
            visual: 0,
        }
    }

    fn style() -> RfDisplayStyle {
        RfDisplayStyle {
            thresholds: (5.0, 2.0, CoverageMergeMode::MaxFadeMargin),
            mode: crate::jobs::CoverageMode::TxCoverage,
            colors: CoverageColorScale {
                good: 10.0,
                fair: 8.0,
                marginal: 5.0,
                smooth: false,
            },
            fade_color_fill: true,
            grid_resolution_m: 30.0,
        }
    }

    fn cell(polygon: Vec<(f64, f64)>, margin: f64, alpha: u8) -> HexCell {
        HexCell {
            polygon,
            color_rgba: (255, 0, 0, alpha),
            snr_db: margin,
            unavailable_offline: false,
            best_unit: None,
        }
    }

    #[test]
    fn fit_includes_opaque_poor_and_missing_cells_across_the_antimeridian() {
        let mut missing = cell(
            vec![(41.1, -179.98), (41.1, 179.98), (41.12, -179.99)],
            -999.0,
            255,
        );
        missing.unavailable_offline = true;
        let cells = [
            cell(
                vec![(41.0, 179.98), (41.0, -179.98), (41.02, 179.99)],
                -10.0,
                255,
            ),
            missing,
            cell(
                vec![(48.0, -135.0), (48.1, -135.0), (48.0, -135.1)],
                20.0,
                0,
            ),
            cell(
                vec![(55.0, -135.0), (55.1, -135.0), (55.0, f64::NAN)],
                20.0,
                255,
            ),
        ];
        let (west, east, south, north) = fit_bounds(&cells, 0.0).unwrap();
        assert!((east - west - 0.04).abs() < 1e-9);
        assert_eq!((south, north), (41.0, 41.12));
    }

    #[test]
    fn coverage_masks_follow_projected_size_within_one_upload() {
        let tile = |x| TileKey { zoom: 7, x, y: 42 };
        let plan = mask_plan((0..48).map(|x| (tile(x), if x == 0 { 1400.0 } else { 100.0 })));
        assert!(plan[0].side >= 1400);
        assert_eq!(plan[1].side, 128);
        let dense = mask_plan((0..48).map(|x| (tile(x), 2160.0)));
        assert!(dense.iter().all(|item| item.side >= 256));
        for requests in [plan, dense] {
            assert_eq!(requests.len(), 48);
            assert!(
                requests
                    .iter()
                    .map(|request| request.side.pow(2))
                    .sum::<usize>()
                    <= COVERAGE_PIXEL_BUDGET
            );
        }
    }

    #[test]
    fn enabled_patterns_do_not_make_a_zero_opacity_overlay_fittable() {
        let key = TileKey {
            zoom: 8,
            x: 42,
            y: 92,
        };
        let polygon = [[0.25, 0.25], [0.75, 0.25], [0.75, 0.75], [0.25, 0.75]].map(|uv| {
            let point = key.point(uv);
            (point.lat, point.lon)
        });
        let cells = Arc::new(vec![cell(polygon.to_vec(), -3.0, 255)]);
        let cancel = AtomicBool::new(false);
        let index = Arc::new(CoverageIndex::build(&cells, &cancel).unwrap());
        let tile = index.rasterize(&cells, key, 128, &cancel).unwrap();
        assert!(matches!(tile, CoverageTile::Mask(_)));
        let mut scene = CoverageScene::default();
        scene.replace(Some(Tiles {
            snapshot: Arc::new(RfDisplaySnapshot {
                id: id(1),
                cells,
                solved_margins: Vec::new(),
                style: style(),
            }),
            index,
            tiles: HashMap::from([(key, tile)]),
        }));
        scene.patterns = true;
        assert!(scene.material(key).is_none());
        assert!(scene.fit_source().is_none());
        scene.opacity = 0.01;
        assert!(scene.material(key).is_some());
        assert!(scene.fit_source().is_some());
    }

    #[test]
    fn settled_pattern_marks_are_reused_until_the_view_or_terrain_changes() {
        use crate::map::scene_3d::camera::{SceneCamera, ViewAnchor};
        use crate::map::scene_3d::terrain::GeoPoint;

        let mut scene = CoverageScene::default();
        scene.replace(Some(Tiles {
            snapshot: Arc::new(RfDisplaySnapshot {
                id: id(1),
                cells: Arc::default(),
                solved_margins: Vec::new(),
                style: style(),
            }),
            index: Arc::default(),
            tiles: HashMap::new(),
        }));
        scene.patterns = true;
        scene.opacity = 1.0;
        let terrain = TerrainCache::default();
        let frame = SceneCamera::new(ViewAnchor {
            center: GeoPoint {
                lat: 47.5,
                lon: -122.2,
            },
            zoom: 17.0,
        })
        .frame(
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0)),
            1.0,
            [800, 600],
            1,
        )
        .unwrap();
        let cached = |generation| PatternView {
            frame: frame.clone(),
            terrain_generation: generation,
            marks: vec![(frame.rect.center(), "+")],
        };
        let ctx = egui::Context::default();
        let paint = |scene: &mut CoverageScene, frame| {
            ctx.run_test_frame(egui::RawInput::default(), |ui| {
                scene.paint_patterns(ui, frame, &terrain)
            })
            .shapes
            .into_iter()
            .any(|entry| matches!(entry.shape, egui::Shape::Text(_)))
        };
        scene.pattern_view = Some(cached(terrain.generation()));
        assert!(paint(&mut scene, &frame));
        scene.pattern_view = Some(cached(terrain.generation().wrapping_add(1)));
        assert!(!paint(&mut scene, &frame));
        scene.pattern_view = Some(cached(terrain.generation()));
        let next = SceneCamera::new(frame.anchor)
            .frame(frame.rect, 1.0, [800, 600], frame.generation + 1)
            .unwrap();
        assert!(!paint(&mut scene, &next));
    }

    fn cell_labels(snapshot: &RfDisplaySnapshot) -> Vec<String> {
        let ctx = egui::Context::default();
        ctx.run_test_frame(egui::RawInput::default(), |ui| {
            show_cell_result(ui, snapshot, 0)
        })
        .shapes
        .into_iter()
        .filter_map(|clipped| match clipped.shape {
            egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
            _ => None,
        })
        .collect()
    }

    #[test]
    fn hover_matches_published_redundancy_and_separates_smoothed_fade_margin() {
        let mut raw = cell(vec![], 18.0, 255);
        raw.best_unit = Some(crate::jobs::BestUnitCoverage {
            nodes: Arc::default(),
            winner_index: 0,
            margins: [17.0, 5.0, 4.9]
                .into_iter()
                .enumerate()
                .map(
                    |(node_index, fade_margin_db)| crate::jobs::CoverageNodeMargin {
                        node_index: node_index as u32,
                        fade_margin_db,
                    },
                )
                .collect(),
            directional_margins: Vec::new(),
        });
        let mut data = RfDisplaySnapshot {
            id: id(1),
            style: style(),
            cells: Arc::new(vec![raw]),
            solved_margins: vec![17.0],
        };
        let fade = cell_labels(&data);
        assert!(
            fade.iter()
                .any(|text| text == "Solved fade margin · 17.0 dB")
        );
        assert!(
            fade.iter()
                .any(|text| text == "Smoothed display margin · 18.0 dB")
        );

        data.style.thresholds.2 = CoverageMergeMode::Redundancy;
        data.style.fade_color_fill = false;
        let redundancy = cell_labels(&data);
        assert!(redundancy.iter().any(|text| text == "Serving sites · 2"));
        assert!(
            redundancy
                .iter()
                .any(|text| text == "Best solved fade margin · 17.0 dB")
        );
        assert!(
            redundancy
                .iter()
                .any(|text| text == "The display blends neighboring cell colors.")
        );
        assert!(!redundancy.iter().any(|text| text.contains("Best Unit")));
    }

    #[test]
    fn superseded_and_preview_results_cannot_replace_accepted_coverage() {
        let mut publication = RfCoveragePublication {
            started: Some((id(1), style())),
            ..Default::default()
        };
        publication.accept(7, 1, false, None);
        publication.publish(7, RfVisualResult::default());
        let first = publication.current.as_ref().unwrap().id;
        publication.started = Some((id(3), style()));
        publication.accept(7, 2, true, None);
        publication.accept(6, 3, true, None);
        assert_eq!(publication.current.as_ref().unwrap().id, first);
        publication.accept(7, 3, true, None);
        assert_eq!(publication.current.as_ref().unwrap().id.run, 3);
        publication.clear();
        assert!(publication.current.is_none());
        assert!(!publication.accepts_visual(7, 3));
    }

    #[test]
    fn an_accepted_worker_can_finish_while_a_replacement_is_streaming() {
        let mut publication = RfCoveragePublication {
            started: Some((id(1), style())),
            ..Default::default()
        };
        publication.accept(7, 1, false, Some(120.0));
        let first_cancel = Arc::new(AtomicBool::new(false));
        let first = publication.begin_visual(7, first_cancel.clone()).unwrap();
        publication.started = Some((id(3), style()));
        assert!(publication.tracks_visual(&first_cancel));
        first.send(RfVisualResult::default()).unwrap();
        publication.poll(7);
        let displayed = publication.current.as_ref().unwrap();
        assert_eq!(displayed.id.run, 1);
        assert_eq!(displayed.style.grid_resolution_m, 120.0);

        publication.accept(7, 3, false, None);
        let retired_cancel = Arc::new(AtomicBool::new(false));
        let retired = publication.begin_visual(7, retired_cancel.clone()).unwrap();
        let current = publication
            .begin_visual(7, Arc::new(AtomicBool::new(false)))
            .unwrap();
        assert!(retired_cancel.load(Ordering::Relaxed));
        assert!(retired.send(RfVisualResult::default()).is_err());
        current.send(RfVisualResult::default()).unwrap();
        publication.poll(7);
        assert_eq!(publication.current.as_ref().unwrap().id.run, 3);
    }

    #[test]
    fn tile_completion_for_a_previous_view_does_not_publish_a_partial_generation() {
        let snapshot = |run| {
            Arc::new(RfDisplaySnapshot {
                id: id(run),
                style: style(),
                solved_margins: Vec::new(),
                cells: Arc::new(vec![HexCell {
                    polygon: vec![(45.0, -120.0), (45.0, -119.9), (45.1, -119.9)],
                    color_rgba: (20, 40, 60, 255),
                    snr_db: 12.0,
                    unavailable_offline: false,
                    best_unit: None,
                }]),
            })
        };
        let first = TileKey {
            zoom: 8,
            x: 42,
            y: 92,
        };
        let second = TileKey { x: 43, ..first };
        let empty_tiles = |snapshot, tile| Tiles {
            snapshot,
            index: Arc::default(),
            tiles: HashMap::from([(tile, CoverageTile::Empty(128))]),
        };
        let replacement = snapshot(2);
        let inputs = || CoverageInputs {
            snapshot: Some(replacement.clone()),
            requested: 2,
            preparing_visual: false,
            opacity: 0.0,
            multiply: false,
            patterns: false,
        };
        let (sender, result) = mpsc::channel();
        sender
            .send(Some(empty_tiles(replacement.clone(), first)))
            .unwrap();
        let mut scene = CoverageScene::default();
        scene.replace(Some(empty_tiles(snapshot(1), second)));
        scene.pending = Some(TileJob {
            id: id(2),
            keys: vec![MaskRequest {
                key: first,
                side: 128,
            }],
            cancel: Arc::default(),
            result,
        });
        let ctx = egui::Context::default();
        scene.visible = mask_plan([(second, 100.0)].into_iter());
        scene.prepare_visible(inputs(), &ctx);
        assert_eq!(scene.presented.as_ref().unwrap().snapshot.id.run, 1);
        scene.visible = mask_plan([(first, 100.0)].into_iter());
        scene.prepare_visible(inputs(), &ctx);
        assert_eq!(scene.presented.as_ref().unwrap().snapshot.id.run, 2);
        assert!(matches!(
            scene.presented.as_ref().unwrap().tiles.get(&first),
            Some(CoverageTile::Empty(_))
        ));
    }
}
