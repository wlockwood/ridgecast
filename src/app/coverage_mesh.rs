//! Source coverage shapes and one exact transformed view per visible layer.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Weak};

use eframe::egui;
use walkers::Position;

use crate::jobs::HexCell;
use crate::map::blend::{VectorCallbackCache, VectorRevisions};

/// Display settings baked into the mesh shapes; a change rebuilds the source mesh.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct CoverageMeshStyle {
    pub opacity: f32,
    pub patterns: bool,
}

/// The camera the source shapes were built under: `screen` is where `geographic` was drawn at
/// `zoom`, so vertices are stored relative to that point and can be re-projected on pan/zoom.
#[derive(Clone, Copy)]
pub(crate) struct CoverageMeshOrigin {
    pub geographic: Position,
    pub screen: egui::Pos2,
    pub zoom: f64,
}

/// The current camera: where the origin's geographic point projects to now, at what zoom.
#[derive(Clone, Copy)]
pub(crate) struct CoverageMeshView {
    pub projected_origin: egui::Pos2,
    pub zoom: f64,
    pub clip_rect: egui::Rect,
}

/// Bitwise identity of a `CoverageMeshView`, so float comparison is exact and `Eq`.
#[derive(PartialEq, Eq)]
struct ViewKey {
    projected_origin: [u32; 2],
    zoom: u64,
    // Multiply's GPU vertices also depend on this rectangle, even when the
    // screen-space transform is unchanged.
    clip_rect: [u32; 4],
}

impl From<CoverageMeshView> for ViewKey {
    fn from(view: CoverageMeshView) -> Self {
        Self {
            projected_origin: [
                view.projected_origin.x.to_bits(),
                view.projected_origin.y.to_bits(),
            ],
            zoom: view.zoom.to_bits(),
            clip_rect: [
                view.clip_rect.min.x.to_bits(),
                view.clip_rect.min.y.to_bits(),
                view.clip_rect.max.x.to_bits(),
                view.clip_rect.max.y.to_bits(),
            ],
        }
    }
}

/// Shapes ready to paint plus change counters for GPU caches (`VectorCallbackCache`).
#[derive(Clone)]
pub(crate) struct CoverageMeshFrame {
    pub shapes: Vec<egui::Shape>,
    /// Changes whenever any vertex position or color changes.
    pub revision: usize,
    /// Changes only when indices/vertex counts change, so a pan or zoom keeps it and the GPU
    /// buffers can be updated in place.
    pub topology_revision: usize,
}

/// One layer's coverage mesh: the source shapes built once, plus a single re-projected view.
pub(crate) struct CoverageMeshCacheEntry {
    source: CoverageMeshFrame,
    /// Identity of the cells the shapes were built from; see `represents_cells`.
    cells: Weak<Vec<HexCell>>,
    cell_count: usize,
    style: CoverageMeshStyle,
    origin: CoverageMeshOrigin,
    // Bounded to one view. Every miss starts from source, never from a prior
    // transformed result, and dropping this entry releases both snapshots.
    transformed: Option<(ViewKey, CoverageMeshFrame)>,
    multiply: VectorCallbackCache,
    /// Set by `CoverageMeshSlot::invalidate`: still drawn, but never matches, so it is rebuilt.
    outdated: bool,
}

/// Process-wide unique revision, so frames from different entries never compare equal.
fn next_revision() -> usize {
    static NEXT_REVISION: AtomicUsize = AtomicUsize::new(1);
    NEXT_REVISION.fetch_add(1, Ordering::Relaxed)
}

impl CoverageMeshCacheEntry {
    pub fn new(
        shapes: Vec<egui::Shape>,
        cells: &Arc<Vec<HexCell>>,
        style: CoverageMeshStyle,
        origin: CoverageMeshOrigin,
    ) -> Self {
        let revision = next_revision();
        Self {
            source: CoverageMeshFrame {
                shapes,
                revision,
                topology_revision: revision,
            },
            cells: Arc::downgrade(cells),
            cell_count: cells.len(),
            style,
            origin,
            transformed: None,
            multiply: VectorCallbackCache::default(),
            outdated: false,
        }
    }

    /// Whether the source mesh is still valid for these cells and style.
    pub fn matches(&self, cells: &Arc<Vec<HexCell>>, style: CoverageMeshStyle) -> bool {
        !self.outdated && self.represents_cells(cells) && self.style == style
    }

    fn represents_cells(&self, cells: &Arc<Vec<HexCell>>) -> bool {
        // Retaining a Weak prevents allocation-address reuse, but does not
        // cause streaming Arc::make_mut to clone the cell payload. make_mut
        // dissociates weak references on an in-place edit, invalidating this
        // identity even if the cell count stays the same.
        self.cells.as_ptr() == Arc::as_ptr(cells) && self.cell_count == cells.len()
    }

    pub fn geographic_origin(&self) -> Position {
        self.origin.geographic
    }

    #[cfg(test)]
    pub fn source_frame(&self) -> CoverageMeshFrame {
        self.source.clone()
    }

    /// The shapes re-projected to `view`, cached for exactly one view.
    ///
    /// Positions are `projected_origin + (pos - origin.screen) * 2^(zoom - origin.zoom)`.
    /// Only meshes and text are moved; other shapes are passed through untouched.
    pub fn frame(&mut self, view: CoverageMeshView) -> CoverageMeshFrame {
        let key = ViewKey::from(view);
        if let Some((cached_key, frame)) = &self.transformed
            && *cached_key == key
        {
            return frame.clone();
        }

        let mut shapes = self.source.shapes.clone();
        let scale = 2.0_f32.powf((view.zoom - self.origin.zoom) as f32);
        for shape in &mut shapes {
            if let egui::Shape::Mesh(mesh) = shape {
                for v in &mut Arc::make_mut(mesh).vertices {
                    let rel = v.pos - self.origin.screen;
                    v.pos = view.projected_origin + rel * scale;
                }
            } else if let egui::Shape::Text(text) = shape {
                let rel = text.pos - self.origin.screen;
                text.pos = view.projected_origin + rel * scale;
            }
        }

        // Do not seed this from the initial source frame: even a nominal
        // identity transform must execute the original f32 subtract/add.
        let frame = CoverageMeshFrame {
            shapes,
            revision: next_revision(),
            topology_revision: self.source.topology_revision,
        };
        self.transformed = Some((key, frame.clone()));
        frame
    }

    /// The GPU paint callback for the Multiply blend of `frame`, cached per `layer`.
    /// `None` when `rect` is empty (zero width or height).
    pub fn multiply_callback(
        &mut self,
        frame: &CoverageMeshFrame,
        layer: u64,
        rect: egui::Rect,
    ) -> Option<egui::PaintCallback> {
        self.multiply.get_or_create(
            layer,
            VectorRevisions {
                vertices: frame.revision,
                topology: frame.topology_revision,
            },
            rect,
            frame.shapes.iter().filter_map(|shape| match shape {
                egui::Shape::Mesh(mesh) => Some(mesh.as_ref()),
                _ => None,
            }),
        )
    }

    /// Converts this entry into the dimmed "stale" layer shown while a new run computes.
    ///
    /// Returns `None` unless the mesh was built from `cells` or the `processed` snapshot derived
    /// from them. Colors are dimmed by `STALE_COVERAGE_DIM` and the entry is re-keyed to `cells`.
    pub fn into_stale(
        mut self,
        cells: &Arc<Vec<HexCell>>,
        processed: Option<&Arc<Vec<HexCell>>>,
    ) -> Option<Self> {
        if !self.represents_cells(cells)
            && !processed.is_some_and(|processed| self.represents_cells(processed))
        {
            // A height-impact mesh can occupy the current display slot; it
            // must not become the stale coverage for a different source.
            return None;
        }
        self.transformed = None;
        self.source.revision = next_revision();
        // The displayed source can be a processed snapshot. Preserve the
        // existing promotion rule: reuse it only if its count matches the
        // unprocessed cells now owned by the stale layer.
        self.cells = Arc::downgrade(cells);
        for shape in &mut self.source.shapes {
            if let egui::Shape::Mesh(mesh) = shape {
                for v in &mut Arc::make_mut(mesh).vertices {
                    v.color = v.color.gamma_multiply(crate::app::STALE_COVERAGE_DIM);
                }
            } else if let egui::Shape::Text(text) = shape
                && let Some(color) = &mut text.override_text_color
            {
                *color = color.gamma_multiply(crate::app::STALE_COVERAGE_DIM);
            }
        }
        Some(self)
    }
}

/// A finished background build: the fill mesh in screen space at the build's origin, and where
/// each pattern glyph goes. Glyphs become text shapes on the UI thread, which owns the fonts.
pub(crate) struct BuiltCoverageMesh {
    pub mesh: egui::Mesh,
    pub glyphs: Vec<CoveragePatternGlyph>,
}

pub(crate) struct CoveragePatternGlyph {
    pub position: egui::Pos2,
    pub text: &'static str,
    pub alpha: u8,
}

struct PendingBuild {
    cells: Arc<Vec<HexCell>>,
    style: CoverageMeshStyle,
    origin: CoverageMeshOrigin,
    cancel: Arc<AtomicBool>,
    receiver: Receiver<BuiltCoverageMesh>,
}

/// One coverage layer's mesh: the entry on screen plus at most one rebuild on a worker.
///
/// Building projects and triangulates every cell, which is too slow for the UI thread on a
/// large coverage, so a cache miss starts a worker and the layer keeps drawing its last entry
/// until the new one lands. During a coverage run that also makes the map fill in
/// progressively: each finished build is shown while the next, larger one is built.
#[derive(Default)]
pub(crate) struct CoverageMeshSlot {
    pub entry: Option<CoverageMeshCacheEntry>,
    build: Option<PendingBuild>,
}

impl CoverageMeshSlot {
    /// Drops the mesh and abandons any build. For when the cells it showed are gone, so nothing
    /// built from them may appear again.
    pub fn reset(&mut self) {
        self.cancel_build();
        self.entry = None;
    }

    /// Abandons any build and marks the mesh for rebuilding, but keeps drawing it until the
    /// rebuild lands. For recolors and reprocessing of the same coverage, so the map does not
    /// flash empty.
    pub fn invalidate(&mut self) {
        self.cancel_build();
        if let Some(entry) = &mut self.entry {
            entry.outdated = true;
        }
    }

    /// Removes the entry for reuse elsewhere (the stale layer) and abandons any build, leaving
    /// the slot empty.
    pub fn take_entry(&mut self) -> Option<CoverageMeshCacheEntry> {
        self.cancel_build();
        self.entry.take()
    }

    fn cancel_build(&mut self) {
        if let Some(build) = self.build.take() {
            build.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Whether a rebuild is running on a worker.
    #[cfg(test)]
    pub fn is_building(&self) -> bool {
        self.build.is_some()
    }

    /// Installs a finished build, if one is ready, turning its glyph positions into shapes with
    /// `glyph_shapes`. Returns whether a new entry was installed.
    ///
    /// Any build still pending was started after the last `reset`/`invalidate`, so its result
    /// belongs on screen even if the cells have moved on since; the caller starts the next build.
    pub fn collect(
        &mut self,
        glyph_shapes: impl FnOnce(&[CoveragePatternGlyph]) -> Vec<egui::Shape>,
    ) -> bool {
        let Some(pending) = &self.build else {
            return false;
        };
        let built = match pending.receiver.try_recv() {
            Ok(built) => built,
            Err(TryRecvError::Empty) => return false,
            // The worker exited without a result; the next frame starts another.
            Err(TryRecvError::Disconnected) => {
                self.build = None;
                return false;
            }
        };
        let pending = self.build.take().expect("checked above");
        let mut shapes = Vec::with_capacity(1 + built.glyphs.len());
        if !built.mesh.is_empty() {
            shapes.push(egui::Shape::mesh(built.mesh));
        }
        shapes.extend(glyph_shapes(&built.glyphs));
        self.entry = Some(CoverageMeshCacheEntry::new(
            shapes,
            &pending.cells,
            pending.style,
            pending.origin,
        ));
        true
    }

    /// Starts building a mesh for `cells` at `origin` unless the entry already matches them or a
    /// build is running. A running build for older cells is left to finish, so something
    /// current-ish reaches the screen; the next frame starts a build for the newest cells.
    pub fn ensure_build(
        &mut self,
        ctx: &egui::Context,
        cells: &Arc<Vec<HexCell>>,
        style: CoverageMeshStyle,
        origin: CoverageMeshOrigin,
        dim: f32,
    ) {
        if self.build.is_some()
            || self
                .entry
                .as_ref()
                .is_some_and(|entry| entry.matches(cells, style))
        {
            return;
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cells = Arc::clone(cells);
        let worker_cancel = Arc::clone(&cancel);
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("coverage-mesh".to_string())
            .spawn(move || {
                if let Some(built) =
                    build_coverage_mesh(&worker_cells, origin, style, dim, &worker_cancel)
                    && sender.send(built).is_ok()
                {
                    repaint.request_repaint();
                }
            });
        if spawned.is_ok() {
            self.build = Some(PendingBuild {
                cells: Arc::clone(cells),
                style,
                origin,
                cancel,
                receiver,
            });
        }
    }
}

/// Fan-triangulates every cell's polygon into one mesh, in screen space for the camera at
/// `origin` (the same Web Mercator math as `walkers::Projector`, relative to the origin
/// point). With `style.patterns`, also places one glyph per cell by signal band. `None` if
/// canceled.
pub(crate) fn build_coverage_mesh(
    cells: &[HexCell],
    origin: CoverageMeshOrigin,
    style: CoverageMeshStyle,
    dim: f32,
    cancel: &AtomicBool,
) -> Option<BuiltCoverageMesh> {
    let origin_pixels = walkers::mercator::project(origin.geographic, origin.zoom);
    let opacity = style.opacity.clamp(0.0, 1.0) * dim.clamp(0.0, 1.0);
    let to_screen = |lat: f64, lon: f64| {
        let pixels = walkers::mercator::project(Position::new(lon, lat), origin.zoom);
        origin.screen
            + egui::vec2(
                (pixels.x() - origin_pixels.x()) as f32,
                (pixels.y() - origin_pixels.y()) as f32,
            )
    };
    let mut mesh = egui::Mesh::default();
    let mut glyphs = Vec::new();
    let mut points = Vec::new();
    for (index, cell) in cells.iter().enumerate() {
        if index % 4096 == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        points.clear();
        points.extend(cell.polygon.iter().map(|(lat, lon)| to_screen(*lat, *lon)));
        if points.len() < 3 {
            continue;
        }
        let (r, g, b, stored_alpha) = cell.color_rgba;
        let alpha = coverage_alpha(stored_alpha, opacity);
        let color = egui::Color32::from_rgba_unmultiplied(r, g, b, alpha);
        let n = points.len() as f32;
        let center = points
            .iter()
            .fold(egui::Pos2::ZERO, |sum, point| sum + point.to_vec2());
        let center = egui::pos2(center.x / n, center.y / n);
        let start = mesh.vertices.len() as u32;
        mesh.vertices.push(egui::epaint::Vertex {
            pos: center,
            uv: egui::Pos2::ZERO,
            color,
        });
        for point in &points {
            mesh.vertices.push(egui::epaint::Vertex {
                pos: *point,
                uv: egui::Pos2::ZERO,
                color,
            });
        }
        let corners = points.len() as u32;
        for i in 0..corners {
            mesh.indices
                .extend([start, start + 1 + i, start + 1 + ((i + 1) % corners)]);
        }
        if style.patterns && alpha > 0 {
            let (lat_sum, lon_sum) = cell.polygon.iter().fold((0.0, 0.0), |(lat, lon), point| {
                (lat + point.0, lon + point.1)
            });
            let count = cell.polygon.len() as f64;
            glyphs.push(CoveragePatternGlyph {
                position: to_screen(lat_sum / count, lon_sum / count),
                text: pattern_glyph(cell),
                alpha,
            });
        }
    }
    Some(BuiltCoverageMesh { mesh, glyphs })
}

/// The accessibility pattern glyph for a cell: denser for stronger signal, `?` where terrain was
/// unavailable offline.
pub(super) fn pattern_glyph(cell: &HexCell) -> &'static str {
    if cell.unavailable_offline {
        return "?";
    }
    match cell.snr_db {
        snr if snr < 10.0 => ".",
        snr if snr < 15.0 => ":",
        snr if snr < 20.0 => "+",
        snr if snr < 30.0 => "#",
        _ => "█",
    }
}

pub(super) fn coverage_alpha(stored_alpha: u8, opacity: f32) -> u8 {
    (f32::from(stored_alpha) * opacity.clamp(0.0, 1.0)).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    fn cells() -> Arc<Vec<HexCell>> {
        Arc::new(vec![HexCell {
            polygon: vec![(46.0, -123.0), (46.001, -123.0), (46.0, -123.001)],
            color_rgba: (10, 20, 30, 127),
            snr_db: 12.0,
            unavailable_offline: false,
            best_unit: None,
        }])
    }

    fn style() -> CoverageMeshStyle {
        CoverageMeshStyle {
            opacity: 0.75,
            patterns: true,
        }
    }

    fn origin() -> CoverageMeshOrigin {
        CoverageMeshOrigin {
            geographic: Position::new(-123.0, 46.0),
            screen: egui::pos2(12.25, -34.75),
            zoom: 10.0,
        }
    }

    fn view(zoom: f64, x: f32, y: f32) -> CoverageMeshView {
        CoverageMeshView {
            projected_origin: egui::pos2(x, y),
            zoom,
            clip_rect: egui::Rect::from_min_max(egui::pos2(-5.0, 7.0), egui::pos2(500.0, 700.0)),
        }
    }

    fn shapes() -> Vec<egui::Shape> {
        let mut shapes = vec![egui::Shape::mesh(egui::Mesh {
            indices: vec![2, 0, 1],
            vertices: [(-3.125, 7.875), (14.5, -5.25), (66.0, 19.25)]
                .into_iter()
                .enumerate()
                .map(|(i, (x, y))| egui::epaint::Vertex {
                    pos: egui::pos2(x, y),
                    uv: egui::pos2(i as f32 * 0.25, 0.125),
                    color: egui::Color32::from_rgba_unmultiplied(10 + i as u8, 70, 200, 151),
                })
                .collect(),
            texture_id: egui::TextureId::User(17),
        })];
        let ctx = egui::Context::default();
        let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            let galley = ui.painter().layout_no_wrap(
                "#?".into(),
                egui::FontId::monospace(14.0),
                egui::Color32::WHITE,
            );
            shapes.push(egui::Shape::Text(
                egui::epaint::TextShape::new(
                    egui::pos2(9.625, 27.25),
                    galley,
                    egui::Color32::YELLOW,
                )
                .with_override_text_color(egui::Color32::from_rgba_unmultiplied(20, 30, 40, 77))
                .with_angle(0.375)
                .with_opacity_factor(0.625)
                .with_underline(egui::Stroke::new(1.25, egui::Color32::GREEN)),
            ));
        });
        // Other shape kinds were not transformed by the original coverage path.
        shapes.push(egui::Shape::circle_filled(
            egui::pos2(31.0, 12.0),
            5.0,
            egui::Color32::BLUE,
        ));
        shapes
    }

    fn mesh(frame: &CoverageMeshFrame) -> &Arc<egui::Mesh> {
        let egui::Shape::Mesh(mesh) = &frame.shapes[0] else {
            panic!("missing mesh");
        };
        mesh
    }

    fn assert_payload(
        actual: &CoverageMeshFrame,
        original: &[egui::Shape],
        positions: [(f32, f32); 3],
        text_position: (f32, f32),
    ) {
        let mut expected = original.to_vec();
        let egui::Shape::Mesh(expected_mesh) = &mut expected[0] else {
            panic!("missing mesh");
        };
        for (vertex, (x, y)) in Arc::make_mut(expected_mesh)
            .vertices
            .iter_mut()
            .zip(positions)
        {
            vertex.pos = egui::pos2(x, y);
        }
        let egui::Shape::Text(text) = &mut expected[1] else {
            panic!("missing text");
        };
        text.pos = egui::pos2(text_position.0, text_position.1);
        // Includes texture, indices/order, UVs, colors, complete text layout,
        // styling, and untouched shapes in addition to the new positions.
        assert_eq!(actual.shapes, expected);
        for (vertex, (x, y)) in mesh(actual).vertices.iter().zip(positions) {
            assert_eq!(
                (vertex.pos.x.to_bits(), vertex.pos.y.to_bits()),
                (x.to_bits(), y.to_bits())
            );
        }
    }

    #[test]
    fn camera_changes_preserve_exact_payload_and_restart_from_source() {
        let source = shapes();
        let mut cache = CoverageMeshCacheEntry::new(source.clone(), &cells(), style(), origin());
        assert_eq!(cache.source_frame().shapes, source);
        let cases = [
            (
                view(10.0, 12.25, -34.75),
                [(-3.125, 7.875), (14.5, -5.25), (66.0, 19.25)],
                (9.625, 27.25),
            ),
            (
                view(11.0, 1.25, 2.75),
                [(-29.5, 88.0), (5.75, 61.75), (108.75, 110.75)],
                (-4.0, 126.75),
            ),
            (
                view(10.0, -10.0, 90.0),
                [(-25.375, 132.625), (-7.75, 119.5), (43.75, 144.0)],
                (-12.625, 152.0),
            ),
            (
                view(9.0, 100.0, -200.0),
                [(92.3125, -178.6875), (101.125, -185.25), (126.875, -173.0)],
                (98.6875, -169.0),
            ),
            (
                view(10.0, 12.25, -34.75),
                [(-3.125, 7.875), (14.5, -5.25), (66.0, 19.25)],
                (9.625, 27.25),
            ),
        ];
        for (view, positions, text_position) in cases {
            let first = cache.frame(view);
            assert_payload(&first, &source, positions, text_position);
            let repeated = cache.frame(view);
            assert_eq!(first.revision, repeated.revision);
            assert!(Arc::ptr_eq(mesh(&first), mesh(&repeated)));
            assert_eq!(first.shapes, repeated.shapes);
            assert_eq!(cache.source_frame().shapes, source);
        }
    }

    #[test]
    fn first_identity_replay_performs_original_f32_subtract_and_add() {
        let mut source = shapes();
        let egui::Shape::Mesh(source_mesh) = &mut source[0] else {
            unreachable!()
        };
        Arc::make_mut(source_mesh).vertices[0].pos = egui::pos2(1.0, -1.0);
        let egui::Shape::Text(text) = &mut source[1] else {
            unreachable!()
        };
        text.pos = egui::pos2(1.0, -1.0);
        let screen = egui::pos2(33_554_432.0, -33_554_432.0);
        let mut cache = CoverageMeshCacheEntry::new(
            source.clone(),
            &cells(),
            style(),
            CoverageMeshOrigin { screen, ..origin() },
        );
        let initial = cache.source_frame();
        assert_eq!(initial.shapes, source);
        let replay = cache.frame(view(10.0, screen.x, screen.y));
        assert_ne!(initial.revision, replay.revision);
        let point = mesh(&replay).vertices[0].pos;
        assert_eq!(
            (point.x.to_bits(), point.y.to_bits()),
            (0.0_f32.to_bits(), 0.0_f32.to_bits())
        );
        let egui::Shape::Text(text) = &replay.shapes[1] else {
            unreachable!()
        };
        assert_eq!(
            (text.pos.x.to_bits(), text.pos.y.to_bits()),
            (0.0_f32.to_bits(), 0.0_f32.to_bits())
        );
        assert_eq!(cache.source_frame().shapes, source);
    }

    #[test]
    fn every_view_argument_invalidates_and_only_one_view_is_retained() {
        let mut cache = CoverageMeshCacheEntry::new(shapes(), &cells(), style(), origin());
        let base = view(10.125, 12.25, -34.75);
        let mut changed = [base; 7];
        changed[0].zoom = f64::from_bits(base.zoom.to_bits() + 1);
        changed[1].projected_origin.x = f32::from_bits(base.projected_origin.x.to_bits() + 1);
        changed[2].projected_origin.y = f32::from_bits(base.projected_origin.y.to_bits() + 1);
        changed[3].clip_rect.min.x -= 1.0;
        changed[4].clip_rect.min.y += 1.0;
        changed[5].clip_rect.max.x += 1.0;
        changed[6].clip_rect.max.y += 1.0;
        for view in changed {
            let frame = cache.frame(base);
            let old_mesh = Arc::downgrade(mesh(&frame));
            let old_revision = frame.revision;
            drop(frame);
            let next = cache.frame(view);
            assert_ne!(next.revision, old_revision);
            assert!(
                old_mesh.upgrade().is_none(),
                "previous transformed view retained"
            );
            assert_eq!(cache.frame(view).revision, next.revision);
        }
    }

    #[test]
    fn equal_count_replacements_and_mutations_invalidate_without_cell_clones() {
        let mut original = cells();
        let cache = CoverageMeshCacheEntry::new(shapes(), &original, style(), origin());
        assert!(cache.matches(&original, style()));
        assert_eq!(Arc::strong_count(&original), 1);
        let replacement = cells();
        assert_eq!(original.len(), replacement.len());
        assert!(!cache.matches(&replacement, style()));
        let polygon = original[0].polygon.as_ptr();
        Arc::make_mut(&mut original)[0].color_rgba = (200, 10, 5, 100);
        assert_eq!(
            original[0].polygon.as_ptr(),
            polygon,
            "weak identity must not deep-clone cells"
        );
        assert!(!cache.matches(&original, style()));
        let mut replacement_cache =
            CoverageMeshCacheEntry::new(shapes(), &original, style(), origin());
        assert_ne!(
            cache.source_frame().revision,
            replacement_cache.source_frame().revision
        );
        assert!(replacement_cache.matches(&original, style()));
        let impact = cells();
        assert!(!replacement_cache.matches(&impact, style()));
        let original_frame = replacement_cache.frame(view(10.0, 12.25, -34.75));
        drop(replacement_cache);
        let mut impact_cache = CoverageMeshCacheEntry::new(shapes(), &impact, style(), origin());
        assert_ne!(
            original_frame.revision,
            impact_cache.frame(view(10.0, 12.25, -34.75)).revision
        );
    }

    #[test]
    fn opacity_and_pattern_changes_invalidate_the_source() {
        let cells = cells();
        let cache = CoverageMeshCacheEntry::new(shapes(), &cells, style(), origin());
        for changed in [
            CoverageMeshStyle {
                opacity: 0.25,
                ..style()
            },
            CoverageMeshStyle {
                patterns: false,
                ..style()
            },
        ] {
            assert!(!cache.matches(&cells, changed));
        }
        assert!(cache.matches(&cells, style()));
    }

    #[test]
    fn stale_promotion_dims_source_and_retires_the_old_transformed_view() {
        let processed = cells();
        let raw = cells();
        let source = shapes();
        let mut cache = CoverageMeshCacheEntry::new(source.clone(), &processed, style(), origin());
        let before = cache.frame(view(10.0, 12.25, -34.75));
        cache = cache.into_stale(&raw, Some(&processed)).unwrap();
        assert!(cache.matches(&raw, style()));
        assert!(!cache.matches(&processed, style()));
        let after = cache.frame(view(10.0, 12.25, -34.75));
        assert_ne!(before.revision, after.revision);
        assert!(!Arc::ptr_eq(mesh(&before), mesh(&after)));
        let mut expected = source;
        let egui::Shape::Mesh(expected_mesh) = &mut expected[0] else {
            unreachable!()
        };
        for vertex in &mut Arc::make_mut(expected_mesh).vertices {
            vertex.color = vertex.color.gamma_multiply(crate::app::STALE_COVERAGE_DIM);
        }
        let egui::Shape::Text(text) = &mut expected[1] else {
            unreachable!()
        };
        text.override_text_color = text
            .override_text_color
            .map(|c| c.gamma_multiply(crate::app::STALE_COVERAGE_DIM));
        assert_eq!(after.shapes, expected);
        assert_eq!(cache.source_frame().shapes, expected);
        let mut more_raw = cells();
        Arc::make_mut(&mut more_raw).push(raw[0].clone());
        cache = cache.into_stale(&more_raw, Some(&raw)).unwrap();
        assert!(
            !cache.matches(&more_raw, style()),
            "filtered and raw counts still differ"
        );
    }

    #[test]
    fn height_impact_mesh_cannot_be_promoted_as_unrelated_stale_coverage() {
        let impact = cells();
        let raw = cells();
        let processed = cells();
        let cache = CoverageMeshCacheEntry::new(shapes(), &impact, style(), origin());
        assert!(cache.into_stale(&raw, Some(&processed)).is_none());
        let cache = CoverageMeshCacheEntry::new(shapes(), &raw, style(), origin());
        assert!(cache.into_stale(&raw, None).unwrap().matches(&raw, style()));
    }

    #[test]
    fn stationary_frames_share_all_mesh_buffers_and_reset_releases_the_cache() {
        let mut cache = Some(CoverageMeshCacheEntry::new(
            shapes(),
            &cells(),
            style(),
            origin(),
        ));
        let current_view = view(10.375, 500.25, 612.875);
        let first = cache.as_mut().unwrap().frame(current_view);
        let first_mesh = mesh(&first);
        for _ in 0..100 {
            let repeated = cache.as_mut().unwrap().frame(current_view);
            assert_eq!(repeated.revision, first.revision);
            assert!(Arc::ptr_eq(mesh(&repeated), first_mesh));
            assert_eq!(
                mesh(&repeated).vertices.as_ptr(),
                first_mesh.vertices.as_ptr()
            );
            assert_eq!(
                mesh(&repeated).indices.as_ptr(),
                first_mesh.indices.as_ptr()
            );
        }
        let weak = Arc::downgrade(first_mesh);
        drop(first);
        cache = None;
        assert!(cache.is_none());
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn multiply_callbacks_follow_actual_frames_and_keep_topology_across_views() {
        let raw = cells();
        let style = style();
        let mut cache = CoverageMeshCacheEntry::new(shapes(), &raw, style, origin());
        let view = view(10.0, 12.25, -34.75);
        let source = cache.source_frame();
        let first = cache.multiply_callback(&source, 3, view.clip_rect).unwrap();
        let repeated = cache.multiply_callback(&source, 3, view.clip_rect).unwrap();
        assert!(Arc::ptr_eq(&first.callback, &repeated.callback));

        let transformed = cache.frame(view);
        assert_ne!(source.revision, transformed.revision);
        assert_eq!(source.topology_revision, transformed.topology_revision);
        let replay = cache
            .multiply_callback(&transformed, 3, view.clip_rect)
            .unwrap();
        assert!(!Arc::ptr_eq(&first.callback, &replay.callback));
        let repeated = cache
            .multiply_callback(&transformed, 3, view.clip_rect)
            .unwrap();
        assert!(Arc::ptr_eq(&replay.callback, &repeated.callback));

        let moved = cache.frame(CoverageMeshView {
            zoom: 10.375,
            ..view
        });
        assert_eq!(source.topology_revision, moved.topology_revision);
        let moved_callback = cache.multiply_callback(&moved, 3, view.clip_rect).unwrap();
        assert!(!Arc::ptr_eq(&replay.callback, &moved_callback.callback));
        cache = cache.into_stale(&raw, None).unwrap();
        let stale = cache.frame(view);
        assert_ne!(moved.revision, stale.revision);
        assert_eq!(source.topology_revision, stale.topology_revision);
        let stale_callback = cache.multiply_callback(&stale, 4, view.clip_rect).unwrap();
        assert!(!Arc::ptr_eq(
            &moved_callback.callback,
            &stale_callback.callback
        ));

        let impact = cells();
        let mut replacement = CoverageMeshCacheEntry::new(shapes(), &impact, style, origin());
        let new_frame = replacement.frame(view);
        assert_ne!(new_frame.topology_revision, source.topology_revision);
        let replaced_callback = replacement
            .multiply_callback(&new_frame, 3, view.clip_rect)
            .unwrap();
        assert!(!Arc::ptr_eq(&first.callback, &replaced_callback.callback));
    }

    /// Waits for the slot's worker and installs its result, failing after a few seconds.
    fn collect_build(slot: &mut CoverageMeshSlot) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !slot.collect(|glyphs| {
            glyphs
                .iter()
                .map(|glyph| egui::Shape::circle_filled(glyph.position, 1.0, egui::Color32::WHITE))
                .collect()
        }) {
            assert!(
                std::time::Instant::now() < deadline,
                "mesh build never landed"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn background_build_projects_like_the_map_projector() {
        let mut memory = walkers::MapMemory::default();
        let center = walkers::lat_lon(46.0005, -123.0005);
        memory.center_at(center);
        memory.set_zoom(14.3).unwrap();
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(800.0, 600.0));
        let projector = walkers::Projector::new(rect, &memory, center);
        let geographic = projector.unproject(rect.center().to_vec2());
        let origin = CoverageMeshOrigin {
            geographic,
            screen: projector.project(geographic).to_pos2(),
            zoom: memory.zoom(),
        };

        let built =
            build_coverage_mesh(&cells(), origin, style(), 1.0, &AtomicBool::new(false)).unwrap();

        // Vertex 0 is the fan center; the polygon corners follow in order.
        for (corner, (lat, lon)) in cells()[0].polygon.iter().enumerate() {
            let expected = projector.project(Position::new(*lon, *lat)).to_pos2();
            let actual = built.mesh.vertices[corner + 1].pos;
            assert!(
                (expected - actual).length() < 0.01,
                "corner {corner}: {actual:?} vs projector {expected:?}"
            );
        }
        assert_eq!(built.mesh.indices.len(), 9);
        assert_eq!(built.glyphs.len(), 1);
        assert_eq!(built.glyphs[0].text, ":");
    }

    #[test]
    fn coverage_opacity_scales_cell_alpha_and_patterns() {
        let mut cells = (*cells()).clone();
        for (index, alpha) in [255, 128, 0, 180].into_iter().enumerate() {
            let mut cell = cells[0].clone();
            let (r, g, b, _) = crate::coverage_run::BEST_UNIT_PALETTE[index];
            cell.color_rgba = (r, g, b, alpha);
            cell.unavailable_offline = index == 3;
            cells.push(cell);
        }
        for (opacity, dim, expected) in [
            (1.0, 1.0, [255, 128, 0, 180]),
            (0.5, 1.0, [128, 64, 0, 90]),
            (0.0, 1.0, [0, 0, 0, 0]),
            (1.0, 0.8, [204, 102, 0, 144]),
        ] {
            let styled = CoverageMeshStyle { opacity, ..style() };
            let built =
                build_coverage_mesh(&cells[1..], origin(), styled, dim, &AtomicBool::new(false))
                    .unwrap();
            let alphas: Vec<_> = built
                .mesh
                .vertices
                .as_chunks::<4>()
                .0
                .iter()
                .map(|fan| fan[0].color.a())
                .collect();
            assert_eq!(alphas, expected, "fill alpha at opacity {opacity}");
            assert!(
                built
                    .glyphs
                    .iter()
                    .map(|glyph| glyph.alpha)
                    .eq(expected.into_iter().filter(|alpha| *alpha > 0)),
                "pattern alpha at opacity {opacity}"
            );
        }
    }

    #[test]
    fn a_canceled_build_returns_nothing() {
        let cancel = AtomicBool::new(true);
        assert!(build_coverage_mesh(&cells(), origin(), style(), 1.0, &cancel).is_none());
    }

    #[test]
    fn a_slot_builds_off_thread_then_matches_its_cells() {
        let ctx = egui::Context::default();
        let cells = cells();
        let mut slot = CoverageMeshSlot::default();
        slot.ensure_build(&ctx, &cells, style(), origin(), 1.0);
        assert!(slot.is_building());
        collect_build(&mut slot);
        assert!(!slot.is_building());
        let entry = slot.entry.as_ref().expect("installed");
        assert!(entry.matches(&cells, style()));
        // A matching entry starts no further work.
        slot.ensure_build(&ctx, &cells, style(), origin(), 1.0);
        assert!(!slot.is_building());
    }

    #[test]
    fn invalidate_keeps_drawing_until_the_rebuild_lands_and_reset_clears() {
        let ctx = egui::Context::default();
        let cells = cells();
        let mut slot = CoverageMeshSlot::default();
        slot.ensure_build(&ctx, &cells, style(), origin(), 1.0);
        collect_build(&mut slot);

        slot.invalidate();
        let entry = slot.entry.as_ref().expect("still drawn after invalidate");
        assert!(!entry.matches(&cells, style()));
        slot.ensure_build(&ctx, &cells, style(), origin(), 1.0);
        assert!(slot.is_building());

        slot.reset();
        assert!(slot.entry.is_none());
        assert!(!slot.is_building());
    }

    #[test]
    fn a_build_for_older_cells_still_lands_so_the_map_fills_in() {
        let ctx = egui::Context::default();
        let older = cells();
        let newer = Arc::new(older.iter().cloned().chain(older.iter().cloned()).collect());
        let mut slot = CoverageMeshSlot::default();
        slot.ensure_build(&ctx, &older, style(), origin(), 1.0);
        // New cells arrive while the first build runs: it is left to finish.
        slot.ensure_build(&ctx, &newer, style(), origin(), 1.0);
        collect_build(&mut slot);
        assert!(slot.entry.as_ref().unwrap().matches(&older, style()));
        // The next frame starts the build for the newest cells.
        slot.ensure_build(&ctx, &newer, style(), origin(), 1.0);
        collect_build(&mut slot);
        assert!(slot.entry.as_ref().unwrap().matches(&newer, style()));
    }
}
