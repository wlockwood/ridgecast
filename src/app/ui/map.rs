//! Map rendering, hit testing, and direct map interactions.
//!
//! Expensive overlays are cached or produced by background jobs. This module
//! consumes those snapshots and keeps per-frame work viewport-bounded.

use eframe::egui;
use walkers::{Map, Position};

use crate::analysis::packet_delivery::routes::PacketRoute;
use crate::app::coverage_mesh::{
    CoverageMeshCacheEntry, CoverageMeshFrame, CoverageMeshOrigin, CoverageMeshStyle,
    CoverageMeshView, CoveragePatternGlyph,
};
use crate::app::graph_colors::EffectivePalette;
use crate::app::link_display::{ColorRange, LinkDisplaySettings};
use crate::app::packet_delivery::PacketDeliveryScope;
use crate::app::ui::{clip_line_to_rect, detail_rows, node_tooltip, score_color, snr_color};
use crate::app::{
    LinkViewMode, NetworkCommand, NodeNameView, RidgeCastApp, SiteFinderResult, ViewMode,
};
use crate::graph::models::{NodeId, NodeProfile};

mod map_terrain;
mod packet_menu;
mod point_details;
mod ruler;
pub(crate) use map_terrain::MapTerrainQueries;
pub(crate) use ruler::AnchorPress as RulerAnchorPress;

fn nearest_map_node<'a>(
    nodes: impl Iterator<Item = &'a NodeProfile>,
    projector: &walkers::Projector,
    pointer: egui::Pos2,
    radius: f32,
) -> Option<&'a NodeProfile> {
    let limit = radius * radius;
    nodes
        .filter_map(|node| {
            let center = projector.project(Position::new(node.lon, node.lat));
            let distance = (center - pointer.to_vec2()).length_sq();
            (distance < limit).then_some((node, distance))
        })
        .min_by(|(a, a_dist), (b, b_dist)| a_dist.total_cmp(b_dist).then(a.id.cmp(&b.id)))
        .map(|(node, _)| node)
}

/// Perpendicular distance (screen px) the selected-link evaluation overlay is shifted from the
/// link's centerline, toward the side of the arrow whose direction was selected.
const LINK_OVERLAY_OFFSET_PX: f32 = 8.0;
/// Stroke width of the selected-link evaluation overlay.
const LINK_OVERLAY_STROKE_WIDTH: f32 = 6.0;
/// Extra clearance kept between the overlay's outer edge and the relocated whisker.
const LINK_OVERLAY_WHISKER_MARGIN: f32 = 2.0;
/// Base stroke width (screen px) of a network link's arrow, before selection emphasis.
const LINK_BASE_STROKE_WIDTH: f32 = 2.0;
/// How much wider a link is drawn when it touches a selected node.
const LINK_SELECTED_WIDTH_SCALE: f32 = 1.75;
/// How much of their opacity links keep when a selection exists but excludes them.
const LINK_UNRELATED_ALPHA_SCALE: f32 = 0.6;
const MAX_VISIBLE_VECTOR_HEXES: usize = 30_000;
const MAX_VISIBLE_SUBPIXEL_HEXES: usize = 2_000;
const MIN_VECTOR_FILL_RADIUS_PX: f32 = 0.35;
const MIN_VECTOR_OUTLINE_RADIUS_PX: f32 = 2.5;
const MIN_CHILD_CENTERS_FOR_REFINED_PARENT: usize = 4;
// Neighbor across each edge between pointy-hex corners at 30° + n·60°.
const SITE_FINDER_EDGE_NEIGHBORS: [(i32, i32); 6] =
    [(0, 1), (-1, 1), (-1, 0), (0, -1), (1, -1), (1, 0)];

/// Coarse cells (at `coarse_resolution`) that a finer tier of `children` subdivides.
///
/// Children sit on the global lattice at half resolution, so a subdivided parent has a child
/// exactly on its own center; its six other children lie on its edges, where binning them is a
/// floating-point coin toss. Scans saved before children were lattice-aligned have no exact
/// center child, so a parent holding `MIN_CHILD_CENTERS_FOR_REFINED_PARENT` child centers also
/// counts.
fn refined_parents(
    children: impl Iterator<Item = (f64, f64)>,
    coarse_resolution: f64,
) -> std::collections::HashSet<(i32, i32)> {
    use crate::engine::site_finder::{hex_to_latlon_global, latlon_to_hex_global};
    let mut refined = std::collections::HashSet::new();
    let mut child_counts = std::collections::HashMap::new();
    for (lat, lon) in children {
        let coord = latlon_to_hex_global(lat, lon, coarse_resolution);
        let (center_lat, center_lon) = hex_to_latlon_global(coord.0, coord.1, coarse_resolution);
        if (lat - center_lat).abs() < 1e-9 && (lon - center_lon).abs() < 1e-9 {
            refined.insert(coord);
        }
        *child_counts.entry(coord).or_insert(0usize) += 1;
    }
    refined.extend(child_counts.into_iter().filter_map(|(coord, count)| {
        (count >= MIN_CHILD_CENTERS_FOR_REFINED_PARENT).then_some(coord)
    }));
    refined
}

/// Where `score` falls between the lowest and highest Site Finder scores shown:
/// 1.0 (green) is the best site, matching the ham-marker legend. A range too
/// narrow to rank gives every node the middle shade.
fn site_score_shade(score: f32, min: f32, max: f32) -> f64 {
    if max - min > 0.001 {
        f64::from((score - min) / (max - min)).clamp(0.0, 1.0)
    } else {
        0.5
    }
}

/// Text shapes for coverage pattern glyphs, centered on each position. Laid out here because
/// only the UI thread has the fonts; egui caches the handful of distinct glyph galleys.
fn pattern_glyph_shapes(
    painter: &egui::Painter,
    glyphs: &[CoveragePatternGlyph],
) -> Vec<egui::Shape> {
    let font_id = egui::FontId::monospace(14.0);
    glyphs
        .iter()
        .map(|glyph| {
            let galley = painter.layout_no_wrap(
                glyph.text.to_string(),
                font_id.clone(),
                egui::Color32::WHITE,
            );
            let text_position = glyph.position - galley.rect.center().to_vec2();
            egui::Shape::Text(
                egui::epaint::TextShape::new(text_position, galley, egui::Color32::WHITE)
                    .with_override_text_color(egui::Color32::from_white_alpha(glyph.alpha)),
            )
        })
        .collect()
}

/// Hover card that follows the pointer over map features. Same placement as
/// the `egui::show_tooltip_at_pointer` helper that egui 0.36 removed.
fn show_tooltip_at_pointer<R>(
    ctx: &egui::Context,
    parent_layer: egui::LayerId,
    widget_id: egui::Id,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> Option<R> {
    egui::Tooltip::always_open(
        ctx.clone(),
        parent_layer,
        widget_id,
        egui::PopupAnchor::Pointer,
    )
    .gap(12.0)
    .show(add_contents)
    .map(|response| response.inner)
}

/// Walkers zoom speed for this frame, compensating for frame time on wheel scrolls.
fn map_zoom_speed(input: &egui::InputState) -> f64 {
    const DEFAULT_SPEED: f64 = 2.0;
    if input.zoom_delta() != 1.0
        || input.smooth_scroll_delta.y == 0.0
        || input
            .pointer
            .button_double_clicked(egui::PointerButton::Primary)
        || input
            .pointer
            .button_double_clicked(egui::PointerButton::Secondary)
    {
        return DEFAULT_SPEED;
    }
    // Walkers multiplies wheel scroll by this clamped frame duration before
    // applying zoom_speed. Cancel that duration so an identical wheel event
    // changes zoom equally on a fast frame and a busy frame. Pinch and
    // double-click gestures keep Walkers' normal speed.
    let frame_dt = input
        .stable_dt
        .clamp(input.predicted_dt * 0.5, input.predicted_dt * 2.0);
    if frame_dt > 0.0 && frame_dt.is_finite() && input.predicted_dt.is_finite() {
        DEFAULT_SPEED * f64::from(input.predicted_dt / frame_dt)
    } else {
        DEFAULT_SPEED
    }
}

/// Everything a cached Site Finder vector mesh depends on, with floats stored as bits so the key
/// is `Hash`/`Eq` and a one-ulp pan counts as a change.
#[derive(Clone, Copy, Hash, PartialEq)]
struct SiteFinderVectorViewKey {
    revision: u64,
    scan_version: u64,
    result_count: usize,
    center_lon_bits: u64,
    center_lat_bits: u64,
    zoom_bits: u64,
    clip_rect_bits: [u32; 4],
    opacity_bits: u32,
    multiply: bool,
}

pub(crate) struct SiteFinderVectorTier {
    fill: std::sync::Arc<egui::Mesh>,
    outline: std::sync::Arc<egui::Mesh>,
}

pub(crate) struct SiteFinderVectorCache {
    key: SiteFinderVectorViewKey,
    tiers: Vec<SiteFinderVectorTier>,
    multiply_callback: Option<egui::PaintCallback>,
    raster_lod: bool,
}

impl SiteFinderVectorViewKey {
    /// Same camera, style and scan, ignoring the results `revision` and `result_count`, so a
    /// cache from a slightly older partial scan can stay on screen while a rebuild runs.
    fn same_view(self, other: Self) -> bool {
        self.scan_version == other.scan_version
            && self.center_lon_bits == other.center_lon_bits
            && self.center_lat_bits == other.center_lat_bits
            && self.zoom_bits == other.zoom_bits
            && self.clip_rect_bits == other.clip_rect_bits
            && self.opacity_bits == other.opacity_bits
            && self.multiply == other.multiply
    }
}

#[derive(Default)]
pub(crate) struct SiteFinderVectorWork {
    pending: Option<PendingSiteFinderVector>,
    snapshot: Option<SiteFinderResultsSnapshot>,
    ready_snapshot: Option<SiteFinderResultsSnapshot>,
}

#[derive(Clone)]
struct SiteFinderResultsSnapshot {
    revision: u64,
    results: std::sync::Arc<crate::site_results::SiteResults>,
    overlays: std::sync::Arc<crate::site_results::SiteResults>,
}

impl SiteFinderResultsSnapshot {
    /// True when the live results only appended rows to this snapshot, i.e. the snapshot is a
    /// still-valid partial view of a streaming scan.
    fn is_prefix_of(
        &self,
        results: &crate::site_results::SiteResults,
        overlays: &crate::site_results::SiteResults,
    ) -> bool {
        self.results.is_prefix_of(results) && self.overlays.is_prefix_of(overlays)
    }

    /// Reuses the cached snapshot while the revision and both `Arc`s are unchanged (pointer
    /// identity, not content), otherwise captures the current ones.
    fn get_or_create<'a>(
        slot: &'a mut Option<Self>,
        revision: u64,
        results: &std::sync::Arc<crate::site_results::SiteResults>,
        overlays: &std::sync::Arc<crate::site_results::SiteResults>,
    ) -> &'a Self {
        if slot.as_ref().is_none_or(|snapshot| {
            snapshot.revision != revision
                || !std::sync::Arc::ptr_eq(&snapshot.results, results)
                || !std::sync::Arc::ptr_eq(&snapshot.overlays, overlays)
        }) {
            *slot = Some(Self {
                revision,
                results: results.clone(),
                overlays: overlays.clone(),
            });
        }
        slot.as_ref().unwrap()
    }
}

impl SiteFinderVectorWork {
    /// Signals the in-flight vector build (if any) to stop and drops cached snapshots. The
    /// worker checks the flag cooperatively, so it may run briefly after this returns.
    pub(crate) fn cancel(&mut self) {
        if let Some(pending) = self.pending.as_ref() {
            pending
                .cancelled
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.snapshot = None;
        self.ready_snapshot = None;
    }
}

struct PendingSiteFinderVector {
    key: SiteFinderVectorViewKey,
    snapshot: SiteFinderResultsSnapshot,
    receiver: std::sync::mpsc::Receiver<Option<SiteFinderVectorCache>>,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Result count above which a raster preview is prepared in the background while the vector view
/// is still showing, so zooming out past the vector limits has an image ready.
const SITE_FINDER_RASTER_PREVIEW_MIN_HEXES: usize = 10_000;

#[derive(Clone, Copy, PartialEq, Eq)]
struct SiteFinderRasterKey {
    revision: u64,
    scan_version: u64,
    zoom_bits: u32,
    opacity_bits: u32,
    multiply: bool,
}

impl SiteFinderRasterKey {
    fn same_view(self, other: Self) -> bool {
        self.scan_version == other.scan_version
            && self.zoom_bits == other.zoom_bits
            && self.opacity_bits == other.opacity_bits
            && self.multiply == other.multiply
    }
}

#[derive(Default)]
pub(crate) struct SiteFinderRasterWork {
    pending: Option<PendingSiteFinderRaster>,
    ready_key: Option<SiteFinderRasterKey>,
    ready_has_image: bool,
    snapshot: Option<SiteFinderResultsSnapshot>,
    ready_snapshot: Option<SiteFinderResultsSnapshot>,
}

impl SiteFinderRasterWork {
    /// Signals the in-flight raster build (if any) to stop and forgets the ready image and
    /// snapshots.
    pub(crate) fn cancel(&mut self) {
        if let Some(pending) = self.pending.as_ref() {
            pending
                .cancelled
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.ready_key = None;
        self.ready_has_image = false;
        self.snapshot = None;
        self.ready_snapshot = None;
    }
}

struct PendingSiteFinderRaster {
    key: SiteFinderRasterKey,
    snapshot: SiteFinderResultsSnapshot,
    receiver: std::sync::mpsc::Receiver<Option<SiteFinderRaster>>,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

struct SiteFinderRaster {
    key: SiteFinderRasterKey,
    bounds: (f64, f64, f64, f64),
    size: [u32; 2],
    image: egui::ColorImage,
    multiply_pixels: std::sync::Arc<[u8]>,
}

struct SiteFinderRasterInput<'a> {
    results: &'a std::sync::Arc<crate::site_results::SiteResults>,
    overlays: &'a std::sync::Arc<crate::site_results::SiteResults>,
    zoom: f32,
    opacity: f32,
    revision: u64,
    scan_version: u64,
    blend_mode: crate::map::tiles::OverlayBlendMode,
}

/// Draws a node that is still waiting on data as a ring around its marker.
///
/// With no known fraction the arc has a fixed length and spins (requesting repaints until the
/// work settles); with a fraction it fills clockwise from the top like a progress ring.
fn draw_busy_donut(
    ui: &egui::Ui,
    center: egui::Pos2,
    radius: f32,
    color: egui::Color32,
    status: crate::app::node_work::NodeWorkStatus,
) {
    use std::f32::consts::TAU;

    let painter = ui.painter();
    let width = 2.5;
    // The hole is what distinguishes it from a settled node at a glance, so the
    // ring sits slightly outside the usual marker radius and leaves the middle
    // empty.
    let ring = radius + 1.0;
    painter.circle_stroke(
        center,
        ring,
        egui::Stroke::new(width, egui::Color32::from_black_alpha(140)),
    );

    let time = ui.input(|i| i.time) as f32;
    // Known progress fills that fraction of the ring; an unknown one shows a
    // fixed arc so the motion still reads as activity rather than as 0%.
    let sweep = match status.fraction {
        Some(fraction) => (fraction.clamp(0.0, 1.0) * TAU).max(0.12 * TAU),
        None => 0.28 * TAU,
    };
    let start = if status.fraction.is_some() {
        -TAU / 4.0
    } else {
        (time * 2.4) % TAU
    };
    let steps = 28;
    let points: Vec<egui::Pos2> = (0..=steps)
        .map(|step| {
            let angle = start + sweep * step as f32 / steps as f32;
            egui::pos2(center.x + ring * angle.cos(), center.y + ring * angle.sin())
        })
        .collect();
    painter.add(egui::Shape::line(points, egui::Stroke::new(width, color)));

    // A pip riding the ring keeps the motion obvious once the arc is nearly
    // closed, which is exactly when a stalled run is easiest to mistake for a
    // finished one.
    let pip = start + sweep;
    painter.circle_filled(
        egui::pos2(center.x + ring * pip.cos(), center.y + ring * pip.sin()),
        width * 0.8,
        egui::Color32::WHITE,
    );

    if status.fraction.is_none() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(33));
    }
}

/// Draws the progress and estimate under a busy node.
fn draw_work_badge(
    ui: &egui::Ui,
    center: egui::Pos2,
    top_offset: f32,
    status: crate::app::node_work::NodeWorkStatus,
) {
    let painter = ui.painter();
    // Fixed-width, and every number in the text is padded to its widest form.
    // The badge is centered on its node, so a string that grows by a character
    // moves both of its edges: in a proportional font a badge counting up
    // through the percentages visibly twitches from side to side.
    let galley = painter.layout_no_wrap(
        status.badge_text(),
        egui::FontId::monospace(10.0),
        egui::Color32::from_rgb(235, 235, 235),
    );
    let rect = egui::Rect::from_center_size(
        egui::pos2(center.x, center.y + top_offset + galley.size().y / 2.0),
        galley.size(),
    );
    painter.rect_filled(
        rect.expand2(egui::vec2(4.0, 2.0)),
        3.0,
        egui::Color32::from_black_alpha(200),
    );
    // A thin progress rule along the bottom of the badge, so the number and the
    // bar cannot disagree.
    if let Some(fraction) = status.fraction {
        let track = rect.expand2(egui::vec2(4.0, 2.0));
        let filled = egui::Rect::from_min_size(
            track.left_bottom() - egui::vec2(0.0, 2.0),
            egui::vec2(track.width() * fraction.clamp(0.0, 1.0), 2.0),
        );
        painter.rect_filled(filled, 1.0, egui::Color32::from_rgb(90, 170, 255));
    }
    painter.galley(rect.left_top(), galley, egui::Color32::WHITE);
}

/// The Best Unit color identifying a node, or `None` when the node has no coverage of its own.
///
/// A finished run's assignments win. `pending_ids` covers the window before the first run
/// finishes: those nodes take palette slots in order so the map is not colorless while the
/// calculation runs. Written as a free function because the map closure captures individual
/// app fields rather than `self`.
fn best_unit_node_color(
    assigned: &std::collections::HashMap<crate::graph::models::NodeId, egui::Color32>,
    palette: &[(u8, u8, u8, u8)],
    pending_ids: &[crate::graph::models::NodeId],
    node_id: crate::graph::models::NodeId,
) -> Option<egui::Color32> {
    if let Some(&color) = assigned.get(&node_id) {
        return Some(color);
    }
    let slot = pending_ids.iter().position(|id| *id == node_id)?;
    let (red, green, blue, alpha) = *palette.get(slot % palette.len().max(1))?;
    Some(egui::Color32::from_rgba_unmultiplied(
        red, green, blue, alpha,
    ))
}

/// Appends a vertex (no texture, so UV is zero) and returns its index.
fn add_mesh_vertex(mesh: &mut egui::Mesh, pos: egui::Pos2, color: egui::Color32) -> u32 {
    let index = mesh.vertices.len() as u32;
    mesh.vertices.push(egui::epaint::Vertex {
        pos,
        uv: egui::Pos2::ZERO,
        color,
    });
    index
}

/// Adds a filled hexagon as a six-triangle fan around `center`; `corners` must be in order
/// around the hexagon.
fn add_hex_fill(
    mesh: &mut egui::Mesh,
    center: egui::Pos2,
    corners: &[egui::Pos2; 6],
    color: egui::Color32,
) {
    let center_index = add_mesh_vertex(mesh, center, color);
    let first_corner = mesh.vertices.len() as u32;
    for corner in corners {
        add_mesh_vertex(mesh, *corner, color);
    }
    for i in 0..6u32 {
        mesh.add_triangle(center_index, first_corner + i, first_corner + ((i + 1) % 6));
    }
}

/// Adds an anti-aliased line as a strip of three quads: a solid core of `width` plus a 1 px
/// feather on each side that fades to transparent. Zero-length segments are skipped.
fn add_line_quad(
    mesh: &mut egui::Mesh,
    start: egui::Pos2,
    end: egui::Pos2,
    width: f32,
    color: egui::Color32,
) {
    let edge = end - start;
    let length = edge.length();
    if length <= f32::EPSILON {
        return;
    }
    let unit_normal = egui::vec2(-edge.y, edge.x) / length;
    let inner = unit_normal * (width * 0.5);
    let outer = unit_normal * (width * 0.5 + 1.0);
    let transparent = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 0);
    let base = mesh.vertices.len() as u32;
    for (position, vertex_color) in [
        (start + outer, transparent),
        (end + outer, transparent),
        (start + inner, color),
        (end + inner, color),
        (start - inner, color),
        (end - inner, color),
        (start - outer, transparent),
        (end - outer, transparent),
    ] {
        add_mesh_vertex(mesh, position, vertex_color);
    }
    for band in 0..3u32 {
        let top_start = base + band * 2;
        let bottom_start = top_start + 2;
        mesh.add_triangle(top_start, top_start + 1, bottom_start + 1);
        mesh.add_triangle(top_start, bottom_start + 1, bottom_start);
    }
}

/// Whether the hex at `coord` is responsible for drawing its edge shared with `neighbor`. Edges
/// between two occupied hexes are drawn once (by the lexicographically smaller one); edges to an
/// empty neighbor are always drawn so the outer boundary is complete.
fn owns_site_finder_edge(
    coord: (i32, i32),
    neighbor: (i32, i32),
    occupied: &std::collections::HashSet<(i32, i32)>,
) -> bool {
    !occupied.contains(&neighbor) || coord < neighbor
}

/// Red (min) -> yellow -> green (max) ramp for `score`, clamped to the range. A degenerate range
/// (`max == min`) must be widened by the caller to avoid dividing by zero.
fn site_finder_heat_color(score: f32, min_score: f32, max_score: f32, alpha: u8) -> egui::Color32 {
    let normalized = ((score - min_score) / (max_score - min_score)).clamp(0.0, 1.0);
    let (red, green) = if normalized < 0.5 {
        (255, (normalized * 2.0 * 255.0) as u8)
    } else {
        (((1.0 - normalized) * 2.0 * 255.0) as u8, 255)
    };
    egui::Color32::from_rgba_unmultiplied(red, green, 0, alpha)
}

fn ham_site_finder_color(score: f32) -> egui::Color32 {
    // One score contains 360 rays × 63 distance rings. Every ring contributes
    // from -0.1 (no link) through +1.0 (good link), so this absolute scale is
    // stable while results stream in and is shared by loaded and live scores.
    site_finder_heat_color(
        score,
        crate::engine::site_finder::SITE_SCORE_MIN,
        crate::engine::site_finder::SITE_SCORE_MAX,
        255,
    )
}

/// One Site Finder result reduced to what ham-marker coloring needs.
#[derive(Clone, Copy)]
struct HamSiteScorePoint {
    lat: f64,
    lon: f64,
    score: f32,
}

/// All points of one grid resolution, bucketed in a lat/lon grid of cell size `resolution_m` so a
/// nearest-point query only visits nearby buckets.
struct HamSiteScoreTier {
    resolution_m: f64,
    lat_bucket_degrees: f64,
    buckets: std::collections::HashMap<(i32, i32), Vec<HamSiteScorePoint>>,
}

impl HamSiteScoreTier {
    /// Longitude width of a bucket at the given latitude bucket. The cosine is floored at 0.01 so
    /// buckets near the poles stay finite.
    fn longitude_bucket_degrees(&self, latitude_bucket: i32) -> f64 {
        let latitude = (latitude_bucket as f64 + 0.5) * self.lat_bucket_degrees;
        self.resolution_m / (111_320.0 * latitude.to_radians().cos().abs().max(0.01))
    }
}

/// Spatial index from a ham marker's location to the Site Finder score of the loaded cell it
/// falls in, finest resolution first.
pub(crate) struct HamSiteScoreLookup {
    tiers: Vec<HamSiteScoreTier>,
}

impl HamSiteScoreLookup {
    #[cfg(test)]
    pub(crate) fn new(
        results: &(impl crate::site_results::SiteResultSource + ?Sized),
        overlays: &(impl crate::site_results::SiteResultSource + ?Sized),
    ) -> Option<Self> {
        Self::new_cancellable(
            results,
            overlays,
            &crate::analysis::jobs::CancellationToken::new(),
        )
    }

    /// Builds the index from loaded results and overlays, skipping rows with non-finite values.
    /// `None` means cancelled or no usable rows. Intended for a worker thread.
    pub(crate) fn new_cancellable(
        results: &(impl crate::site_results::SiteResultSource + ?Sized),
        overlays: &(impl crate::site_results::SiteResultSource + ?Sized),
        cancel: &crate::analysis::jobs::CancellationToken,
    ) -> Option<Self> {
        let mut tier_points = Vec::<(f64, Vec<HamSiteScorePoint>)>::new();
        for result in results.iter().chain(overlays.iter()) {
            if cancel.is_canceled() {
                return None;
            }
            if !result.resolution_m.is_finite()
                || result.resolution_m <= 0.0
                || !result.lat.is_finite()
                || !result.lon.is_finite()
                || !result.score.is_finite()
            {
                continue;
            }
            let tier = if let Some(tier) = tier_points
                .iter_mut()
                .find(|(resolution, _)| resolution.to_bits() == result.resolution_m.to_bits())
            {
                tier
            } else {
                tier_points.push((result.resolution_m, Vec::new()));
                tier_points.last_mut().unwrap()
            };
            tier.1.push(HamSiteScorePoint {
                lat: result.lat,
                lon: result.lon,
                score: result.score,
            });
        }
        if tier_points.is_empty() {
            return None;
        }
        let mut tiers = tier_points
            .into_iter()
            .map(|(resolution_m, points)| {
                let lat_bucket_degrees = resolution_m / 111_320.0;
                let longitude_bucket_degrees = |latitude_bucket: i32| {
                    let latitude = (latitude_bucket as f64 + 0.5) * lat_bucket_degrees;
                    resolution_m / (111_320.0 * latitude.to_radians().cos().abs().max(0.01))
                };
                let mut buckets =
                    std::collections::HashMap::<(i32, i32), Vec<HamSiteScorePoint>>::new();
                for point in points {
                    if cancel.is_canceled() {
                        return None;
                    }
                    let latitude_bucket = (point.lat / lat_bucket_degrees).floor() as i32;
                    let longitude_bucket =
                        (point.lon / longitude_bucket_degrees(latitude_bucket)).floor() as i32;
                    buckets
                        .entry((longitude_bucket, latitude_bucket))
                        .or_default()
                        .push(point);
                }
                Some(HamSiteScoreTier {
                    resolution_m,
                    lat_bucket_degrees,
                    buckets,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        tiers.sort_by(|left, right| {
            left.resolution_m
                .partial_cmp(&right.resolution_m)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Some(Self { tiers })
    }

    #[cfg(test)]
    pub(crate) fn score(&self, lat: f64, lon: f64) -> Option<f32> {
        self.score_cancellable(lat, lon, &crate::analysis::jobs::CancellationToken::new())
    }

    /// Score of the nearest point within 1.05 cell widths, preferring the finest tier that has
    /// one. Searches +-2 buckets per axis. `None` means cancelled or no loaded cell nearby.
    pub(crate) fn score_cancellable(
        &self,
        lat: f64,
        lon: f64,
        cancel: &crate::analysis::jobs::CancellationToken,
    ) -> Option<f32> {
        for tier in &self.tiers {
            if cancel.is_canceled() {
                return None;
            }
            let latitude_bucket = (lat / tier.lat_bucket_degrees).floor() as i32;
            let mut nearest = None::<(f64, f32)>;
            for dy in -2..=2 {
                let candidate_latitude_bucket = latitude_bucket + dy;
                let longitude_bucket_degrees =
                    tier.longitude_bucket_degrees(candidate_latitude_bucket);
                let longitude_bucket = (lon / longitude_bucket_degrees).floor() as i32;
                for dx in -2..=2 {
                    let Some(points) = tier
                        .buckets
                        .get(&(longitude_bucket + dx, candidate_latitude_bucket))
                    else {
                        continue;
                    };
                    for point in points {
                        if cancel.is_canceled() {
                            return None;
                        }
                        let distance = crate::engine::terrain::haversine_distance_m(
                            lat, lon, point.lat, point.lon,
                        );
                        if distance <= tier.resolution_m * 1.05
                            && nearest.is_none_or(|(best, _)| distance < best)
                        {
                            nearest = Some((distance, point.score));
                        }
                    }
                }
            }
            if let Some((_, score)) = nearest {
                return Some(score);
            }
        }
        None
    }
}

/// Marker color for the active ham color `mode`. Site-finder modes fall back to a neutral gray
/// while no score or link count is known yet; markers merging several locations get a fixed
/// purple in score mode. `cached` supplies scores computed on demand for unloaded locations.
pub(crate) fn ham_marker_color(
    mode: crate::app::amateur_ui::HamColorMode,
    marker: &crate::amateur::HamMarker,
    view: Option<&crate::app::amateur_render::View>,
    cached: &std::collections::HashMap<(u64, u64), crate::engine::site_finder::SiteScoreBreakdown>,
) -> egui::Color32 {
    use crate::app::amateur_ui::HamColorMode;
    let location = (marker.lat.to_bits(), marker.lon.to_bits());
    let pending = egui::Color32::from_rgb(105, 115, 125);
    match mode {
        HamColorMode::LicenseClass => ham_license_class_color(
            &marker.representative_operator_class,
            marker.license_count > 1,
        ),
        HamColorMode::SiteFinderScore if marker.location_count > 1 => {
            egui::Color32::from_rgb(105, 100, 165)
        }
        HamColorMode::SiteFinderScore => view
            .and_then(|view| {
                view.loaded
                    .get(&location)
                    .copied()
                    .or_else(|| cached.get(&location).map(|score| score.score))
            })
            .map(ham_site_finder_color)
            .unwrap_or(pending),
        HamColorMode::LinkCount => {
            view.and_then(|view| view.links.as_ref())
                .map_or(pending, |(counts, min, max)| {
                    site_finder_heat_color(
                        *counts.get(&location).unwrap_or(&0) as f32,
                        *min,
                        *max,
                        255,
                    )
                })
        }
    }
}

/// Color for an FCC operator class letter (T/G/E/A/N/P); grouped markers use one cluster color.
fn ham_license_class_color(operator_class: &str, grouped: bool) -> egui::Color32 {
    if grouped {
        return egui::Color32::from_rgb(105, 100, 165);
    }
    match operator_class.trim().to_ascii_uppercase().as_str() {
        "T" => egui::Color32::from_rgb(45, 145, 225),
        "G" => egui::Color32::from_rgb(50, 180, 95),
        "E" => egui::Color32::from_rgb(145, 85, 215),
        "A" => egui::Color32::from_rgb(230, 145, 55),
        "N" => egui::Color32::from_rgb(125, 135, 145),
        "P" => egui::Color32::from_rgb(35, 185, 195),
        _ => egui::Color32::from_rgb(115, 120, 130),
    }
}

fn ham_operator_class_symbol(operator_class: &str) -> String {
    operator_class
        .trim()
        .chars()
        .next()
        .map(|symbol| symbol.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string())
}

struct SiteFinderVectorRenderInput<'a> {
    clip_rect: egui::Rect,
    projector: &'a walkers::Projector,
    zoom: f64,
    results: &'a std::sync::Arc<crate::site_results::SiteResults>,
    overlays: &'a std::sync::Arc<crate::site_results::SiteResults>,
    opacity: f32,
    blend_mode: crate::map::tiles::OverlayBlendMode,
    revision: u64,
    scan_version: u64,
}

/// Paints the Site Finder results as vector hexes and returns whether it drew anything.
///
/// Geometry is built on a rayon worker from a snapshot of the results and swapped into `cache`
/// when finished; until then the previous cache keeps painting if it is the same view and the
/// results only grew. `false` means the caller should show the raster preview instead (too many
/// hexes on screen, or nothing built yet). Cheap enough for every frame on the UI thread.
fn paint_site_finder_vector_overlay(
    painter: &egui::Painter,
    input: SiteFinderVectorRenderInput<'_>,
    cache: &mut Option<SiteFinderVectorCache>,
    work: &mut SiteFinderVectorWork,
) -> bool {
    let result_count = input.results.len() + input.overlays.len();
    if result_count == 0 {
        return true;
    }

    let clip_rect = input.clip_rect;
    let projector = input.projector;
    let center_geo = projector.unproject(clip_rect.center().to_vec2());
    let key = SiteFinderVectorViewKey {
        revision: input.revision,
        scan_version: input.scan_version,
        result_count,
        center_lon_bits: center_geo.x().to_bits(),
        center_lat_bits: center_geo.y().to_bits(),
        zoom_bits: input.zoom.to_bits(),
        clip_rect_bits: [
            clip_rect.min.x.to_bits(),
            clip_rect.min.y.to_bits(),
            clip_rect.max.x.to_bits(),
            clip_rect.max.y.to_bits(),
        ],
        opacity_bits: input.opacity.to_bits(),
        multiply: input.blend_mode == crate::map::tiles::OverlayBlendMode::Multiply,
    };

    let ready_is_compatible = work
        .ready_snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.is_prefix_of(input.results, input.overlays));
    if let Some(cached) = cache
        .as_ref()
        .filter(|cached| cached.key == key && ready_is_compatible)
    {
        return paint_site_finder_vector_cache(painter, cached);
    }

    if let Some(pending) = work.pending.as_ref()
        && (!pending.key.same_view(key)
            || !pending.snapshot.is_prefix_of(input.results, input.overlays))
    {
        pending
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(pending) = work.pending.as_ref() {
        match pending.receiver.try_recv() {
            Ok(Some(ready)) => {
                if !pending.cancelled.load(std::sync::atomic::Ordering::Relaxed)
                    && ready.key.same_view(key)
                    && pending.snapshot.is_prefix_of(input.results, input.overlays)
                {
                    work.ready_snapshot = Some(pending.snapshot.clone());
                    let previous = cache.replace(ready);
                    rayon::spawn(move || drop(previous));
                } else {
                    rayon::spawn(move || drop(ready));
                }
                work.pending = None;
            }
            Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                work.pending = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }
    if work.pending.is_none()
        && cache.as_ref().is_none_or(|cached| {
            cached.key != key
                || !work
                    .ready_snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.is_prefix_of(input.results, input.overlays))
        })
    {
        let snapshot = SiteFinderResultsSnapshot::get_or_create(
            &mut work.snapshot,
            input.revision,
            input.results,
            input.overlays,
        );
        let results = snapshot.results.clone();
        let overlays = snapshot.overlays.clone();
        let snapshot = snapshot.clone();
        let projector = input.projector.clone();
        let opacity = input.opacity;
        let blend_mode = input.blend_mode;
        let zoom = input.zoom;
        let revision = input.revision;
        let scan_version = input.scan_version;
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let ctx = painter.ctx().clone();
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        rayon::spawn(move || {
            let ready = build_site_finder_vector_overlay(
                SiteFinderVectorRenderInput {
                    clip_rect,
                    projector: &projector,
                    zoom,
                    results: &results,
                    overlays: &overlays,
                    opacity,
                    blend_mode,
                    revision,
                    scan_version,
                },
                key,
                Some(&worker_cancelled),
            );
            let _ = sender.send(ready);
            ctx.request_repaint();
        });
        work.pending = Some(PendingSiteFinderVector {
            key,
            snapshot,
            receiver,
            cancelled,
        });
    }
    // Appended chunks keep completed geometry useful while the next prefix
    // builds. A different view or replaced membership needs fresh geometry.
    cache
        .as_ref()
        .filter(|cached| {
            cached.key.same_view(key)
                && work
                    .ready_snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.is_prefix_of(input.results, input.overlays))
        })
        .is_some_and(|cached| paint_site_finder_vector_cache(painter, cached))
}

/// Draws a finished cache; `false` when it is a raster-LOD placeholder with no geometry.
fn paint_site_finder_vector_cache(painter: &egui::Painter, cache: &SiteFinderVectorCache) -> bool {
    if cache.raster_lod {
        return false;
    }
    if let Some(callback) = &cache.multiply_callback {
        painter.add(egui::Shape::Callback(callback.clone()));
    } else {
        for tier in &cache.tiers {
            if !tier.fill.is_empty() {
                painter.add(egui::Shape::mesh(tier.fill.clone()));
            }
            if !tier.outline.is_empty() {
                painter.add(egui::Shape::mesh(tier.outline.clone()));
            }
        }
    }
    true
}

/// Builds the per-resolution hex fill and outline meshes for the visible part of the results.
/// Runs on a worker. Returns `None` if `cancelled` is set; returns a `raster_lod` cache with no
/// meshes when too many hexes are visible (or too many are sub-pixel) for vector drawing.
fn build_site_finder_vector_overlay(
    input: SiteFinderVectorRenderInput<'_>,
    key: SiteFinderVectorViewKey,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> Option<SiteFinderVectorCache> {
    let SiteFinderVectorRenderInput {
        clip_rect,
        projector,
        results,
        overlays,
        opacity,
        blend_mode,
        ..
    } = input;

    struct Tier<'a> {
        resolution_bits: u64,
        results: Vec<&'a SiteFinderResult>,
    }

    let mut tiers: Vec<Tier<'_>> = Vec::new();
    for (index, result) in results.iter().chain(overlays.iter()).enumerate() {
        if index % 256 == 0
            && cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        {
            return None;
        }
        let resolution_bits = result.resolution_m.to_bits();
        if tiers
            .last()
            .is_none_or(|tier| tier.resolution_bits != resolution_bits)
        {
            tiers.push(Tier {
                resolution_bits,
                results: Vec::new(),
            });
        }
        tiers.last_mut().unwrap().results.push(result);
    }

    let mut min_score = f32::MAX;
    let mut max_score = f32::MIN;
    for result in results.iter().chain(overlays.iter()) {
        min_score = min_score.min(result.score);
        max_score = max_score.max(result.score);
    }
    if max_score <= min_score {
        max_score = min_score + 1.0;
    }

    let fill_alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    let outline_alpha = (opacity.clamp(0.0, 1.0) * 0.42 * 255.0).round() as u8;
    let outline_color = egui::Color32::from_rgba_unmultiplied(25, 25, 25, outline_alpha);
    let expanded_clip = clip_rect.expand(4.0);
    let mut visible_hexes = 0usize;
    let mut visible_subpixel_hexes = 0usize;
    let mut rendered_tiers = Vec::with_capacity(tiers.len());

    // Parent outlines underneath a translucent refined tier can otherwise
    // show through as a second grid. Identify genuinely subdivided parents
    // from the cluster of child centers and omit only those coarse outlines.
    let mut refined_coords_by_tier = Vec::with_capacity(tiers.len());
    for tier_index in 0..tiers.len() {
        let refined = tiers
            .get(tier_index + 1)
            .map_or_else(Default::default, |finer_tier| {
                refined_parents(
                    finer_tier
                        .results
                        .iter()
                        .map(|child| (child.lat, child.lon)),
                    f64::from_bits(tiers[tier_index].resolution_bits),
                )
            });
        refined_coords_by_tier.push(refined);
    }

    for (tier_index, tier) in tiers.into_iter().enumerate() {
        if cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
            return None;
        }
        let mut fill = egui::Mesh::default();
        let mut outline = egui::Mesh::default();
        let resolution_m = f64::from_bits(tier.resolution_bits);
        let occupied: std::collections::HashSet<(i32, i32)> = tier
            .results
            .iter()
            .map(|result| {
                crate::engine::site_finder::latlon_to_hex_global(
                    result.lat,
                    result.lon,
                    resolution_m,
                )
            })
            .collect();

        for (index, result) in tier.results.into_iter().enumerate() {
            if index % 256 == 0
                && cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
            {
                return None;
            }
            let position = Position::new(result.lon, result.lat);
            let center = projector.project(position).to_pos2();
            let radius = resolution_m as f32 * projector.scale_pixel_per_meter(position);
            let cull_radius = radius.max(0.5);
            let bounds = egui::Rect::from_center_size(
                center,
                egui::vec2(cull_radius * 2.0, cull_radius * 2.0),
            );
            if !expanded_clip.intersects(bounds) {
                continue;
            }

            visible_hexes += 1;
            if visible_hexes > MAX_VISIBLE_VECTOR_HEXES {
                return Some(SiteFinderVectorCache {
                    key,
                    tiers: Vec::new(),
                    multiply_callback: None,
                    raster_lod: true,
                });
            }
            if radius < MIN_VECTOR_FILL_RADIUS_PX {
                visible_subpixel_hexes += 1;
                if visible_subpixel_hexes > MAX_VISIBLE_SUBPIXEL_HEXES {
                    return Some(SiteFinderVectorCache {
                        key,
                        tiers: Vec::new(),
                        multiply_callback: None,
                        raster_lod: true,
                    });
                }
                continue;
            }

            // The grid's longitude scale is fixed, so a cell is not a regular
            // hexagon in ground meters away from the reference latitude.
            // Drawing one anyway leaves gaps or overlaps between columns.
            let x_radius =
                radius * crate::engine::site_finder::hex_ground_x_scale(result.lat) as f32;
            let corners = std::array::from_fn(|index| {
                let angle = (30.0 + index as f32 * 60.0).to_radians();
                egui::pos2(
                    center.x + x_radius * angle.cos(),
                    center.y - radius * angle.sin(),
                )
            });
            add_hex_fill(
                &mut fill,
                center,
                &corners,
                site_finder_heat_color(result.score, min_score, max_score, fill_alpha),
            );

            if radius >= MIN_VECTOR_OUTLINE_RADIUS_PX {
                let coord = crate::engine::site_finder::latlon_to_hex_global(
                    result.lat,
                    result.lon,
                    resolution_m,
                );
                if refined_coords_by_tier[tier_index].contains(&coord) {
                    continue;
                }
                for edge_index in 0..6 {
                    let direction = SITE_FINDER_EDGE_NEIGHBORS[edge_index];
                    let neighbor = (coord.0 + direction.0, coord.1 + direction.1);
                    // Lexicographic ownership draws every shared edge once;
                    // missing neighbors still get a complete exterior edge.
                    if owns_site_finder_edge(coord, neighbor, &occupied) {
                        add_line_quad(
                            &mut outline,
                            corners[edge_index],
                            corners[(edge_index + 1) % 6],
                            1.0,
                            outline_color,
                        );
                    }
                }
            }
        }

        rendered_tiers.push(SiteFinderVectorTier {
            fill: std::sync::Arc::new(fill),
            outline: std::sync::Arc::new(outline),
        });
    }

    let multiply_callback = if blend_mode == crate::map::tiles::OverlayBlendMode::Multiply {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        let callback_revision = hasher.finish() as usize;
        let mut meshes = Vec::with_capacity(rendered_tiers.len() * 2);
        for tier in &rendered_tiers {
            if !tier.fill.is_empty() {
                meshes.push(tier.fill.as_ref());
            }
            if !tier.outline.is_empty() {
                meshes.push(tier.outline.as_ref());
            }
        }
        crate::map::blend::vector_callback(
            0x2000_0000_0000_0001,
            callback_revision,
            &meshes,
            clip_rect,
        )
    } else {
        None
    };

    Some(SiteFinderVectorCache {
        key,
        tiers: rendered_tiers,
        multiply_callback,
        raster_lod: false,
    })
}

/// Drives the background raster preview: cancels stale builds, collects a finished one, and
/// starts a new build when the key or results changed. Returns the image only on the frame it
/// completes, so the caller uploads the texture once.
fn poll_site_finder_raster(
    ctx: &egui::Context,
    input: SiteFinderRasterInput<'_>,
    work: &mut SiteFinderRasterWork,
) -> Option<SiteFinderRaster> {
    let key = SiteFinderRasterKey {
        revision: input.revision,
        scan_version: input.scan_version,
        zoom_bits: input.zoom.to_bits(),
        opacity_bits: input.opacity.to_bits(),
        multiply: input.blend_mode == crate::map::tiles::OverlayBlendMode::Multiply,
    };
    if work.ready_key == Some(key)
        && work
            .ready_snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.is_prefix_of(input.results, input.overlays))
    {
        return None;
    }
    if let Some(pending) = work.pending.as_ref()
        && (!pending.key.same_view(key)
            || !pending.snapshot.is_prefix_of(input.results, input.overlays))
    {
        pending
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let mut completed = None;
    if let Some(pending) = work.pending.as_ref() {
        match pending.receiver.try_recv() {
            Ok(Some(ready)) => {
                if !pending.cancelled.load(std::sync::atomic::Ordering::Relaxed)
                    && ready.key.same_view(key)
                    && pending.snapshot.is_prefix_of(input.results, input.overlays)
                {
                    work.ready_snapshot = Some(pending.snapshot.clone());
                    work.ready_key = Some(ready.key);
                    work.ready_has_image = true;
                    completed = Some(ready);
                } else {
                    rayon::spawn(move || drop(ready));
                }
                work.pending = None;
            }
            Ok(None) => {
                if !pending.cancelled.load(std::sync::atomic::Ordering::Relaxed)
                    && pending.key.same_view(key)
                    && pending.snapshot.is_prefix_of(input.results, input.overlays)
                {
                    work.ready_key = Some(pending.key);
                    work.ready_has_image = false;
                    work.ready_snapshot = Some(pending.snapshot.clone());
                }
                work.pending = None;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                work.pending = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }
    if work.pending.is_none()
        && (work.ready_key != Some(key)
            || !work
                .ready_snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.is_prefix_of(input.results, input.overlays)))
    {
        let snapshot = SiteFinderResultsSnapshot::get_or_create(
            &mut work.snapshot,
            input.revision,
            input.results,
            input.overlays,
        );
        let results = snapshot.results.clone();
        let overlays = snapshot.overlays.clone();
        let snapshot = snapshot.clone();
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let repaint = ctx.clone();
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        rayon::spawn(move || {
            let ready = build_site_finder_raster(&results, &overlays, key, &worker_cancelled);
            let _ = sender.send(ready);
            repaint.request_repaint();
        });
        work.pending = Some(PendingSiteFinderRaster {
            key,
            snapshot,
            receiver,
            cancelled,
        });
    }
    completed
}

/// Renders every result as a hex into one Web-Mercator-aligned RGBA image at `key`'s zoom,
/// capped at 2048 px on the long side (scale reduced to fit). Runs on a worker; `None` on
/// cancellation or when no finite results exist. Returns bounds as (min_lat, min_lon, max_lat,
/// max_lon), padded by 5% + 0.01 degrees.
fn build_site_finder_raster(
    results: &(impl crate::site_results::SiteResultSource + ?Sized),
    overlays: &(impl crate::site_results::SiteResultSource + ?Sized),
    key: SiteFinderRasterKey,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<SiteFinderRaster> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut min_lat = f64::MAX;
    let mut max_lat = f64::MIN;
    let mut min_lon = f64::MAX;
    let mut max_lon = f64::MIN;
    let mut min_score = f32::MAX;
    let mut max_score = f32::MIN;
    for (index, result) in results.iter().chain(overlays.iter()).enumerate() {
        if index % 256 == 0 && cancelled.load(Relaxed) {
            return None;
        }
        if !result.lat.is_finite() || !result.lon.is_finite() || !result.score.is_finite() {
            continue;
        }
        min_lat = min_lat.min(result.lat);
        max_lat = max_lat.max(result.lat);
        min_lon = min_lon.min(result.lon);
        max_lon = max_lon.max(result.lon);
        min_score = min_score.min(result.score);
        max_score = max_score.max(result.score);
    }
    if !min_lat.is_finite() || !min_lon.is_finite() {
        return None;
    }
    if max_score <= min_score {
        max_score = min_score + 1.0;
    }
    let pad_lat = (max_lat - min_lat) * 0.05 + 0.01;
    let pad_lon = (max_lon - min_lon) * 0.05 + 0.01;
    min_lat -= pad_lat;
    max_lat += pad_lat;
    min_lon -= pad_lon;
    max_lon += pad_lon;

    let zoom = f32::from_bits(key.zoom_bits);
    let world_size = 256.0 * 2.0_f64.powf(zoom as f64);
    let lon_to_x = |lon: f64| ((lon + 180.0) / 360.0) * world_size;
    let lat_to_y = |lat: f64| {
        let lat_rad = lat.to_radians();
        (1.0 - (lat_rad.tan() + (1.0 / lat_rad.cos())).ln() / std::f64::consts::PI) / 2.0
            * world_size
    };
    let x_min = lon_to_x(min_lon);
    let x_max = lon_to_x(max_lon);
    let y_max = lat_to_y(min_lat);
    let y_min = lat_to_y(max_lat);
    let pixel_width = (x_max - x_min).abs().ceil() as usize;
    let pixel_height = (y_max - y_min).abs().ceil() as usize;
    let max_dim = 2048;
    let scale = if pixel_width > max_dim || pixel_height > max_dim {
        max_dim as f64 / pixel_width.max(pixel_height) as f64
    } else {
        1.0
    };
    let width = (pixel_width as f64 * scale).ceil() as usize;
    let height = (pixel_height as f64 * scale).ceil() as usize;
    if width == 0 || height == 0 {
        return None;
    }
    let mut pixels = vec![0u8; width * height * 4];
    let mut owners = vec![0u32; width * height];
    for (index, result) in results.iter().chain(overlays.iter()).enumerate() {
        if index % 64 == 0 && cancelled.load(Relaxed) {
            return None;
        }
        if !result.lat.is_finite()
            || !result.lon.is_finite()
            || !result.score.is_finite()
            || !result.resolution_m.is_finite()
            || result.resolution_m <= 0.0
        {
            continue;
        }
        let owner = u32::try_from(index + 1).unwrap_or(u32::MAX);
        let px_center = ((lon_to_x(result.lon) - x_min) * scale).round() as isize;
        let py_center = ((lat_to_y(result.lat) - y_min) * scale).round() as isize;
        // 156543.03392 m/px is the Web Mercator resolution at zoom 0 on the equator (256 px tiles).
        let meters_per_pixel =
            156543.03392 * result.lat.to_radians().cos() / (2.0_f64.powf(zoom as f64) * scale);
        let hex_radius = (result.resolution_m / meters_per_pixel) as f32;
        if !hex_radius.is_finite() || hex_radius <= 0.0 {
            continue;
        }
        let radius = ((hex_radius + 0.5).ceil() as isize).min(max_dim as isize);
        let outline_owner = if hex_radius >= crate::app::site_export::MIN_SITE_HEX_GRID_RADIUS_PX {
            owner
        } else {
            0
        };
        // Same ramp as `site_finder_heat_color`, inlined for the per-pixel loop.
        let normalized = ((result.score - min_score) / (max_score - min_score)).clamp(0.0, 1.0);
        let (color_r, color_g) = if normalized < 0.5 {
            (255, (normalized * 2.0 * 255.0) as u8)
        } else {
            (((1.0 - normalized) * 2.0 * 255.0) as u8, 255)
        };
        for dy in -radius..=radius {
            if dy % 64 == 0 && cancelled.load(Relaxed) {
                return None;
            }
            for dx in -radius..=radius {
                let px = px_center + dx;
                let py = py_center + dy;
                if px < 0 || px >= width as isize || py < 0 || py >= height as isize {
                    continue;
                }
                if let Some((r, g, b)) = crate::app::site_export::site_hex_pixel_color(
                    dx as f32,
                    dy as f32,
                    hex_radius,
                    (color_r, color_g, 0),
                ) {
                    let offset = py as usize * width + px as usize;
                    pixels[offset * 4..offset * 4 + 4].copy_from_slice(&[r, g, b, 255]);
                    owners[offset] = outline_owner;
                }
            }
        }
    }
    if cancelled.load(Relaxed) {
        return None;
    }
    crate::app::site_export::apply_single_hex_outlines_rgba(
        &mut pixels,
        &owners,
        width,
        height,
        0.76,
    );
    // Multiply blending uses its own copy whose opacity is baked into alpha.
    let mut multiply_pixels = pixels.clone();
    let alpha = (f32::from_bits(key.opacity_bits).clamp(0.0, 1.0) * 255.0).round() as u8;
    for pixel in multiply_pixels.as_chunks_mut::<4>().0 {
        if pixel[3] != 0 {
            pixel[3] = alpha;
        }
    }
    let image = egui::ColorImage::from_rgba_premultiplied([width, height], &pixels);
    Some(SiteFinderRaster {
        key,
        bounds: (min_lat, min_lon, max_lat, max_lon),
        size: [width as u32, height as u32],
        image,
        multiply_pixels: multiply_pixels.into(),
    })
}

/// Checks whether a given 2D screen coordinate is inside a polygon using ray casting.
pub(crate) fn is_point_in_polygon(point: egui::Pos2, polygon: &[egui::Pos2]) -> bool {
    if polygon.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = polygon.len() - 1;
    for i in 0..polygon.len() {
        if (polygon[i].y > point.y) != (polygon[j].y > point.y)
            && point.x
                < (polygon[j].x - polygon[i].x) * (point.y - polygon[i].y)
                    / (polygon[j].y - polygon[i].y)
                    + polygon[i].x
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Screen-space geometry of a drawn directional link: the offset arrow shaft and its whisker tick.
/// Shared by drawing and hit-testing so clicks/hovers line up with what's actually on screen.
pub(crate) struct DirectionalLinkGeometry {
    pub(crate) start: egui::Pos2,
    pub(crate) end: egui::Pos2,
    pub(crate) whisker_start: egui::Pos2,
    pub(crate) whisker_end: egui::Pos2,
    /// Second barb, present only when the whisker has been pulled off the shaft (see
    /// `whisker_edge_px`). Alongside `whisker_start`->`whisker_end` it turns the lone tick into a
    /// self-contained single-barbed arrow, since floating free of the shaft it would otherwise
    /// read as a stray diagonal mark rather than a direction indicator.
    pub(crate) whisker_barb_end: Option<egui::Pos2>,
}

/// Computes the on-screen geometry for a directional arrow representing a network link between
/// two nodes. An offset is applied so that bidirectional links (A->B and B->A) do not overlap
/// each other on the map.
///
/// `whisker_edge_px`, when set, pulls the direction whisker out to that perpendicular distance
/// from the link's centerline (on the same side as the arrow's own offset) instead of leaving it
/// on the line itself. This is used while the link's evaluation overlay is displayed so the
/// whisker sits at the overlay's outer edge rather than being hidden underneath it.
///
/// `p1`/`p2` are node centers in screen px and `r1`/`r2` their marker radii; the shaft starts and
/// ends just outside the markers. `None` when the nodes are under 10 px apart or the markers
/// leave no room for a shaft.
pub(crate) fn directional_link_geometry(
    p1: egui::Pos2,
    p2: egui::Pos2,
    r1: f32,
    r2: f32,
    clip_rect: egui::Rect,
    whisker_edge_px: Option<f32>,
) -> Option<DirectionalLinkGeometry> {
    let vec = p2 - p1;
    let length = vec.length();
    if length < 10.0 {
        return None;
    }

    let dir = vec / length;
    let perp = egui::vec2(-dir.y, dir.x);
    let offset = perp * 3.0; // Offset by 3 pixels so A->B and B->A don't overlap

    // Exact Pythagorean offset to start/end on node borders, adjusted with a margin so they don't touch
    let margin = 4.0;
    let t_start = (r1 * r1 - 9.0).sqrt() + margin;
    let t_end = length - (r2 * r2 - 9.0).sqrt() - margin;

    if t_start >= t_end {
        return None;
    }

    let start = p1 + offset + dir * t_start;
    let end = p1 + offset + dir * t_end;

    let rot = egui::emath::Rot2::from_angle(std::f32::consts::TAU / 12.0);
    let tip_length = 12.0_f32.min(length / 3.0);

    // Center the whisker on the visible part of the shaft, so it stays on screen when an end
    // is clipped by the viewport.
    let mid = if let Some((s1, s2)) = clip_line_to_rect(start, end, clip_rect) {
        s1 + (s2 - s1) * 0.5
    } else {
        start + (end - start) * 0.5
    };

    let (whisker_start, whisker_end, whisker_barb_end) = if let Some(edge_px) = whisker_edge_px {
        // Recover the point on the (unoffset) centerline and re-project it out to the overlay's edge.
        let anchor = (mid - offset) + perp * edge_px;
        // Build a small self-contained arrow (shaft + single barb) since, floating free of the
        // link's shaft, a lone angled tick no longer reads as a direction indicator on its own.
        let half_shaft = tip_length * 0.5;
        let tip = anchor + dir * half_shaft;
        let tail = anchor - dir * half_shaft;
        let barb_end = tip - (rot.inverse() * dir) * tip_length;
        (tail, tip, Some(barb_end))
    } else {
        (mid, mid - (rot.inverse() * dir) * tip_length, None)
    };

    Some(DirectionalLinkGeometry {
        start,
        end,
        whisker_start,
        whisker_end,
        whisker_barb_end,
    })
}

/// Paints previously-computed directional link geometry (arrow shaft + whisker) with the given stroke.
fn paint_directional_link_geometry(
    painter: &egui::Painter,
    geom: &DirectionalLinkGeometry,
    stroke: egui::Stroke,
) {
    painter.line_segment([geom.start, geom.end], stroke);
    painter.line_segment([geom.whisker_start, geom.whisker_end], stroke);
    if let Some(barb_end) = geom.whisker_barb_end {
        painter.line_segment([geom.whisker_end, barb_end], stroke);
    }
}

/// How a network link is drawn relative to its unselected baseline, given the node selection.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LinkSelectionEmphasis {
    /// Multiplier on the link's stroke width. Constant across zoom, like the base width.
    width_scale: f32,
    /// Multiplier applied to the link color's existing alpha, so links that are already
    /// translucent only ever get dimmer, never brighter.
    alpha_scale: f32,
}

impl LinkSelectionEmphasis {
    const NEUTRAL: Self = Self {
        width_scale: 1.0,
        alpha_scale: 1.0,
    };
}

/// Decides a link's emphasis from the current node selection. A link touching *any* selected node
/// is drawn bold in its normal view-mode color; every other link fades. With nothing selected all
/// links render exactly as they did before any selection existed.
fn link_selection_emphasis(
    selected_nodes: &std::collections::HashSet<crate::graph::models::NodeId>,
    source_id: crate::graph::models::NodeId,
    target_id: crate::graph::models::NodeId,
) -> LinkSelectionEmphasis {
    if selected_nodes.is_empty() {
        LinkSelectionEmphasis::NEUTRAL
    } else if selected_nodes.contains(&source_id) || selected_nodes.contains(&target_id) {
        LinkSelectionEmphasis {
            width_scale: LINK_SELECTED_WIDTH_SCALE,
            alpha_scale: 1.0,
        }
    } else {
        LinkSelectionEmphasis {
            width_scale: 1.0,
            alpha_scale: LINK_UNRELATED_ALPHA_SCALE,
        }
    }
}

/// Scales a color's opacity multiplicatively. `egui::Color32` is premultiplied, so this dims the
/// color toward fully transparent rather than overriding whatever alpha it already had.
fn fade_color(color: egui::Color32, alpha_scale: f32) -> egui::Color32 {
    if alpha_scale >= 1.0 {
        color
    } else {
        color.linear_multiply(alpha_scale.max(0.0))
    }
}

/// The pair a provisional link should span, if the current selection calls for
/// one.
///
/// Exactly two selectable nodes with no computed link between them would
/// otherwise show nothing at all, leaving no way to see how far the pair is
/// from connecting. A pair the link calculation already accepted has a real
/// link and never gets a provisional one. The result is ordered by id so the
/// same two nodes always yield the same direction, and is `None` the instant
/// the selection is anything other than exactly these two — which is what makes
/// the provisional link disappear.
///
/// Dragging suppresses it: the samples cost a full propagation sweep and the endpoints
/// move every frame.
fn preview_link_pair(
    mesh: &crate::graph::routing::MeshNetwork,
    selected_nodes: &std::collections::HashSet<crate::graph::models::NodeId>,
    dragging: bool,
) -> Option<(crate::graph::models::NodeId, crate::graph::models::NodeId)> {
    if selected_nodes.len() != 2 || dragging {
        return None;
    }

    let mut ids: Vec<&crate::graph::models::NodeId> = selected_nodes.iter().collect();
    ids.sort();
    let (source_id, target_id) = (*ids[0], *ids[1]);

    let linkable = [&source_id, &target_id].iter().all(|id| {
        mesh.get_node(**id).is_some_and(|node| {
            node.enabled && !node.hidden && node.node_type != crate::graph::models::NodeType::Marker
        })
    });
    let already_linked = mesh.links().any(|link| {
        (link.source_id == source_id && link.target_id == target_id)
            || (link.source_id == target_id && link.target_id == source_id)
    });

    (linkable && !already_linked).then_some((source_id, target_id))
}

/// Screen-space length of one lit run of the provisional link's dashes.
const PREVIEW_LINK_DASH_PX: f32 = 9.0;
/// Screen-space gap between those dashes.
const PREVIEW_LINK_GAP_PX: f32 = 6.0;
/// Stroke width of the provisional link. Wider than a real link so it reads as
/// a deliberate annotation, but dashed so it can never be mistaken for one.
const PREVIEW_LINK_STROKE_WIDTH: f32 = 3.0;

/// Paints a polyline as dashes while letting every segment keep its own color.
///
/// `egui::Shape::dashed_line` applies a single stroke to the whole line, which
/// would throw away the per-sample fade margin coloring, so the dash phase is
/// walked here instead: each segment is clipped to whatever part of it falls
/// inside a lit run.
fn paint_dashed_polyline(
    painter: &egui::Painter,
    points: &[(egui::Pos2, egui::Color32)],
    width: f32,
) {
    let period = PREVIEW_LINK_DASH_PX + PREVIEW_LINK_GAP_PX;
    // Floor on every advance so a degenerate span cannot stall the walk.
    let min_step = 0.01_f32;
    let mut travelled = 0.0_f32;

    for window in points.windows(2) {
        let (start, color) = window[0];
        let end = window[1].0;
        let length = (end - start).length();
        if length <= min_step {
            continue;
        }
        let direction = (end - start) / length;

        let mut cursor = 0.0_f32;
        while cursor < length {
            let phase = (travelled + cursor).rem_euclid(period);
            if phase < PREVIEW_LINK_DASH_PX {
                let lit = (PREVIEW_LINK_DASH_PX - phase).min(length - cursor);
                painter.line_segment(
                    [
                        start + direction * cursor,
                        start + direction * (cursor + lit),
                    ],
                    egui::Stroke::new(width, color),
                );
                cursor += lit.max(min_step);
            } else {
                cursor += (period - phase).max(min_step);
            }
        }
        travelled += length;
    }
}

/// Shortest distance from a point to a line segment.
fn distance_point_to_segment(point: egui::Pos2, a: egui::Pos2, b: egui::Pos2) -> f32 {
    let v = b - a;
    let w = point - a;
    let c1 = w.dot(v);
    let c2 = v.dot(v);
    if c1 <= 0.0 {
        w.length()
    } else if c2 <= c1 {
        (point - b).length()
    } else {
        let proj = a + v * (c1 / c2);
        (point - proj).length()
    }
}

impl RidgeCastApp {
    /// Draws the whole map and handles its pointer interaction, once per frame on the UI thread.
    ///
    /// Layers paint bottom-up: basemap, terrain / land cover / DSM tiles, vector layers, coverage,
    /// Site Finder, ham licenses, links, nodes, range rings, ruler and lasso. Expensive layers come
    /// from caches or background jobs. Inside the map closure the app is borrowed field by field,
    /// so user actions are only recorded as `*_request` locals and applied after the closure.
    pub fn show_map_panel(&mut self, ui: &mut egui::Ui) {
        let node_access = super::windows::NodeMenuAccess {
            edit_nodes: self.can_edit_shared_nodes(),
            edit_catalog: self.can_edit_shared_catalog(),
        };
        super::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::MapViewport),
            || {
                if let Some((source_id, target_id, _)) = self.evaluate_link {
                    self.request_link_profile(source_id, target_id);
                }
                if self
                    .link_profile_job
                    .as_ref()
                    .is_some_and(|job| !job.is_finished())
                {
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(50));
                }
                let mut recalc_after_drag: Option<(crate::graph::models::NodeId, f64, f64)> = None;
                let mut trigger_preview: bool = false;
                // Set only by a node drag that has left the cell its visible coverage was
                // computed on; unlike `trigger_preview` it never comes from a link preview.
                let mut trigger_coverage_preview: bool = false;
                let mut add_node_request: Option<Position> = None;
                let mut duplicate_node_request: Option<(NodeProfile, Position)> = None;
                // Node context-menu requests carry every targeted node, so a single
                // click and a bulk action take the same path through the handlers.
                let mut remove_nodes_request: Option<Vec<crate::graph::models::NodeId>> = None;
                let mut evaluate_link_request: Option<(
                    crate::graph::models::NodeId,
                    crate::graph::models::NodeId,
                )> = None;
                let mut edit_nodes_request: Option<Vec<crate::graph::models::NodeId>> = None;
                let mut node_menu_request: Option<crate::app::ui::windows::NodeMenuRequest> = None;
                let mut set_hidden_request: Option<(Vec<crate::graph::models::NodeId>, bool)> =
                    None;
                let mut set_enabled_request: Option<(Vec<crate::graph::models::NodeId>, bool)> =
                    None;
                let mut show_neighbors_request: Option<crate::graph::models::NodeId> = None;
                let mut clear_neighbor_filter_request = false;
                let mut best_paths_request = false;
                let mut repeater_path_request = false;
                let mut packet_pick_origin_request: Option<(f64, f64)> = None;
                let mut packet_pick_origin_node_request: Option<crate::graph::models::NodeId> =
                    None;
                let mut packet_pick_target_request: Option<(f64, f64)> = None;
                let mut packet_pick_target_node_request: Option<crate::graph::models::NodeId> =
                    None;
                let mut packet_draw_circle_state_request: Option<
                    crate::app::packet_delivery::PacketMapInteraction,
                > = None;
                let mut packet_draw_circle_finish_request: Option<(f64, f64, f64)> = None;
                let mut packet_center_circle_request: Option<(f64, f64)> = None;
                let mut packet_cancel_interaction_request = false;
                let mut add_marker_request: Option<Position> = None;
                let mut ruler_start_request: Option<Position> = None;
                let mut ruler_add_request: Option<Position> = None;
                let mut ruler_clear_request = false;
                let mut ruler_profile_refresh = false;

                let mut amateur_marker_request: Option<(crate::amateur::HamMarker, f64)> = None;
                let mut amateur_license_click: Option<(crate::amateur::HamLicense, bool)> = None;
                let mut amateur_lasso_request: Option<(Vec<(f64, f64)>, bool)> = None;
                let mut clear_amateur_selection = false;
                let mut refresh_selected_site = false;
                let advanced = super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                let missing_terrain_help = super::coverage_terrain::missing_cell_help(
                    self.surface_level(crate::app::UiSurface::MenuBar),
                );
                let show_amateur_overlay = self.effective_show_amateur_overlay();
                let effective_icon_view = self.effective_node_icon_view();
                let effective_link_view_mode = self.effective_link_view_mode();
                let effective_view_mode = self.effective_view_mode();
                let effective_merge_mode = self.effective_coverage_merge_mode();
                let show_independent_paths = self.effective_show_independent_paths();
                let show_site_finder = self.effective_show_site_finder_overlay();
                let show_vectors = self.effective_show_vector_overlays();
                let show_land_cover = self.effective_show_land_cover_overlay();
                let show_dsm = self.effective_show_dsm_overlay()
                    && self.propagation_settings.model
                        == crate::engine::propagation::PropagationModel::ItmLongleyRice
                    && self.propagation_settings.itm_dsm.enabled();
                let mut amateur_map_zoom = self.map_manager.memory.zoom();
                let amateur_color_mode = self.amateur.color_mode;
                let amateur_markers = self.amateur.render_markers();
                let amateur_candidate_links = self.amateur.render_links();
                let amateur_view = self.amateur.render_view.update(
                    crate::app::amateur_render::ViewInputs {
                        active: show_amateur_overlay,
                        mode: amateur_color_mode,
                        markers: &amateur_markers,
                        links: &amateur_candidate_links,
                        base: &self.site_finder_results,
                        overlays: &self.site_finder_overlay_results,
                        loaded_revision: self.site_finder_render_revision,
                        complete: self.site_finder_progress >= 1.0,
                        query_revision: self.amateur.query_revision(),
                    },
                    ui.ctx(),
                );
                self.maybe_start_visible_ham_site_scores(amateur_view.clone(), ui.ctx().clone());
                let effective_palette =
                    EffectivePalette::resolve(effective_icon_view, effective_merge_mode);
                if effective_palette == EffectivePalette::SiteFinder {
                    self.maybe_start_missing_node_site_scores(ui.ctx().clone());
                }
                let connectivity_scores = self.connectivity_scores(
                    effective_link_view_mode == LinkViewMode::ConnectivityPotential,
                );
                // Main drawing area containing the geographic map.
                egui::CentralPanel::default().show(ui, |ui| {
            let basemap_credit = match self.map_manager.base_map {
                crate::map::tiles::BaseMap::None => None,
                crate::map::tiles::BaseMap::Road => {
                    Some(walkers::Tiles::attribution(&self.map_manager.road_tiles))
                }
                crate::map::tiles::BaseMap::Topographic => {
                    Some(walkers::Tiles::attribution(&self.map_manager.topographic_tiles))
                }
                crate::map::tiles::BaseMap::Satellite => {
                    Some(walkers::Tiles::attribution(&self.map_manager.satellite_tiles))
                }
            };
            // Captured before the map fills the panel, so the mode header can
            // be centered over the viewport rather than the whole window.
            let viewport = ui.available_rect_before_wrap();
            if viewport.width() > 10.0 && viewport.height() > 10.0 {
                self.map_viewport_size = Some(viewport.size());
            }
            let empty_scores = std::collections::HashMap::new();
            let amateur_loaded_site_scores = amateur_view.as_ref().map_or(&empty_scores, |(_, view)| &view.loaded);
            let amateur_cached_site_scores = &self.amateur.site_score_cache;
            let amateur_failed_site_scores = self.amateur.failed_site_scores();
            let amateur_selected: std::collections::HashSet<i64> = if show_amateur_overlay {
                self.amateur.selected.keys().copied().collect()
            } else {
                std::collections::HashSet::new()
            };
            let amateur_selected_locations: Vec<(f64, f64)> = if show_amateur_overlay {
                self.amateur
                    .selected
                    .values()
                    .map(|license| (license.lat, license.lon))
                    .collect()
            } else {
                Vec::new()
            };
            let show_amateur_callsigns = show_amateur_overlay && self.amateur.show_callsigns;
            let repeater_path_preview = if advanced {
                self.repeater_path.plan.as_ref().map(|plan| plan.points.clone())
            } else {
                None
            };
            // Routes for the independent-paths overlay, once its worker has them. Taken
            // before the field borrows below, which hold the network mutably.
            let independent_paths = if advanced {
                self.independent_paths.frame(
                    &self.mesh,
                    &self.network_document,
                    show_independent_paths,
                    &self.selected_node_recency,
                    &self.selected_nodes,
                    ui.ctx(),
                )
            } else {
                None
            };
            let packet_context = self.packet_delivery_context();
            let (active_overlay, coverage_cells) = self.coverage_map_layer();
            let coverage_cells = &coverage_cells.clone();
            let packet_route = self.packet_delivery.displayed_route(packet_context);
            let packet_delivery_last_result = self.packet_delivery.current_result(packet_context).cloned();
            // Real-time coverage preview while a node is dragged (see `drag_preview`).
            let drag_cell_m = self.drag_preview_cell_m();
            let drag_has_visible_coverage =
                self.coverage_cache_complete && !self.coverage_cache.is_empty();
            let refinement_blocker = advanced.then(|| self.site_finder_refinement_blocker()).flatten();
            let route_graph_blocker = self.analysis_link_graph_blocker();
            let mesh = &mut self.mesh;
            let map_manager = &mut self.map_manager;
            let terrain_manager = &self.terrain_manager;
            let terrain_queries = &mut self.map_terrain_queries;
            terrain_queries.bind(terrain_manager);
            let selected_nodes = &mut self.selected_nodes;
            let evaluate_link = &mut self.evaluate_link;
            let editing_node = &mut self.editing_node;

            let view_mode = &effective_view_mode;
            let node_work = &self.node_work;
            let centrality_cache = &self.centrality_cache;
            let hovered_link = &mut self.hovered_link;
            let selected_link = &mut self.selected_link;
            let selected_link_eval = &mut self.selected_link_eval;
            let ruler_points = &mut self.ruler_points;
            let ruler_anchor_press = &mut self.ruler_anchor_press;
            let dragging_node = &mut self.dragging_node;
            let lasso_points = &mut self.lasso_points;
            let packet_overlay_active = active_overlay == crate::app::coverage_workspace::ActiveCoverageOverlay::PacketDelivery;
            let coverage_source = if self.height_study.show_impact {
                crate::app::coverage_hover::Source::Impact
            } else if packet_overlay_active {
                crate::app::coverage_hover::Source::PacketDelivery
            } else if self.processed_coverage_cache.is_some() {
                crate::app::coverage_hover::Source::Processed
            } else {
                crate::app::coverage_hover::Source::Raw
            };
            let coverage_hover = &mut self.coverage_hover;
            let coverage_cache = coverage_cells.as_ref();
            let previous_coverage_cache: &[crate::app::HexCell] =
                if self.height_study.show_impact || packet_overlay_active {
                    &[]
                } else {
                    &self.previous_coverage_cache
                };
            let previous_coverage_mesh_cache = &mut self.previous_coverage_mesh_cache;
            let srtm_options = self.srtm_options.clone();
            let land_cover_manager = &self.land_cover_manager;
            let terrain_opacity = if self.show_srtm_options && terrain_manager.has_elevation_sources() {
                self.terrain_opacity
            } else {
                0.0
            };
            let terrain_blend_mode = self.terrain_blend_mode;
            let land_cover_opacity = self.land_cover_opacity;
            let land_cover_blend_mode = self.land_cover_blend_mode;
            let show_srtm = self.show_srtm_options;
            let dsm_opacity = self.dsm_overlay_opacity;
            let dsm_blend_mode = self.dsm_blend_mode;
            let dsm_draw_mode = self.dsm_draw_mode;
            let dsm_source_settings = &self.propagation_settings;
            let vector_overlays = &self.vector_overlays;
            let vector_render = &mut self.vector_render;

            // Tile Manager mode draws every tile itself, more boldly and with

            // labels, so the quieter status overlay would only double the ink.
            let tile_manager_active = self.tile_manager.active;
            let show_terrain_status = self.show_terrain_status_overlay && !tile_manager_active;
            let packet_delivery_interaction = self.packet_delivery.map_interaction;
            let packet_origin_coords = self.packet_delivery.display_origin_coords(mesh);
            let packet_target_coords = self.packet_delivery.display_target_coords(mesh);
            let packet_circle_coords = self.packet_delivery.display_circle();
            let packet_delivery_active = self.packet_delivery.open;
            let packet_network_result = packet_delivery_last_result.as_deref().filter(|result| {
                result.config.scope == PacketDeliveryScope::NetworkWide
            });
            let packet_circle_default_radius = self.packet_delivery.circle_radius_m;
            let coverage_mesh_cache = if packet_overlay_active {
                &mut self.packet_delivery.overlay_mesh
            } else {
                &mut self.coverage_mesh_cache
            };
            let coverage_use_patterns = self.coverage_use_patterns;
            if !show_srtm
                && let Some(srtm) = map_manager.srtm_tiles.as_mut()
            {
                srtm.set_visible_tiles(std::collections::HashSet::new());
            }
            if !show_land_cover
                && let Some(land_cover) = map_manager.land_cover_tiles.as_mut()
            {
                land_cover.set_visible_tiles(std::collections::HashSet::new());
            }
            if !show_dsm
                && let Some(dsm) = map_manager.dsm_tiles.as_mut()
            {
                dsm.set_visible_tiles(std::collections::HashSet::new());
            }
            let srtm_tiles = &mut map_manager.srtm_tiles;
            let land_cover_tiles = &mut map_manager.land_cover_tiles;
            let dsm_tiles = &mut map_manager.dsm_tiles;
            let site_finder_hover_index = &mut self.site_finder_hover_index;
            let site_finder_results_revision = self.site_finder_results_revision;
            let site_finder_results = &self.site_finder_results;
            let site_finder_overlays = &self.site_finder_overlay_results;
            let site_finder_vector_cache = &mut self.site_finder_vector_cache;
            let site_finder_vector_work = &mut self.site_finder_vector_work;
            let site_finder_raster_work = &mut self.site_finder_raster_work;
            let site_finder_render_revision = self.site_finder_render_revision;
            let site_finder_scan_version = self.site_finder_version;
            let site_finder_resolution_preview = self.show_site_finder_window
                && self.site_finder_show_resolution_preview;
            let site_finder_resolution_m = self.site_finder_resolution_m;
            let no_base_map = map_manager.base_map == crate::map::tiles::BaseMap::None;
            let (base_drawn, base_prev_zoom) = match map_manager.base_map {
                crate::map::tiles::BaseMap::None => (None, None),
                crate::map::tiles::BaseMap::Road => (
                    Some(map_manager.road_tiles.drawn_handle()),
                    map_manager.road_tiles.previous_zoom(),
                ),
                crate::map::tiles::BaseMap::Topographic => (
                    Some(map_manager.topographic_tiles.drawn_handle()),
                    map_manager.topographic_tiles.previous_zoom(),
                ),
                crate::map::tiles::BaseMap::Satellite => (
                    Some(map_manager.satellite_tiles.drawn_handle()),
                    map_manager.satellite_tiles.previous_zoom(),
                ),
            };
            let base_tiles = match map_manager.base_map {
                crate::map::tiles::BaseMap::None => None,
                crate::map::tiles::BaseMap::Road => {
                    Some(&mut map_manager.road_tiles as &mut dyn walkers::Tiles)
                }
                crate::map::tiles::BaseMap::Topographic => {
                    Some(&mut map_manager.topographic_tiles as &mut dyn walkers::Tiles)
                }
                crate::map::tiles::BaseMap::Satellite => {
                    Some(&mut map_manager.satellite_tiles as &mut dyn walkers::Tiles)
                }
            };

            let map_home = crate::app::default_map_center();
            // Assign a press to the ruler before Walkers responds to the drag.
            if !tile_manager_active
                && ruler_anchor_press.is_none()
                && packet_delivery_interaction == crate::app::packet_delivery::PacketMapInteraction::None
            {
                *ruler_anchor_press = ruler::capture_anchor(ui, viewport, &map_manager.memory, map_home, ruler_points);
            }

            // Initialize the selected background layer using the `walkers` crate.
            let map = Map::new(
                base_tiles,
                &mut map_manager.memory,
                map_home,
            )
            .zoom_with_ctrl(false)
            .zoom_speed(ui.input(map_zoom_speed))
            .drag_pan_buttons(if ruler_anchor_press.is_some()
                || dragging_node.is_some()
                || lasso_points.is_some()
                || ui.input(|i| i.modifiers.shift || i.modifiers.ctrl)
                || matches!(
                    packet_delivery_interaction,
                    crate::app::packet_delivery::PacketMapInteraction::DrawTargetCircle { .. }
                )
            {
                egui::DragPanButtons::empty()
            } else {
                egui::DragPanButtons::PRIMARY
            });

            let mut new_visible_bounds = None;
            let mut trigger_subdivide_scan = None;
            let mut keyboard_pan = None;
            let mut keyboard_zoom = 0;

            // The map rendering closure. `projector` is used to convert between geographic lat/lon and screen pixels.
            let _response = map.show(ui, |ui, response, projector, memory| {
                // The context menu is drawn after the hover cards. Check both the opening
                // click and the remembered menu state before painting above it.
                response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Other, ui.is_enabled(), "Network map. Arrow keys pan. Plus and minus zoom. Enter opens actions at the center."));
                if response.clicked_by(egui::PointerButton::Primary)
                    && response.interact_pointer_pos().is_some()
                {
                    response.request_focus();
                }
                let map_focused = response.has_focus();
                if map_focused {
                    ui.memory_mut(|memory| {
                        memory.set_focus_lock_filter(response.id, egui::EventFilter {
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            ..Default::default()
                        });
                    });
                }
                let packet_picker_active = packet_delivery_interaction != crate::app::packet_delivery::PacketMapInteraction::None;
                let keyboard_navigation = map_focused && !ui.ctx().any_popup_open();
                let keyboard_menu = keyboard_navigation && !tile_manager_active && !packet_picker_active
                    && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                let context_menu_requested = !tile_manager_active && (response.secondary_clicked() || keyboard_menu);
                let show_map_tooltips = !tile_manager_active && !context_menu_requested
                    && !response.context_menu_opened()
                    && !ui.ctx().any_popup_open();
                let mut hovered_result = None;
                let mut site_hover = crate::app::site_hover::Hover::Ready(None);
                if no_base_map {
                    ui.painter()
                        .rect_filled(response.rect, 0.0, egui::Color32::WHITE);
                } else if let (Some(drawn_cache), Some(prev_zoom)) =
                    (base_drawn.as_ref(), base_prev_zoom)
                {
                    let zoom = memory.zoom().round() as u8;
                    if zoom < prev_zoom {
                        let nw = projector.unproject(response.rect.min.to_vec2());
                        let se = projector.unproject(response.rect.max.to_vec2());
                        let nw_tile = crate::map::tiles::lat_lon_to_tile(nw.x(), nw.y(), zoom);
                        let se_tile = crate::map::tiles::lat_lon_to_tile(se.x(), se.y(), zoom);
                        let min_x = nw_tile.0.min(se_tile.0);
                        let max_x = nw_tile.0.max(se_tile.0);
                        let min_y = nw_tile.1.min(se_tile.1);
                        let max_y = nw_tile.1.max(se_tile.1);
                        if max_x.saturating_sub(min_x) <= 20 && max_y.saturating_sub(min_y) <= 20 {
                            for x in min_x..=max_x {
                                for y in min_y..=max_y {
                                    let tid = walkers::TileId { x, y, zoom };
                                    let has_exact = drawn_cache
                                        .lock()
                                        .map(|c| c.contains(&tid))
                                        .unwrap_or(false);
                                    if !has_exact {
                                        let (lon_nw, lat_nw) =
                                            crate::map::tiles::tile_to_lat_lon(x, y, zoom);
                                        let (lon_se, lat_se) =
                                            crate::map::tiles::tile_to_lat_lon(x + 1, y + 1, zoom);
                                        let p_nw = projector.project(Position::new(lon_nw, lat_nw));
                                        let p_se = projector.project(Position::new(lon_se, lat_se));
                                        let rect = egui::Rect::from_min_max(
                                            p_nw.to_pos2(),
                                            p_se.to_pos2(),
                                        );
                                        crate::map::tiles::render_retained_fallback(
                                            ui,
                                            tid,
                                            prev_zoom,
                                            rect,
                                            crate::map::tiles::OverlayBlendMode::Normal,
                                            |id| drawn_cache.lock().ok()?.peek(id).cloned(),
                                            |_, _, _| None,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                // --- SRTM Terrain Overlay ---
                // The tile loops below (also used for land cover and DSM) draw nothing when the
                // viewport spans more than 20 tiles on an axis, i.e. zoomed out too far to be
                // useful, and tell the layer no tiles are wanted so it stops fetching.
                if show_srtm
                    && let Some(srtm) = srtm_tiles.as_mut() {
                        let mut opts = srtm_options.clone();
                        opts.opacity = terrain_opacity;
                        let zoom = memory.zoom().round() as u8;
                        let nw = projector.unproject(response.rect.min.to_vec2());
                        let se = projector.unproject(response.rect.max.to_vec2());

                        // Auto-scaling logic for relative coloration modes (Rainbow/X-Ray/Colored Slope Relative)
                        if opts.draw_mode == crate::map::srtm::SrtmDrawMode::Rainbow
                            || opts.draw_mode == crate::map::srtm::SrtmDrawMode::XRay
                            || opts.draw_mode == crate::map::srtm::SrtmDrawMode::XRayInverted
                            || opts.draw_mode == crate::map::srtm::SrtmDrawMode::ColoredSlopeRelative
                        {
                            let limits = terrain_queries.scale.request(
                                terrain_manager,
                                ui.ctx(),
                                [se.y().min(nw.y()), se.y().max(nw.y()), nw.x().min(se.x()), nw.x().max(se.x())],
                                map_terrain::scale,
                            ).or_else(|| terrain_queries.scale.previous()).flatten();
                            if let Some((low, high)) = limits {
                                opts.bottom_elevation_m = low;
                                opts.top_elevation_m = high;
                            }
                        }

                        srtm.set_options(opts);

                        let n = 2.0_f64.powi(zoom as i32);
                        let get_tile = |lon: f64, lat: f64| -> (u32, u32) {
                            let x = ((lon + 180.0) / 360.0 * n) as u32;
                            let lat_rad = lat.to_radians();
                            let y = ((1.0
                                - (lat_rad.tan() + (1.0 / lat_rad.cos())).ln()
                                    / std::f64::consts::PI)
                                / 2.0
                                * n) as u32;
                            (x, y)
                        };

                        use walkers::Tiles;
                        let nw_tile = get_tile(nw.x(), nw.y());
                        let se_tile = get_tile(se.x(), se.y());

                        let min_x = nw_tile.0.min(se_tile.0);
                        let max_x = nw_tile.0.max(se_tile.0);
                        let min_y = nw_tile.1.min(se_tile.1);
                        let max_y = nw_tile.1.max(se_tile.1);

                        let visible_terrain_tiles = if max_x.saturating_sub(min_x) <= 20
                            && max_y.saturating_sub(min_y) <= 20
                        {
                            (min_x..=max_x)
                                .flat_map(|x| {
                                    (min_y..=max_y)
                                        .map(move |y| walkers::TileId { x, y, zoom })
                                })
                                .collect()
                        } else {
                            std::collections::HashSet::new()
                        };
                        srtm.set_visible_tiles(visible_terrain_tiles);

                        if max_x.saturating_sub(min_x) <= 20 && max_y.saturating_sub(min_y) <= 20 {
                            for x in min_x..=max_x {
                                for y in min_y..=max_y {
                                    let tid = walkers::TileId { x, y, zoom };
                                    let (lon_nw, lat_nw) =
                                        crate::map::tiles::tile_to_lat_lon(x, y, zoom);
                                    let (lon_se, lat_se) =
                                        crate::map::tiles::tile_to_lat_lon(x + 1, y + 1, zoom);
                                    let p_nw =
                                        projector.project(Position::new(lon_nw, lat_nw));
                                    let p_se =
                                        projector.project(Position::new(lon_se, lat_se));

                                    let rect =
                                        egui::Rect::from_min_max(p_nw.to_pos2(), p_se.to_pos2());

                                    if !ui.is_rect_visible(rect) {
                                        continue;
                                    }

                                    if let Some(tile_piece) = srtm.at(tid) {
                                        let walkers::Tile::Raster(ref tex) = tile_piece.tile;
                                        if terrain_blend_mode
                                            == crate::map::tiles::OverlayBlendMode::Multiply
                                        {
                                            if let Some(callback) =
                                                srtm.multiply_callback(tid, rect)
                                            {
                                                ui.painter().add(callback);
                                            }
                                        } else {
                                            // Opacity is already encoded in the generated tile.
                                            ui.painter().image(
                                                tex.id(),
                                                rect,
                                                tile_piece.uv,
                                                egui::Color32::WHITE,
                                            );
                                        }
                                    } else if let Some(prev_zoom) = srtm.previous_zoom() {
                                        crate::map::tiles::render_retained_fallback(
                                            ui,
                                            tid,
                                            prev_zoom,
                                            rect,
                                            terrain_blend_mode,
                                            |id| srtm.get_tile(id).cloned(),
                                            |id, r, uv| srtm.multiply_callback_uv(id, r, uv),
                                        );
                                    }
                                }
                            }
                        }
                    }

                // --- Land Cover Overlay ---
                if show_land_cover
                    && let Some(lc_tiles) = land_cover_tiles.as_mut() {
                        lc_tiles.set_opacity(land_cover_opacity);
                        let zoom = memory.zoom().round() as u8;
                        let nw = projector.unproject(response.rect.min.to_vec2());
                        let se = projector.unproject(response.rect.max.to_vec2());

                        let n = 2.0_f64.powi(zoom as i32);
                        let get_tile = |lon: f64, lat: f64| -> (u32, u32) {
                            let x = ((lon + 180.0) / 360.0 * n) as u32;
                            let lat_rad = lat.to_radians();
                            let y = ((1.0
                                - (lat_rad.tan() + (1.0 / lat_rad.cos())).ln()
                                    / std::f64::consts::PI)
                                / 2.0
                                * n) as u32;
                            (x, y)
                        };

                        use walkers::Tiles;
                        let nw_tile = get_tile(nw.x(), nw.y());
                        let se_tile = get_tile(se.x(), se.y());

                        let min_x = nw_tile.0.min(se_tile.0);
                        let max_x = nw_tile.0.max(se_tile.0);
                        let min_y = nw_tile.1.min(se_tile.1);
                        let max_y = nw_tile.1.max(se_tile.1);

                        let visible_land_cover_tiles = if max_x.saturating_sub(min_x) <= 20
                            && max_y.saturating_sub(min_y) <= 20
                        {
                            (min_x..=max_x)
                                .flat_map(|x| {
                                    (min_y..=max_y)
                                        .map(move |y| walkers::TileId { x, y, zoom })
                                })
                                .collect()
                        } else {
                            std::collections::HashSet::new()
                        };
                        lc_tiles.set_visible_tiles(visible_land_cover_tiles);

                        if max_x.saturating_sub(min_x) <= 20 && max_y.saturating_sub(min_y) <= 20 {
                            for x in min_x..=max_x {
                                for y in min_y..=max_y {
                                    let tid = walkers::TileId { x, y, zoom };
                                    let (lon_nw, lat_nw) =
                                        crate::map::tiles::tile_to_lat_lon(x, y, zoom);
                                    let (lon_se, lat_se) =
                                        crate::map::tiles::tile_to_lat_lon(x + 1, y + 1, zoom);
                                    let p_nw =
                                        projector.project(Position::new(lon_nw, lat_nw));
                                    let p_se =
                                        projector.project(Position::new(lon_se, lat_se));

                                    let rect =
                                        egui::Rect::from_min_max(p_nw.to_pos2(), p_se.to_pos2());

                                    if !ui.is_rect_visible(rect) {
                                        continue;
                                    }

                                    if let Some(tile_piece) = lc_tiles.at(tid) {
                                        let walkers::Tile::Raster(ref tex) = tile_piece.tile;
                                        if land_cover_blend_mode
                                            == crate::map::tiles::OverlayBlendMode::Multiply
                                        {
                                            if let Some(callback) =
                                                lc_tiles.multiply_callback(tid, rect)
                                            {
                                                ui.painter().add(callback);
                                            }
                                        } else {
                                            ui.painter().image(
                                                tex.id(),
                                                rect,
                                                tile_piece.uv,
                                                egui::Color32::WHITE,
                                            );
                                        }
                                    } else if let Some(prev_zoom) = lc_tiles.previous_zoom() {
                                        crate::map::tiles::render_retained_fallback(
                                            ui,
                                            tid,
                                            prev_zoom,
                                            rect,
                                            land_cover_blend_mode,
                                            |id| lc_tiles.get_tile(id).cloned(),
                                            |id, r, uv| lc_tiles.multiply_callback_uv(id, r, uv),
                                        );
                                    }
                                }
                            }
                        }
                    }

                // --- Cached DSM diagnostic hillshade ---
                if show_dsm
                    && let Some(dsm) = dsm_tiles.as_mut() {
                        dsm.set_sources(dsm_source_settings);
                        dsm.set_opacity(dsm_opacity);
                        dsm.set_draw_mode(dsm_draw_mode);
                        let zoom = memory.zoom().round() as u8;
                        let nw = projector.unproject(response.rect.min.to_vec2());
                        let se = projector.unproject(response.rect.max.to_vec2());
                        let n = 2.0_f64.powi(zoom as i32);
                        let get_tile = |lon: f64, lat: f64| -> (u32, u32) {
                            let x = ((lon + 180.0) / 360.0 * n) as u32;
                            let lat_rad = lat.to_radians();
                            let y = ((1.0
                                - (lat_rad.tan() + (1.0 / lat_rad.cos())).ln()
                                    / std::f64::consts::PI)
                                / 2.0
                                * n) as u32;
                            (x, y)
                        };
                        use walkers::Tiles;
                        let nw_tile = get_tile(nw.x(), nw.y());
                        let se_tile = get_tile(se.x(), se.y());
                        let min_x = nw_tile.0.min(se_tile.0);
                        let max_x = nw_tile.0.max(se_tile.0);
                        let min_y = nw_tile.1.min(se_tile.1);
                        let max_y = nw_tile.1.max(se_tile.1);
                        let visible_tiles = if max_x.saturating_sub(min_x) <= 20
                            && max_y.saturating_sub(min_y) <= 20
                        {
                            (min_x..=max_x)
                                .flat_map(|x| {
                                    (min_y..=max_y)
                                        .map(move |y| walkers::TileId { x, y, zoom })
                                })
                                .collect()
                        } else {
                            std::collections::HashSet::new()
                        };
                        dsm.set_viewport_bounds(crate::engine::itm_dsm::GeoBounds {
                            west: nw.x(), south: se.y(), east: se.x(), north: nw.y(),
                        });
                        dsm.set_visible_tiles(visible_tiles);

                        if max_x.saturating_sub(min_x) <= 20
                            && max_y.saturating_sub(min_y) <= 20
                        {
                            for x in min_x..=max_x {
                                for y in min_y..=max_y {
                                    let tile_id = walkers::TileId { x, y, zoom };
                                    let (west, north) =
                                        crate::map::tiles::tile_to_lat_lon(x, y, zoom);
                                    let (east, south) =
                                        crate::map::tiles::tile_to_lat_lon(x + 1, y + 1, zoom);
                                    let top_left =
                                        projector.project(Position::new(west, north));
                                    let bottom_right =
                                        projector.project(Position::new(east, south));
                                    let rect = egui::Rect::from_min_max(
                                        top_left.to_pos2(),
                                        bottom_right.to_pos2(),
                                    );

                                    if !ui.is_rect_visible(rect) {
                                        continue;
                                    }

                                    if let Some(tile_piece) = dsm.at(tile_id) {
                                        if dsm_blend_mode
                                            == crate::map::tiles::OverlayBlendMode::Multiply
                                        {
                                            if let Some(callback) =
                                                dsm.multiply_callback(tile_id, rect)
                                            {
                                                ui.painter().add(callback);
                                            }
                                        } else {
                                            let walkers::Tile::Raster(ref texture) =
                                                tile_piece.tile;
                                            ui.painter().image(
                                                texture.id(),
                                                rect,
                                                tile_piece.uv,
                                                egui::Color32::WHITE,
                                            );
                                        }
                                    } else if let Some(prev_zoom) = dsm.previous_zoom() {
                                        crate::map::tiles::render_retained_fallback(
                                            ui,
                                            tile_id,
                                            prev_zoom,
                                            rect,
                                            dsm_blend_mode,
                                            |id| dsm.get_tile(id).cloned(),
                                            |id, r, uv| dsm.multiply_callback_uv(id, r, uv),
                                        );
                                    }
                                }
                            }
                        }
                    }

                // --- Terrain Tile Status Overlay ---
                // Answers "do we actually have elevation data here?" at a
                // glance: green = loaded, amber = downloading, red = failed,
                // gray = confirmed no data.
                if show_terrain_status {
                    let statuses = terrain_manager.tile_statuses();
                    if !statuses.is_empty() {
                        use crate::engine::terrain::TileStatusKind;
                        let nw = projector.unproject(response.rect.min.to_vec2());
                        let se = projector.unproject(response.rect.max.to_vec2());
                        let lat_min = se.y().min(nw.y());
                        let lat_max = se.y().max(nw.y());
                        let lon_min = nw.x().min(se.x());
                        let lon_max = nw.x().max(se.x());

                        let hover_pt = response.hover_pos();
                        let mut hover_lines: Vec<String> = Vec::new();
                        let mut any_downloading = false;

                        for st in &statuses {
                            let b = st.bounds;
                            if b.east < lon_min
                                || b.west > lon_max
                                || b.north < lat_min
                                || b.south > lat_max
                            {
                                continue;
                            }
                            let p_nw = projector.project(Position::new(b.west, b.north)).to_pos2();
                            let p_se = projector.project(Position::new(b.east, b.south)).to_pos2();
                            let rect = egui::Rect::from_min_max(p_nw, p_se);
                            if rect.width() < 4.0 || rect.height() < 4.0 {
                                continue; // too zoomed out to be legible
                            }

                            let (fill, stroke_color, state_text) = match st.kind {
                                TileStatusKind::Ready => (
                                    egui::Color32::from_rgba_unmultiplied(60, 180, 90, 10),
                                    egui::Color32::from_rgba_unmultiplied(60, 180, 90, 90),
                                    "loaded".to_string(),
                                ),
                                TileStatusKind::Downloading => {
                                    any_downloading = true;
                                    (
                                        egui::Color32::from_rgba_unmultiplied(240, 170, 40, 40),
                                        egui::Color32::from_rgb(240, 170, 40),
                                        "downloading...".to_string(),
                                    )
                                }
                                TileStatusKind::Failed { retry_in_secs } => (
                                    egui::Color32::from_rgba_unmultiplied(220, 60, 50, 45),
                                    egui::Color32::from_rgb(220, 60, 50),
                                    format!("failed (auto-retry in {}s)", retry_in_secs),
                                ),
                                TileStatusKind::NoData => (
                                    egui::Color32::from_rgba_unmultiplied(128, 128, 128, 25),
                                    egui::Color32::from_rgba_unmultiplied(128, 128, 128, 120),
                                    "no data".to_string(),
                                ),
                            };

                            ui.painter().rect(
                                rect,
                                0.0,
                                fill,
                                egui::Stroke::new(1.0, stroke_color),
                                egui::StrokeKind::Inside,
                            );

                            if let Some(hp) = hover_pt
                                && rect.contains(hp) {
                                    hover_lines.push(format!("{}: {}", st.source.label(), state_text));
                                }
                        }

                        // Tooltip only when something needs attention, so
                        // normal browsing stays quiet.
                        if hover_lines.iter().any(|l| !l.ends_with("loaded")) {
                            let layer_id = egui::LayerId::new(
                                egui::Order::Tooltip,
                                egui::Id::new("terrain_status_hover"),
                            );
                            if show_map_tooltips {
                                show_tooltip_at_pointer(
                                    ui.ctx(),
                                    layer_id,
                                    egui::Id::new("terrain_status_hover_id"),
                                    |ui| {
                                        ui.label(egui::RichText::new("Terrain tiles").strong());
                                        for line in &hover_lines {
                                            ui.label(line);
                                        }
                                    },
                                );
                            }
                        }

                        if any_downloading {
                            ui.ctx()
                                .request_repaint_after(std::time::Duration::from_millis(500));
                        }
                    }
                }

                // Workers cull, simplify and tessellate authored geometry. The
                // paint callback only submits retained meshes and bounded labels.
                if show_vectors && let Some(frame) = vector_render.frame(vector_overlays, projector, response.rect, ui.ctx()) {
                    frame.paint(ui, response.rect);
                }

                // --- Coverage Hexagons ---
                // Each layer (stale previous run, current run) keeps a mesh cache built once at
                // the camera `coverage_origin`; while the cells and style are unchanged it is only
                // re-transformed for pan/zoom. The fixed `0x2000_..._000N` keys identify each
                // layer's multiply-blend GPU callback (1 = Site Finder vectors, 2 = Site Finder
                // raster, 3 = coverage, 4 = previous coverage), so they must stay distinct.

                let visible_neighbors: std::collections::HashSet<crate::graph::models::NodeId> =
                    self.neighbor_filter.map_or_else(std::collections::HashSet::new, |center| {
                        mesh.links()
                            .filter(|link| link.snr_db >= self.global_snr_threshold)
                            .filter_map(|link| {
                                if link.source_id == center {
                                    Some(link.target_id)
                                } else if link.target_id == center {
                                    Some(link.source_id)
                                } else {
                                    None
                                }
                            })
                            .collect()
                    });

                let neighbor_filter = self.neighbor_filter;
                let node_visible = |node: &NodeProfile| {
                    !node.hidden && neighbor_filter.is_none_or(|center: NodeId| {
                        node.id == center || visible_neighbors.contains(&node.id)
                    })
                };
                let hover_pos = response.hover_pos();
                let mut hover_geo = None;
                if let Some(pos) = hover_pos {
                    hover_geo = Some(projector.unproject(pos.to_vec2()));
                }
                // The node card owns the pointer whenever it is over a node, so
                // tooltips for whatever lies underneath (hexels, rings, ham
                // markers) stay hidden. Drawn together at the same anchor they
                // overlap and trade places frame to frame.
                let hovered_node = hover_pos.filter(|_| !tile_manager_active).and_then(|pos| {
                    nearest_map_node(mesh.nodes().filter(|node| node_visible(node)), projector, pos, 10.0)
                        .map(|node| node.id)
                });
                let pointer_over_node = hovered_node.is_some();
                let mut coverage_lookup = crate::app::coverage_hover::Lookup::Ready(None);

                let current_zoom = memory.zoom();
                let current_center = projector.unproject(response.rect.center().to_vec2());
                let current_center_screen = projector.project(current_center).to_pos2();
                let num_hexes = coverage_cache.len();
                let prev_num_hexes = previous_coverage_cache.len();

                let coverage_style = CoverageMeshStyle {
                    opacity: self.coverage_opacity,
                    patterns: coverage_use_patterns && dragging_node.is_none(),
                };
                let coverage_origin = CoverageMeshOrigin {
                    geographic: current_center,
                    screen: current_center_screen,
                    zoom: current_zoom,
                };

                // Multiply blend draws the meshes through a GPU callback; text/pattern shapes cannot
                // go through it and are painted normally on top.
                let draw_coverage_shapes = |ui: &mut egui::Ui, frame: CoverageMeshFrame, cache: &mut CoverageMeshCacheEntry, blend_mode: crate::map::tiles::OverlayBlendMode, opacity: f32, key: u64| {
                    if frame.shapes.is_empty() || opacity <= 0.0 { return; }

                    if blend_mode == crate::map::tiles::OverlayBlendMode::Multiply {
                        if let Some(callback) = cache.multiply_callback(&frame, key, ui.clip_rect()) {
                            ui.painter().add(egui::Shape::Callback(callback));
                        }

                        let mut text_shapes = Vec::new();
                        for shape in frame.shapes {
                            if !matches!(shape, egui::Shape::Mesh(_)) {
                                text_shapes.push(shape);
                            }
                        }
                        if !text_shapes.is_empty() {
                            ui.painter().extend(text_shapes);
                        }
                    } else {
                        ui.painter().extend(frame.shapes);
                    }
                };

                // Meshes are built on a worker (see `CoverageMeshSlot`); until a build lands,
                // each layer keeps drawing the last mesh it had.
                if prev_num_hexes > 0 {
                    previous_coverage_mesh_cache
                        .collect(|glyphs| pattern_glyph_shapes(ui.painter(), glyphs));
                    if let Some(cache) = previous_coverage_mesh_cache.entry.as_mut() {
                        let frame = cache.frame(CoverageMeshView {
                            projected_origin: projector.project(cache.geographic_origin()).to_pos2(),
                            zoom: current_zoom,
                            clip_rect: ui.clip_rect(),
                        });
                        draw_coverage_shapes(ui, frame, cache, self.coverage_blend_mode, self.coverage_opacity, 0x2000_0000_0000_0004);
                    }
                    // Dimmed: this layer is a stale coverage retained while its replacement is
                    // still computing. It never shows patterns.
                    previous_coverage_mesh_cache.ensure_build(
                        ui.ctx(),
                        &self.previous_coverage_cache,
                        CoverageMeshStyle {
                            patterns: false,
                            ..coverage_style
                        },
                        coverage_origin,
                        crate::app::STALE_COVERAGE_DIM,
                    );
                }

                if num_hexes > 0 {
                    coverage_mesh_cache.collect(|glyphs| pattern_glyph_shapes(ui.painter(), glyphs));
                    if let Some(cache) = coverage_mesh_cache.entry.as_mut() {
                        let frame = cache.frame(CoverageMeshView {
                            projected_origin: projector.project(cache.geographic_origin()).to_pos2(),
                            zoom: current_zoom,
                            clip_rect: ui.clip_rect(),
                        });
                        draw_coverage_shapes(ui, frame, cache, self.coverage_blend_mode, self.coverage_opacity, 0x2000_0000_0000_0003);
                    }
                    coverage_mesh_cache.ensure_build(
                        ui.ctx(),
                        coverage_cells,
                        coverage_style,
                        coverage_origin,
                        1.0,
                    );
                }

                // Site Finder Heatmap: base grid first, then recursion
                // overlays, so the finest cells paint on top.
                if (!site_finder_results.is_empty() || !site_finder_overlays.is_empty())
                    && show_site_finder
                {
                    let zoom = memory.zoom() as f32;
                    let vector_rendered = paint_site_finder_vector_overlay(
                        ui.painter(),
                        SiteFinderVectorRenderInput {
                            clip_rect: response.rect,
                            projector,
                            zoom: zoom as f64,
                            results: site_finder_results,
                            overlays: site_finder_overlays,
                            opacity: self.site_finder_opacity,
                            blend_mode: self.site_finder_blend_mode,
                            revision: site_finder_render_revision,
                            scan_version: site_finder_scan_version,
                        },
                        site_finder_vector_cache,
                        site_finder_vector_work,
                    );

                    // Rebuild at integer zoom boundaries so rasterized grid
                    // lines are evaluated at approximately their displayed
                    // size instead of scaling a stale outlined texture across
                    // several zoom levels.
                    let raster_zoom = zoom.round();
                    // Prepare the preview while a large vector view is still
                    // visible, so the first wheel frame can use it immediately.
                    if site_finder_results.len() + site_finder_overlays.len()
                        > SITE_FINDER_RASTER_PREVIEW_MIN_HEXES
                        && let Some(ready) = poll_site_finder_raster(
                            ui.ctx(),
                            SiteFinderRasterInput {
                                results: site_finder_results,
                                overlays: site_finder_overlays,
                                zoom: raster_zoom,
                                opacity: self.site_finder_opacity,
                                revision: site_finder_render_revision,
                                scan_version: site_finder_scan_version,
                                blend_mode: self.site_finder_blend_mode,
                            },
                            site_finder_raster_work,
                        )
                    {
                        self.site_finder_raster_bounds = Some(ready.bounds);
                        self.site_finder_raster_size = ready.size;
                        self.site_finder_raster_multiply_pixels = Some(ready.multiply_pixels);
                        self.site_finder_raster = Some(ui.ctx().load_texture(
                            "site_finder_raster", ready.image, egui::TextureOptions::LINEAR,
                        ));
                    }

                    // The raster stands in only while vectors are not drawn, and only if the ready
                    // image still matches the current scan, opacity and blend and the live results
                    // have merely grown since it was built.
                    if !vector_rendered
                        && let Some(texture) = &self.site_finder_raster
                        && site_finder_raster_work.ready_has_image
                        && site_finder_raster_work.ready_key.is_some_and(|key| {
                            key.scan_version == site_finder_scan_version
                                && key.opacity_bits == self.site_finder_opacity.to_bits()
                                && key.multiply == (self.site_finder_blend_mode == crate::map::tiles::OverlayBlendMode::Multiply)
                        })
                        && site_finder_raster_work.ready_snapshot.as_ref().is_some_and(|snapshot| {
                            snapshot.is_prefix_of(site_finder_results, site_finder_overlays)
                        })
                        && let Some((min_lat, min_lon, max_lat, max_lon)) = self.site_finder_raster_bounds {
                            let p_tl = projector.project(Position::new(min_lon, max_lat));
                            let p_br = projector.project(Position::new(max_lon, min_lat));
                            let rect = egui::Rect::from_min_max(
                                egui::pos2(p_tl.x, p_tl.y),
                                egui::pos2(p_br.x, p_br.y),
                            );

                            if self.site_finder_opacity > 0.0 {
                                if self.site_finder_blend_mode
                                    == crate::map::tiles::OverlayBlendMode::Multiply
                                {
                                    if let Some(pixels) =
                                        &self.site_finder_raster_multiply_pixels
                                    {
                                        let callback_revision = site_finder_raster_work.ready_key
                                            .map(|key| (key.revision as usize).wrapping_mul(31)
                                                ^ (key.zoom_bits as usize)
                                                ^ (key.opacity_bits as usize))
                                            .unwrap_or_default();
                                        ui.painter().add(
                                            crate::map::blend::image_callback(
                                                0x2000_0000_0000_0002,
                                                callback_revision,
                                                pixels.clone(),
                                                self.site_finder_raster_size,
                                                rect,
                                            ),
                                        );
                                    }
                                } else {
                                    let mut mesh = egui::Mesh::with_texture(texture.id());
                                    let alpha = (self.site_finder_opacity * 255.0) as u8;
                                    let tint = egui::Color32::from_rgba_premultiplied(
                                        alpha, alpha, alpha, alpha,
                                    );

                                    mesh.add_rect_with_uv(
                                        rect,
                                        egui::Rect::from_min_max(
                                            egui::pos2(0.0, 0.0),
                                            egui::pos2(1.0, 1.0),
                                        ),
                                        tint,
                                    );

                                    ui.painter().add(egui::Shape::mesh(mesh));
                                }
                            }
                        }
                    if let Some(pointer) = response.hover_pos() {
                        let hover_pos = projector.unproject(pointer.to_vec2());
                        site_hover = site_finder_hover_index.frame(
                            site_finder_results_revision, site_finder_results, site_finder_overlays,
                            (hover_pos.y(), hover_pos.x()), || crate::app::repaint_wake(ui.ctx()),
                        );
                        hovered_result = site_hover.row();
                    }

                    if let Some(res) = hovered_result {
                        let layer_id = egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("sf_hover"));
                        if !pointer_over_node && show_map_tooltips {
                            show_tooltip_at_pointer(ui.ctx(), layer_id, egui::Id::new("sf_hover_id"), |ui| {
                            super::site_score::show(ui, &res, self.site_finder_completed_assumptions.as_deref().or(self.site_finder_scan_assumptions.as_deref()));
                            ui.separator();
                            match terrain_queries.site.request(
                                terrain_manager, ui.ctx(), (res.lat, res.lon, res.resolution_m), map_terrain::site,
                            ) {
                                Some(Some(elevation)) => {
                                    let fortuity = res.score as f64 / elevation.max(1.0).powi(2);
                                    ui.label(format!("Sampled ground elevation: {}", self.unit_system.height(elevation)));
                                    ui.label(format!("Fortuity Score: {fortuity:.6}"));
                                }
                                Some(None) => { ui.weak("Cached ground elevation unavailable."); }
                                None => { ui.weak("Checking cached ground elevation…"); }
                            }
                        });
                        }
                    }

                    if let Some(h_res) = self.highlighted_site.as_ref() {
                        let center = projector.project(Position::new(h_res.lon, h_res.lat));
                        let c = egui::pos2(center.x, center.y);
                        let lat_rad = h_res.lat.to_radians();
                        let zoom = memory.zoom();
                        // Web Mercator ground resolution at this latitude and zoom (256 px tiles).
                        let meters_per_pixel = 156543.03392 * lat_rad.cos() / (2.0_f64.powf(zoom));
                        let r_px = (h_res.resolution_m / meters_per_pixel) as f32;
                        let rx_px = r_px
                            * crate::engine::site_finder::hex_ground_x_scale(h_res.lat) as f32;

                        let mut hex_points = Vec::new();
                        for i in 0..6 {
                            let angle_deg = 30.0 + i as f32 * 60.0;
                            let angle_rad = angle_deg.to_radians();
                            hex_points.push(egui::pos2(
                                c.x + rx_px * angle_rad.cos(),
                                c.y - r_px * angle_rad.sin() // -y because egui y is down
                            ));
                        }

                        ui.painter().add(egui::Shape::closed_line(
                            hex_points,
                            egui::Stroke::new(3.0, egui::Color32::BLACK)
                        ));
                    }

                    if let Some(bounds) = self.selected_download_bounds {
                        let p1 = projector.project(Position::new(bounds.west, bounds.north)).to_pos2();
                        let p2 = projector.project(Position::new(bounds.east, bounds.north)).to_pos2();
                        let p3 = projector.project(Position::new(bounds.east, bounds.south)).to_pos2();
                        let p4 = projector.project(Position::new(bounds.west, bounds.south)).to_pos2();

                        ui.painter().add(egui::Shape::convex_polygon(
                            vec![p1, p2, p3, p4],
                            egui::Color32::from_rgba_unmultiplied(235, 64, 52, 25),
                            egui::Stroke::NONE
                        ));

                        ui.painter().add(egui::Shape::closed_line(
                            vec![p1, p2, p3, p4],
                            egui::Stroke::new(3.0, egui::Color32::from_rgb(235, 64, 52))
                        ));
                    }
                }

                if let Some(geo) = hover_geo {
                    coverage_lookup = coverage_hover.frame(
                        coverage_source, coverage_cells, (geo.x(),geo.y()),
                        || crate::app::repaint_wake(ui.ctx()),
                    );
                }
                let hovered_coverage = coverage_lookup.ordinal().and_then(|i|coverage_cache.get(i));

                if let Some(hovered_coverage) = hovered_coverage
                    && !pointer_over_node
                    && show_map_tooltips
                {
                    let layer_id = egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("coverage_hover"));
                    show_tooltip_at_pointer(ui.ctx(), layer_id, egui::Id::new("coverage_hover_id"), |ui| {
                            ui.style_mut().override_text_style = Some(egui::TextStyle::Monospace);
                            if hovered_coverage.unavailable_offline {
                                if packet_overlay_active {
                                    ui.strong("Packet Delivery: RF estimate unavailable");
                                    ui.label("This cell was excluded from the probability averages.");
                                } else {
                                    ui.strong("Coverage unavailable: missing terrain");
                                    ui.label(missing_terrain_help);
                                }
                            } else if self.height_study.show_impact {
                                let gained = hovered_coverage.color_rgba == crate::app::height_study::HEIGHT_GAIN_COLOR;
                                ui.strong(if gained { "Gained at higher height" } else { "Lost at higher height" });
                                ui.label(format!(
                                    "{} fade margin: {:.1} dB",
                                    if gained { "Higher-height" } else { "Baseline" },
                                    hovered_coverage.snr_db
                                ));
                            } else if packet_overlay_active {
                                let pct = hovered_coverage.snr_db;
                                if pct <= 0.0 {
                                    ui.strong("Packet Delivery: 0.0% (Unreached)");
                                    ui.label("No final hop to this hexel passed the delivery settings.");
                                } else {
                                    ui.strong(format!("Packet Delivery Chance: {:.1}%", pct));
                                    if let (Some(details), Some(result)) = (
                                        &hovered_coverage.best_unit,
                                        &packet_delivery_last_result,
                                    ) {
                                        let (_, contributors) =
                                            crate::analysis::packet_delivery::hexel_repeater_contributions(
                                                details,
                                                &result.reachability.repeater_probs,
                                                result.config.prob_model,
                                                result.config.minimum_margin_db,
                                                result.config.minimum_success_prob,
                                            );
                                        if !contributors.is_empty() {
                                            ui.separator();
                                            for row in contributors.iter().take(4) {
                                                ui.label(format!(
                                                    "{}: Node {:.0}% × Link {:.0}% ({:+.1} dB) → {:.1}%",
                                                    row.display_name,
                                                    row.repeater_rx_prob * 100.0,
                                                    row.link_prob * 100.0,
                                                    row.margin_db,
                                                    row.combined_contribution * 100.0
                                                ));
                                            }
                                            if contributors.len() > 4 {
                                                ui.label(format!(
                                                    "… and {} more repeaters",
                                                    contributors.len() - 4
                                                ));
                                            }
                                        }
                                    }
                                }
                            } else if let Some(details) = &hovered_coverage.best_unit {
                                let node_label = |node_index: u32| {
                                    details.nodes.get(node_index as usize).map(|node| {
                                        if node.name.trim().is_empty() {
                                            node.id.to_string()
                                        } else {
                                            node.name.clone()
                                        }
                                    })
                                };
                                let winner = node_label(details.winner_index)
                                    .unwrap_or("Unknown node".to_string());
                                ui.label(
                                    egui::RichText::new(format!("Best Unit: {winner}"))
                                        .strong(),
                                );
                                ui.separator();
                                ui.label("Reachable selected nodes");
                                egui::Grid::new("coverage_hover_margins")
                                    .num_columns(2)
                                    .striped(true)
                                    .show(ui, |ui| {
                                        for margin in &details.margins {
                                            let name = node_label(margin.node_index)
                                                .unwrap_or("Unknown node".to_string());
                                            if margin.node_index == details.winner_index {
                                                ui.strong(name);
                                                ui.strong(format!(
                                                    "{:.1} dB",
                                                    margin.fade_margin_db
                                                ));
                                            } else {
                                                ui.label(name);
                                                ui.label(format!(
                                                    "{:.1} dB",
                                                    margin.fade_margin_db
                                                ));
                                            }
                                            ui.end_row();
                                        }
                                    });
                            } else {
                                ui.label(format!(
                                    "Fade Margin: {:.1} dB",
                                    hovered_coverage.snr_db
                                ));
                            }
                    });
                }

                // --- FCC amateur license overlay ---
                //
                // These are clustered, geocoded mailing addresses rather than
                // graph nodes. They never participate in the mesh's all-pairs
                // recalculation unless the user explicitly creates nodes or
                // starts candidate-link analysis.
                if show_amateur_overlay {
                    for link in amateur_candidate_links.iter() {
                        let a = projector
                            .project(Position::new(link.source_lon, link.source_lat))
                            .to_pos2();
                        let b = projector
                            .project(Position::new(link.target_lon, link.target_lat))
                            .to_pos2();
                        let worst = link.snr_forward.min(link.snr_reverse);
                        let color = if worst >= crate::app::ui::GOOD_MARGIN_DB {
                            egui::Color32::from_rgb(80, 220, 120)
                        } else if worst >= crate::app::ui::FAIR_MARGIN_DB {
                            egui::Color32::from_rgb(230, 210, 70)
                        } else {
                            egui::Color32::from_rgb(235, 135, 70)
                        };
                        ui.painter().line_segment(
                            [a, b],
                            egui::Stroke::new(
                                3.0,
                                egui::Color32::from_rgba_unmultiplied(0, 0, 0, 90),
                            ),
                        );
                        ui.painter()
                            .line_segment([a, b], egui::Stroke::new(2.0, color));
                    }
                }

                let mut hovered_amateur_marker: Option<&crate::amateur::HamMarker> = None;
                let mut hovered_amateur_distance = f32::MAX;
                if show_amateur_overlay {
                    let pointer = response.hover_pos();
                    let mut occupied_label_rects = Vec::<egui::Rect>::new();
                    for marker in amateur_markers.iter() {
                        let center = projector
                            .project(Position::new(marker.lon, marker.lat))
                            .to_pos2();
                        if !response.rect.expand(24.0).contains(center) {
                            continue;
                        }
                        let radius = if marker.license_count == 1 {
                            6.0
                        } else {
                            (8.0 + (marker.license_count as f32).ln() * 2.2).min(21.0)
                        };
                        let is_selected = marker
                            .single
                            .as_ref()
                            .is_some_and(|license| amateur_selected.contains(&license.uls_id))
                            || amateur_selected_locations.iter().any(|(lat, lon)| {
                                *lon >= marker.west
                                    && *lon <= marker.east
                                    && *lat >= marker.south
                                    && *lat <= marker.north
                            });
                        let fill = ham_marker_color(amateur_color_mode, marker,
                            amateur_view.as_ref().map(|(_, view)| view.as_ref()), amateur_cached_site_scores);
                        ui.painter().circle_filled(center, radius, fill);
                        ui.painter().circle_stroke(
                            center,
                            radius + 1.0,
                            egui::Stroke::new(
                                if is_selected { 3.0 } else { 1.5 },
                                if is_selected {
                                    egui::Color32::from_rgb(255, 145, 35)
                                } else {
                                    egui::Color32::from_rgb(245, 245, 245)
                                },
                            ),
                        );
                        let marker_text = if marker.license_count > 1 {
                            marker.license_count.to_string()
                        } else {
                            ham_operator_class_symbol(&marker.representative_operator_class)
                        };
                        let marker_font = egui::FontId::proportional(
                            if marker.license_count > 1 { 10.0 } else { 9.0 },
                        );
                        ui.painter().text(
                            center + egui::vec2(0.5, 1.0),
                            egui::Align2::CENTER_CENTER,
                            &marker_text,
                            marker_font.clone(),
                            egui::Color32::from_black_alpha(190),
                        );
                        ui.painter().text(
                            center,
                            egui::Align2::CENTER_CENTER,
                            marker_text,
                            marker_font,
                            egui::Color32::WHITE,
                        );
                        if show_amateur_callsigns {
                            let label = if marker.license_count == 1 {
                                marker.representative_callsign.clone()
                            } else {
                                format!(
                                    "{} +{}",
                                    marker.representative_callsign,
                                    marker.license_count - 1
                                )
                            };
                            let label_position = center + egui::vec2(radius + 4.0, 0.0);
                            let label_rect = egui::Rect::from_min_size(
                                label_position - egui::vec2(0.0, 7.0),
                                egui::vec2(label.chars().count() as f32 * 6.6 + 3.0, 14.0),
                            );
                            let overlaps = occupied_label_rects
                                .iter()
                                .any(|occupied| occupied.expand(2.0).intersects(label_rect));
                            if is_selected || !overlaps {
                                occupied_label_rects.push(label_rect);
                                ui.painter().text(
                                    label_position + egui::vec2(1.0, 1.0),
                                    egui::Align2::LEFT_CENTER,
                                    &label,
                                    egui::FontId::proportional(11.0),
                                    egui::Color32::BLACK,
                                );
                                ui.painter().text(
                                    label_position,
                                    egui::Align2::LEFT_CENTER,
                                    label,
                                    egui::FontId::proportional(11.0),
                                    egui::Color32::WHITE,
                                );
                            }
                        }
                        if let Some(pointer) = pointer {
                            let distance = pointer.distance(center);
                            if distance <= radius + 4.0 && distance < hovered_amateur_distance {
                                hovered_amateur_distance = distance;
                                hovered_amateur_marker = Some(marker);
                            }
                        }
                    }
                }

                if let Some(marker) = hovered_amateur_marker.as_ref() {
                    let layer_id = egui::LayerId::new(
                        egui::Order::Tooltip,
                        egui::Id::new("amateur_marker_hover"),
                    );
                    if !pointer_over_node && show_map_tooltips {
                        show_tooltip_at_pointer(
                            ui.ctx(),
                            layer_id,
                            egui::Id::new("amateur_marker_hover_id"),
                            |ui| {
                            if let Some(license) = &marker.single {
                                ui.strong(&license.callsign);
                                ui.label(format!(
                                    "{} · {}",
                                    license.status_label(),
                                    license.class_label()
                                ));
                                ui.label(&license.entity_name);
                                ui.small(license.display_address());
                                if license.location_quality.contains("centroid") {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(225, 170, 70),
                                        "Approximate ZIP-centroid location",
                                    );
                                }
                                ui.small("Click to select; Ctrl-click toggles selection.");
                            } else {
                                ui.strong(format!(
                                    "{} FCC licenses",
                                    marker.license_count
                                ));
                                if marker.address_count == 1 {
                                    ui.label("Multiple licenses share this address.");
                                } else {
                                    ui.label(format!(
                                        "{} addresses are clustered here.",
                                        marker.address_count
                                    ));
                                }
                                ui.small("Click to zoom or browse the grouped licenses.");
                            }
                            if amateur_color_mode
                                == crate::app::amateur_ui::HamColorMode::SiteFinderScore
                            {
                                if marker.location_count > 1 {
                                    ui.small(
                                        "Zoom in to score the individual locations in this cluster.",
                                    );
                                } else if amateur_view.is_none() {
                                    ui.small("Site Finder score inputs are being prepared.");
                                } else if let Some(score) = amateur_loaded_site_scores
                                    .get(&(marker.lat.to_bits(), marker.lon.to_bits()))
                                    .copied()
                                    .or_else(|| {
                                        amateur_cached_site_scores
                                            .get(&(marker.lat.to_bits(), marker.lon.to_bits()))
                                            .map(|breakdown| breakdown.score)
                                    })
                                {
                                    ui.label(format!("Site Finder score: {score:.1}"));
                                } else if amateur_failed_site_scores
                                    .contains(&(marker.lat.to_bits(), marker.lon.to_bits()))
                                {
                                    ui.small(
                                        "Site Finder score is unavailable; pan away and back to retry.",
                                    );
                                } else {
                                    ui.horizontal(|ui| {
                                        ui.spinner();
                                        ui.small("Site Finder score is being calculated.");
                                    });
                                }
                            }
                        });
                    }
                }

                // The search result is only a preview until the user applies it.
                if let Some(points) = &repeater_path_preview {
                    let projected: Vec<_> = points.iter().map(|&(lat, lon)| {
                        projector.project(Position::new(lon, lat)).to_pos2()
                    }).collect();
                    for pair in projected.windows(2) {
                        ui.painter().line_segment([pair[0], pair[1]], egui::Stroke::new(3.0, egui::Color32::from_rgb(0, 190, 230)));
                    }
                    for point in projected.iter().skip(1).take(projected.len().saturating_sub(2)) {
                        ui.painter().circle_filled(*point, 7.0, egui::Color32::from_rgb(0, 190, 230));
                        ui.painter().circle_stroke(*point, 7.0, egui::Stroke::new(1.5, egui::Color32::WHITE));
                    }
                }

                let mut packet_link_range = None;
                // --- Network Links ---
                if *view_mode == ViewMode::Global {
                    let mut closest_link_dist = f32::MAX;
                    let mut new_hovered_link = None;

                    let mut node_projections = std::collections::HashMap::new();
                    for node in mesh.nodes() {
                        if node.hidden { continue; }
                        let proj = projector.project(Position::new(node.lon, node.lat));
                        node_projections.insert(
                            &node.id,
                            proj
                        );
                    }

                    let preview_link_pair =
                        preview_link_pair(mesh, selected_nodes, dragging_node.is_some());
                    if preview_link_pair.is_none() {
                        self.preview_link_eval = None;
                    }
                    let mut hovering_preview_link = false;

                    if effective_link_view_mode == LinkViewMode::ConnectivityPotential && connectivity_scores.is_none() {
                        ui.painter().text(response.rect.left_top() + egui::vec2(12.0,36.0),egui::Align2::LEFT_TOP,"Updating connectivity potential…",egui::FontId::proportional(14.0),egui::Color32::WHITE);
                    }
                    if let Some(displayed) = self.link_display.styled_links(
                        mesh, effective_link_view_mode, self.global_snr_threshold,
                        connectivity_scores.as_ref(), dragging_node.is_some(), ui.ctx(),
                    ) {
                        // Project this frame's positions and paint selected links last, with
                        // filtering and normalization shared by the cached map style and export.
                        packet_link_range = Some(displayed.range);
                        for link in displayed.in_paint_order(selected_nodes) {
                        if self.height_study.map_links().is_some_and(|study| study.replaces(link.source_id, link.target_id)) {
                            continue;
                        }
                        if let (Some(&p1), Some(&p2)) = (
                            node_projections.get(&link.source_id),
                            node_projections.get(&link.target_id),
                        ) {
                            // Node marker radii in px (selected nodes draw larger); the arrow shaft
                            // starts just outside them.
                            let r1 = if selected_nodes.contains(&link.source_id) { 9.0 } else { 7.0 };
                            let r2 = if selected_nodes.contains(&link.target_id) { 9.0 } else { 7.0 };

                            // While this exact direction's evaluation overlay is showing, pull its
                            // whisker out to the overlay's outer edge so the overlay doesn't cover it.
                            let is_selected_direction = selected_link.as_ref().is_some_and(|(s, d)| {
                                *s == link.source_id && *d == link.target_id
                            });
                            let whisker_edge_px = is_selected_direction
                                .then_some(LINK_OVERLAY_OFFSET_PX + LINK_OVERLAY_STROKE_WIDTH / 2.0 + LINK_OVERLAY_WHISKER_MARGIN);

                            let link_geom = directional_link_geometry(
                                egui::pos2(p1.x, p1.y),
                                egui::pos2(p2.x, p2.y),
                                r1,
                                r2,
                                ui.painter().clip_rect(),
                                whisker_edge_px,
                            );

                            // Hit-test against the actual drawn shaft and whisker (not the raw
                            // node-to-node centerline) so hover/click picks the direction whose
                            // visible line is closest to the pointer.
                            if let (Some(hover), Some(geom)) = (hover_pos, &link_geom)
                                && !pointer_over_node {
                                    let mut distance = distance_point_to_segment(hover, geom.start, geom.end)
                                        .min(distance_point_to_segment(hover, geom.whisker_start, geom.whisker_end));
                                    if let Some(barb_end) = geom.whisker_barb_end {
                                        distance = distance.min(distance_point_to_segment(hover, geom.whisker_end, barb_end));
                                    }

                                    if distance < 6.0 && distance <= closest_link_dist {
                                        closest_link_dist = distance;
                                        new_hovered_link = Some((link.source_id, link.target_id));
                                    }
                                }

                            let is_highlighted = selected_nodes.contains(&link.source_id)
                                || selected_nodes.contains(&link.target_id);

                            // Selection changes weight and opacity only: a link keeps whatever
                            // color its view mode gives it so the color scheme stays readable.
                            let emphasis = link_selection_emphasis(
                                selected_nodes,
                                link.source_id,
                                link.target_id,
                            );
                            // An explicitly selected link has its own highlight (evaluation
                            // overlay + pulled-out whisker); never dim that out from under it.
                            let alpha_scale = if is_selected_direction { 1.0 } else { emphasis.alpha_scale };

                            let color = fade_color(link.color, alpha_scale);

                            let width = LINK_BASE_STROKE_WIDTH * emphasis.width_scale;
                            let bg_width = width + 2.0;
                            let bg_color = fade_color(egui::Color32::from_black_alpha(150), alpha_scale);

                            if let Some(geom) = &link_geom {
                                paint_directional_link_geometry(
                                    ui.painter(),
                                    geom,
                                    egui::Stroke::new(bg_width, bg_color),
                                );
                                paint_directional_link_geometry(
                                    ui.painter(),
                                    geom,
                                    egui::Stroke::new(width, color),
                                );
                            }

                            if is_highlighted {
                                let rect = response.rect;
                                let p1_pos = egui::pos2(p1.x, p1.y);
                                let p2_pos = egui::pos2(p2.x, p2.y);
                                let p1_in = rect.contains(p1_pos);
                                let p2_in = rect.contains(p2_pos);

                                // Names the peer at the end of a highlighted link when that peer is off
                                // screen: placed where the link leaves the viewport (inset 60 px),
                                // rotated along the link and flipped so it never reads upside down.
                                let draw_text = |is_target: bool, inside: egui::Pos2, outside: egui::Pos2, name: &str| {
                                    let bounds = rect.shrink(60.0);
                                    let mut t = 1.0_f32;
                                    let dir_x = outside.x - inside.x;
                                    let dir_y = outside.y - inside.y;

                                    if dir_x > 0.0 { t = t.min((bounds.max.x - inside.x) / dir_x); }
                                    else if dir_x < 0.0 { t = t.min((bounds.min.x - inside.x) / dir_x); }

                                    if dir_y > 0.0 { t = t.min((bounds.max.y - inside.y) / dir_y); }
                                    else if dir_y < 0.0 { t = t.min((bounds.min.y - inside.y) / dir_y); }

                                    t = t.clamp(0.0, 1.0);

                                    // Calculate center of text
                                    let text_center = inside + (outside - inside) * t;
                                    let vec = outside - inside;
                                    let length = vec.length();
                                    if length < 10.0 { return; }
                                    let dir = vec / length;

                                    let (angle, text_dir) = if dir.x >= 0.0 {
                                        (dir.angle(), dir)
                                    } else {
                                        (dir.angle() + std::f32::consts::PI, -dir)
                                    };

                                    let text = if is_target {
                                        if dir_x < 0.0 { format!("{}<-", name) } else { format!("->{}", name) }
                                    } else {
                                        if dir_x < 0.0 { format!("{}->", name) } else { format!("<-{}", name) }
                                    };

                                    let galley = ui.painter().layout_no_wrap(
                                        text,
                                        egui::FontId::proportional(14.0),
                                        egui::Color32::WHITE,
                                    );

                                    let up_vector = egui::vec2(text_dir.y, -text_dir.x);
                                    let pos = text_center
                                        - text_dir * (galley.size().x / 2.0)
                                        + up_vector * (galley.size().y + 2.0);

                                    let mut shape = egui::epaint::TextShape::new(pos, galley, egui::Color32::WHITE);
                                    shape.angle = angle;
                                    for dx in [-1.0, 0.0, 1.0] {
                                        for dy in [-1.0, 0.0, 1.0] {
                                            if dx == 0.0 && dy == 0.0 {
                                                continue;
                                            }
                                            let mut outline = shape.clone();
                                            outline.pos += egui::vec2(dx, dy);
                                            outline.override_text_color = Some(egui::Color32::BLACK);
                                            ui.painter().add(outline);
                                        }
                                    }
                                    ui.painter().add(shape);
                                };

                                if selected_nodes.contains(&link.source_id) && !p2_in {
                                    if let Some(target_node) = mesh.get_node(link.target_id) {
                                        draw_text(true, p1_pos, p2_pos, &target_node.name);
                                    }
                                } else if selected_nodes.contains(&link.target_id) && !p1_in
                                    && let Some(source_node) = mesh.get_node(link.source_id) {
                                        draw_text(false, p2_pos, p1_pos, &source_node.name);
                                    }
                            }
                        }
                    }
                    } else if effective_link_view_mode != LinkViewMode::Hidden
                        && (effective_link_view_mode != LinkViewMode::ConnectivityPotential || connectivity_scores.is_some()) {
                        ui.painter().text(response.rect.left_top() + egui::vec2(12.0,36.0),egui::Align2::LEFT_TOP,"Preparing link display…",egui::FontId::proportional(14.0),egui::Color32::WHITE);
                    }

                    // The height study's links, drawn whatever the link view mode because the
                    // study asked for them. Endpoints are where the radios were when it ran.
                    if let Some(study) = self.height_study.map_links() {
                        for link in &study.links {
                            let project = |(lat, lon): (f64, f64)| projector.project(Position::new(lon, lat)).to_pos2();
                            if let Some(geom) = directional_link_geometry(project(link.from), project(link.to), 7.0, 7.0, ui.painter().clip_rect(), None) {
                                for (width, color) in [
                                    (LINK_BASE_STROKE_WIDTH + 2.0, egui::Color32::from_black_alpha(150)),
                                    (LINK_BASE_STROKE_WIDTH, link.change.color()),
                                ] {
                                    paint_directional_link_geometry(ui.painter(), &geom, egui::Stroke::new(width, color));
                                }
                            }
                        }
                    }

                    // Two nodes with no computed link between them would otherwise
                    // show nothing at all, leaving no way to see *how far* the pair
                    // is from connecting. A provisional path is drawn instead: same
                    // fade margin sampling a real link's evaluation overlay uses,
                    // but dashed and unlabelled by an arrow so it cannot be mistaken
                    // for part of the network. It exists only while the pair is
                    // selected.
                    if effective_link_view_mode != LinkViewMode::Hidden
                        && let Some((preview_src, preview_dst)) = preview_link_pair {
                        let endpoints = mesh
                            .get_node(preview_src)
                            .zip(mesh.get_node(preview_dst))
                            .map(|(src, dst)| [(src.lat, src.lon), (dst.lat, dst.lon)]);

                        if let Some(endpoints) = endpoints {
                            if !self
                                .preview_link_eval
                                .as_ref()
                                .is_some_and(|eval| eval.matches(preview_src, preview_dst, endpoints))
                                && let (Some(n_src), Some(n_dst)) =
                                    (mesh.resolve_node(preview_src), mesh.resolve_node(preview_dst))
                            {
                                // Both nodes resolving is only a precondition for requesting a fresh
                                // preview evaluation (done after the map closure); the values are unused.
                                let _ = (n_src, n_dst);
                                trigger_preview = true;
                            }

                            if let Some(eval) = self.preview_link_eval.as_ref() {
                                // The samples start one step in from the source, so
                                // the source node itself anchors the first segment.
                                let mut screen_points = vec![(
                                    projector
                                        .project(Position::new(endpoints[0].1, endpoints[0].0))
                                        .to_pos2(),
                                    snr_color(eval.points.first().map(|(_, snr)| *snr).unwrap_or(0.0)),
                                )];
                                screen_points.extend(eval.points.iter().map(|(geo, snr)| {
                                    (projector.project(*geo).to_pos2(), snr_color(*snr))
                                }));

                                // A dark casing under the dashes keeps them legible
                                // over bright terrain, exactly as real links get.
                                let casing: Vec<(egui::Pos2, egui::Color32)> = screen_points
                                    .iter()
                                    .map(|(pos, _)| (*pos, egui::Color32::from_black_alpha(150)))
                                    .collect();
                                paint_dashed_polyline(
                                    ui.painter(),
                                    &casing,
                                    PREVIEW_LINK_STROKE_WIDTH + 2.0,
                                );
                                paint_dashed_polyline(
                                    ui.painter(),
                                    &screen_points,
                                    PREVIEW_LINK_STROKE_WIDTH,
                                );

                                // Hit-tested against the same 6 px reach as a real
                                // link, and only after them, so an overlapping real
                                // link always wins the hover.
                                if let Some(hover) = hover_pos
                                    && !pointer_over_node
                                {
                                    let distance = screen_points
                                        .windows(2)
                                        .map(|segment| {
                                            distance_point_to_segment(hover, segment[0].0, segment[1].0)
                                        })
                                        .fold(f32::MAX, f32::min);
                                    if distance < 6.0 && distance < closest_link_dist {
                                        new_hovered_link =
                                            Some((preview_src, preview_dst));
                                        hovering_preview_link = true;
                                    }
                                }
                            }
                        }
                    }

                    *hovered_link = if tile_manager_active { None } else { new_hovered_link };
                    self.hovered_link_is_preview = !tile_manager_active && hovering_preview_link;
                    if !pointer_over_node && let Some((src_id, dst_id)) = hovered_link {
                        let l1_link = mesh.directed_link(*src_id, *dst_id);
                        let l2_link = mesh.directed_link(*dst_id, *src_id);

                        let layer_id = egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("link_hover"));
                        if show_map_tooltips {
                            show_tooltip_at_pointer(ui.ctx(), layer_id, egui::Id::new("link_hover_id"), |ui| {
                            ui.style_mut().override_text_style = Some(egui::TextStyle::Monospace);
                            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                            if hovering_preview_link
                                && let (Some(n1), Some(n2)) = (mesh.get_node(*src_id), mesh.get_node(*dst_id))
                            {
                                let dist = crate::engine::terrain::haversine_distance_m(n1.lat, n1.lon, n2.lat, n2.lon);
                                let margin = self
                                    .preview_link_eval
                                    .as_ref()
                                    .and_then(|eval| eval.fade_margin_db())
                                    .unwrap_or(f64::NAN);
                                ui.label(format!("{} -- {}: {:5.1} dB | Dist: {}", n1.name, n2.name, margin, self.unit_system.distance(dist)));
                                ui.label("Not a network link: this pair falls below the viable");
                                ui.label("threshold, so the path is drawn only to show how close");
                                ui.label("the two selected nodes come to connecting.");
                                if advanced {
                                    ui.label("Path colors keep the requested model and reuse cached LiDAR.");
                                }
                            }
                            if let (Some(link), Some(n1), Some(n2)) = (l1_link, mesh.get_node(*src_id), mesh.get_node(*dst_id)) {
                                let dist = crate::engine::terrain::haversine_distance_m(n1.lat, n1.lon, n2.lat, n2.lon);
                                if advanced {
                                    let fort = self.link_display.fortuity_scale.score(dist, link.snr_db);
                                    ui.label(format!("{} -> {}: {:5.1} dB | Dist: {} | Fortuity: {:.2}", n1.name, n2.name, link.snr_db, self.unit_system.distance(dist), fort));
                                } else {
                                    ui.label(format!("{} -> {}: {:5.1} dB | Dist: {}", n1.name, n2.name, link.snr_db, self.unit_system.distance(dist)));
                                }
                            }
                            if let (Some(link), Some(n1), Some(n2)) = (l2_link, mesh.get_node(*dst_id), mesh.get_node(*src_id)) {
                                let dist = crate::engine::terrain::haversine_distance_m(n1.lat, n1.lon, n2.lat, n2.lon);
                                if advanced {
                                    let fort = self.link_display.fortuity_scale.score(dist, link.snr_db);
                                    ui.label(format!("{} -> {}: {:5.1} dB | Dist: {} | Fortuity: {:.2}", n1.name, n2.name, link.snr_db, self.unit_system.distance(dist), fort));
                                } else {
                                    ui.label(format!("{} -> {}: {:5.1} dB | Dist: {}", n1.name, n2.name, link.snr_db, self.unit_system.distance(dist)));
                                }
                            }
                            if effective_link_view_mode == LinkViewMode::ConnectivityPotential {
                                if let Some(value) = connectivity_scores.as_ref().and_then(|scores|scores.link(*src_id,*dst_id)) {
                                    ui.label(format!("Connectivity potential: {:.2} | sides {:.2} / {:.2}",value.score,value.side_a,value.side_b));
                                    ui.label("Cycle-safe two-way connection credits; sides ordered by node ID.");
                                } else { ui.label("Connectivity potential is updating or this pair is not two-way viable."); }
                            }
                        });
                        }

                        // Selecting the provisional link would clear the two-node
                        // selection that produced it, so it would vanish under the
                        // click. It already shows its own fade margin, so a click
                        // simply leaves the selection alone.
                        if response.clicked() && !hovering_preview_link {
                            *selected_link = Some((*src_id, *dst_id));
                            selected_nodes.clear();
                            // Drop the old overlay; the app recomputes it for the new selection
                            // (using resolve_node, so system-profile defaults are merged in).
                            *selected_link_eval = None;
                        }
                    }

                    if let Some((sel_src, sel_dst)) = selected_link
                        && let Some(eval_points) = selected_link_eval {
                            // Shift the overlay to the side of the link's arrow so it's clear which
                            // direction is being shown, instead of sitting centered on the link.
                            let overlay_offset = if let (Some(src), Some(dst)) =
                                (mesh.get_node(*sel_src), mesh.get_node(*sel_dst))
                            {
                                let sp1 = projector.project(Position::new(src.lon, src.lat)).to_pos2();
                                let sp2 = projector.project(Position::new(dst.lon, dst.lat)).to_pos2();
                                let vec = sp2 - sp1;
                                let length = vec.length();
                                if length > 1.0 {
                                    let dir = vec / length;
                                    egui::vec2(-dir.y, dir.x) * LINK_OVERLAY_OFFSET_PX
                                } else {
                                    egui::Vec2::ZERO
                                }
                            } else {
                                egui::Vec2::ZERO
                            };

                            let mut prev_pt: Option<egui::Pos2> = None;
                            for (geo, snr) in eval_points {
                                let pt = projector.project(*geo).to_pos2() + overlay_offset;
                                if let Some(prev) = prev_pt {
                                    ui.painter().line_segment(
                                        [prev, pt],
                                        egui::Stroke::new(LINK_OVERLAY_STROKE_WIDTH, snr_color(*snr)),
                                    );
                                }
                                prev_pt = Some(pt);
                            }
                        }
                } else if *view_mode == ViewMode::Vulnerability {
                    // In vulnerability view, maybe just draw links very faint
                    for link in mesh.links() {
                        if let (Some(src), Some(dst)) = (
                            mesh.get_node(link.source_id),
                            mesh.get_node(link.target_id),
                        ) {
                            let p1 = projector.project(Position::new(src.lon, src.lat));
                            let p2 = projector.project(Position::new(dst.lon, dst.lat));
                            ui.painter().line_segment(
                                [egui::pos2(p1.x, p1.y), egui::pos2(p2.x, p2.y)],
                                egui::Stroke::new(1.0, egui::Color32::from_white_alpha(30)),
                            );
                        }
                    }
                }

                // Independent paths: the best route solid, alternates dashed.
                if let Some(paths) = independent_paths.as_deref() {
                    let colors = [
                        egui::Color32::YELLOW,
                        egui::Color32::CYAN,
                        egui::Color32::GREEN,
                    ];
                    for (i, (_cost, _overlap, path)) in paths.iter().enumerate() {
                        let color = colors[i % colors.len()];
                        let width = if i == 0 { 4.0 } else { 2.0 };
                        let dash_length = if i == 0 { 0.0 } else { 10.0 };

                        for window in path.windows(2) {
                            if let (Some(src), Some(dst)) =
                                (mesh.resolve_node(window[0]), mesh.resolve_node(window[1]))
                            {
                                let p1 =
                                    projector.project(Position::new(src.lon, src.lat));
                                let p2 =
                                    projector.project(Position::new(dst.lon, dst.lat));

                                if dash_length > 0.0 {
                                    // simple dashed line approximation for visual flair
                                    ui.painter().line_segment(
                                        [egui::pos2(p1.x, p1.y), egui::pos2(p2.x, p2.y)],
                                        egui::Stroke::new(width, color.linear_multiply(0.5)),
                                    );
                                } else {
                                    ui.painter().line_segment(
                                        [egui::pos2(p1.x, p1.y), egui::pos2(p2.x, p2.y)],
                                        egui::Stroke::new(width, color),
                                    );
                                }
                            }
                        }
                    }
                }

                // Draw temporary evaluated link profile text and line
                if let Some((src_id, dst_id, loss_cache)) = evaluate_link
                    && let (Some(src), Some(dst)) = (mesh.resolve_node(*src_id), mesh.resolve_node(*dst_id)) {
                        let p1 = projector.project(Position::new(src.lon, src.lat));
                        let p2 = projector.project(Position::new(dst.lon, dst.lat));
                        ui.painter().line_segment(
                            [egui::pos2(p1.x, p1.y), egui::pos2(p2.x, p2.y)],
                            egui::Stroke::new(3.0, egui::Color32::RED),
                        );

                        let mid = egui::pos2((p1.x + p2.x) / 2.0, (p1.y + p2.y) / 2.0);

                        let loss_text = match loss_cache.as_ref() {
                            Some(eval) => format!("Loss: {:.1} dB", eval.path_loss_db),
                            None => "Evaluating...".to_string(),
                        };

                        ui.painter().text(
                            mid,
                            egui::Align2::CENTER_BOTTOM,
                            loss_text,
                            egui::FontId::default(),
                            egui::Color32::WHITE,
                        );
                        let badge = loss_cache
                            .as_ref()
                            .map(|eval| eval.provenance.badge())
                            .unwrap_or_default();
                        if !badge.is_empty() {
                            ui.painter().text(
                                mid,
                                egui::Align2::CENTER_TOP,
                                badge,
                                egui::FontId::proportional(11.0),
                                egui::Color32::LIGHT_GRAY,
                            );
                        }
                    }

                // --- Nodes ---
                let nodes: Vec<_> = mesh.nodes().collect();
                let hop_key = crate::app::hop_distance::active_source(
                    effective_icon_view, effective_merge_mode, selected_nodes,
                ).map(|source| crate::app::hop_distance::HopKey::new(
                    mesh, &self.network_document, source, self.global_snr_threshold,
                ));
                let hop_frame = self.hop_distance_cache.frame(hop_key, mesh, ui.ctx());
                if hop_frame.pending() {
                    ui.painter().text(
                        response.rect.left_top() + egui::vec2(12.0, 12.0),
                        egui::Align2::LEFT_TOP,
                        "Updating hop distances…",
                        egui::FontId::proportional(14.0),
                        egui::Color32::WHITE,
                    );
                }

                let graph_color_key = crate::app::graph_colors::GraphColorKey::for_frame(
                    mesh, &self.network_document, effective_palette,
                    selected_nodes, self.global_snr_threshold,
                );
                let graph_colors = self.graph_color_cache.frame(graph_color_key, mesh, ui.ctx());
                if graph_colors.pending() {
                    ui.painter().text(
                        response.rect.left_top() + egui::vec2(12.0, 12.0),
                        egui::Align2::LEFT_TOP,
                        "Updating connectivity colors…",
                        egui::FontId::proportional(14.0),
                        egui::Color32::WHITE,
                    );
                }

                if effective_palette == EffectivePalette::HarmonicConnectivity && connectivity_scores.is_none() {
                    ui.painter().text(response.rect.left_top()+egui::vec2(12.0,12.0),egui::Align2::LEFT_TOP,"Updating harmonic connectivity…",egui::FontId::proportional(14.0),egui::Color32::WHITE);
                }

                // In Best Unit mode the coverage owner colors identify the nodes, so pips and
                // labels both draw from them. Until a run finishes there are no assignments
                // yet; the nodes queued for the next one take provisional palette slots in the
                // same sorted-ID order the coloring pass walks.
                let best_unit_mode = effective_palette == EffectivePalette::Owners;
                let best_unit_palette = self.best_unit_palette.clone();
                let best_unit_pending_ids: Vec<crate::graph::models::NodeId> = if best_unit_mode {
                    let mut pending: Vec<crate::graph::models::NodeId> = selected_nodes
                        .iter()
                        .filter(|id| { mesh.get_node(**id)
                                .is_some_and(|node| node.enabled && !node.hidden)
                        })
                        .cloned()
                        .collect();
                    if let Some(crate::app::DraggingNodeState { id: dragging_id, .. }) = dragging_node.as_ref()
                        && !selected_nodes.contains(dragging_id)
                        && let Some(node) = mesh.get_node(*dragging_id)
                        && node.enabled
                        && !node.hidden
                    {
                        pending.push(*dragging_id);
                    }
                    pending.sort();
                    pending
                } else {
                    Vec::new()
                };

                let site_finder_range = if effective_palette == EffectivePalette::SiteFinder {
                    let is_visible_only =
                        effective_icon_view == crate::app::NodeIconView::SiteFinderVisible;
                    let mut min_score = f32::MAX;
                    let mut max_score = f32::MIN;
                    let mut score_map = std::collections::HashMap::new();

                    for node in &nodes {
                        if node.hidden
                            || !node.enabled
                            || node.node_type == crate::graph::models::NodeType::Marker
                        {
                            continue;
                        }
                        if is_visible_only {
                            let sp = projector.project(Position::new(node.lon, node.lat));
                            if !response.rect.contains(egui::pos2(sp.x, sp.y)) {
                                continue;
                            }
                        }
                        if let Some(breakdown) = self
                            .site_score_cache
                            .get(effective_icon_view.is_population(), node.id)
                            && breakdown.calculation.is_some()
                        {
                            score_map.insert(node.id, breakdown.score);
                            min_score = min_score.min(breakdown.score);
                            max_score = max_score.max(breakdown.score);
                        }
                    }

                    if !score_map.is_empty() {
                        Some((score_map, min_score, max_score))
                    } else {
                        None
                    }
                } else {
                    None
                };

                for node in &nodes {
                    if !node_visible(node) {
                        continue;
                    }

                    let screen_pos = projector.project(Position::new(node.lon, node.lat));
                    let is_selected = selected_nodes.contains(&node.id);
                    let node_label_offset = if is_selected { 16.0 } else { 14.0 };
                    let best_unit_color = if best_unit_mode {
                        best_unit_node_color(
                            &self.best_unit_node_colors,
                            &best_unit_palette,
                            &best_unit_pending_ids,
                            node.id,
                        )
                    } else {
                        None
                    };

                    let mut color = if !node.enabled {
                        egui::Color32::from_gray(100)
                    } else {
                        egui::Color32::RED
                    };

                    if node.enabled && best_unit_mode {
                        // Nodes that own no coverage (or any node when only one is selected,
                        // since a lone unit is colored by fade margin instead) have no owner
                        // color to show, so they read as unclaimed rather than borrowing a
                        // color that means something else.
                        color = match best_unit_color {
                            Some(owner) => {
                                egui::Color32::from_rgb(owner.r(), owner.g(), owner.b())
                            }
                            None => egui::Color32::from_gray(160),
                        };
                    } else if node.enabled {
                        if effective_palette == EffectivePalette::SiteFinder {
                            if let Some((score_map, min_s, max_s)) = &site_finder_range {
                                if let Some(&score) = score_map.get(&node.id) {
                                    color = score_color(site_score_shade(score, *min_s, *max_s));
                                } else {
                                    color = egui::Color32::from_gray(140);
                                }
                            } else {
                                color = egui::Color32::from_gray(140);
                            }
                        } else {
                            color = if effective_palette == EffectivePalette::HopDistance {
                                hop_frame.color(node.id)
                            } else if effective_palette == EffectivePalette::HarmonicConnectivity {
                                connectivity_scores.as_ref().and_then(|scores|scores.normalized_node(node.id)).map_or(egui::Color32::from_gray(140), score_color)
                            } else {
                                graph_colors.color(node.id)
                            };
                        }
                    }

                    if node.node_type == crate::graph::models::NodeType::Marker {
                        let bg_color = egui::Color32::from_rgb(40, 40, 40);
                        ui.painter().circle_filled(
                            egui::pos2(screen_pos.x, screen_pos.y),
                            6.0,
                            bg_color,
                        );
                        ui.painter().circle_stroke(
                            egui::pos2(screen_pos.x, screen_pos.y),
                            7.0,
                            egui::Stroke::new(1.0, egui::Color32::WHITE),
                        );
                        // Marker icon will be drawn here if applicable
                        if let Some(icon) = node.marker_icon {
                            let icon_text = icon.icon_text();
                            let galley = ui.painter().layout_no_wrap(
                                icon_text.to_string(),
                                egui::FontId::proportional(10.0),
                                egui::Color32::WHITE,
                            );
                            let text_pos = egui::pos2(
                                screen_pos.x - galley.size().x / 2.0,
                                screen_pos.y - galley.size().y / 2.0,
                            );
                            ui.painter().galley(text_pos, galley, egui::Color32::WHITE);
                        }
                    } else {
                        let radius = if is_selected { 8.0 } else { 6.0 };
                        let outline_width = if is_selected { 2.5 } else { 1.0 };
                        let work = node_work.status(&node.id);

                        if let Some(status) = work {
                            // A busy node is drawn as a ring rather than a
                            // disc, so it reads as "no answer yet" instead of
                            // an answer that happens to be empty.
                            draw_busy_donut(
                                ui,
                                egui::pos2(screen_pos.x, screen_pos.y),
                                radius,
                                color,
                                status,
                            );
                        } else {
                            ui.painter().circle_filled(
                                egui::pos2(screen_pos.x, screen_pos.y),
                                radius,
                                color,
                            );
                            ui.painter().circle_stroke(
                                egui::pos2(screen_pos.x, screen_pos.y),
                                radius + 1.0,
                                egui::Stroke::new(outline_width, egui::Color32::BLACK),
                            );
                        }

                        // Draw Vulnerability Halos
                        if *view_mode == ViewMode::Vulnerability && node.enabled
                            && let Some(&score) = centrality_cache.get(&node.id)
                                && score > 0 {
                                    let halo_radius = radius + (score as f32) * 2.0;
                                    ui.painter().circle_filled(
                                        egui::pos2(screen_pos.x, screen_pos.y),
                                        halo_radius,
                                        egui::Color32::from_rgba_unmultiplied(255, 100, 0, 100),
                                    );
                                }
                    }

                    // Optional group badge ring around the node marker.
                    if let Some(rgba) = node
                        .groups
                        .iter()
                        .filter_map(|gid| mesh.get_group(gid).and_then(|g| g.color))
                        .next()
                    {
                        let base_radius = if node.node_type == crate::graph::models::NodeType::Marker {
                            7.0
                        } else if is_selected {
                            9.0
                        } else {
                            7.0
                        };
                        let ring_color = egui::Color32::from_rgba_unmultiplied(
                            rgba[0], rgba[1], rgba[2], rgba[3],
                        );
                        ui.painter().circle_stroke(
                            egui::pos2(screen_pos.x, screen_pos.y),
                            base_radius + 2.5,
                            egui::Stroke::new(2.0, ring_color),
                        );
                    }

                    // Draw Node Names
                    if self.node_name_view != NodeNameView::IconOnly {
                        let display_name = if self.node_name_view == NodeNameView::FullNames {
                            node.active_name().to_string()
                        } else {
                            node.short_string(&self.shortname)
                        };

                        let mut text_color = egui::Color32::WHITE;
                        let bg_color = if let Some(color) = best_unit_color {
                            text_color = crate::app::ui::label_text_color(color);
                            color
                        } else {
                            egui::Color32::from_black_alpha(180)
                        };

                        let font_id = egui::FontId::proportional(12.0);
                        let galley = ui.painter().layout_no_wrap(
                            display_name.to_string(),
                            font_id,
                            text_color,
                        );

                        let label_offset = if node.node_type == crate::graph::models::NodeType::Marker {
                            14.0
                        } else {
                            node_label_offset
                        };
                        let text_rect = egui::Rect::from_center_size(
                            egui::pos2(screen_pos.x, screen_pos.y + label_offset),
                            galley.size()
                        );

                        ui.painter().rect_filled(
                            text_rect.expand(2.0),
                            2.0,
                            bg_color
                        );

                        ui.painter().galley(
                            text_rect.left_top(),
                            galley,
                            text_color
                        );
                    }

                    if let Some(status) = node_work.status(&node.id) {
                        // Below the name when there is one, so the two do not
                        // overlap on a dense map.
                        let named = self.node_name_view != NodeNameView::IconOnly;
                        let offset = if named {
                            node_label_offset + 12.0
                        } else {
                            12.0
                        };
                        draw_work_badge(
                            ui,
                            egui::pos2(screen_pos.x, screen_pos.y),
                            offset,
                            status,
                        );
                    }
                }

                // --- Node Range Circles ---
                // Concentric distance circles configured per-node.
                for node in &nodes {
                    if node.hidden {
                        continue;
                    }
                    let Some(ref cfg) = node.range_circles else {
                        continue;
                    };
                    if cfg.spacing_m <= 0.0 || cfg.max_distance_m <= 0.0 {
                        continue;
                    }

                    const RANGE_CIRCLE_SEGMENTS: usize = 256;

                    let fill_color = egui::Color32::from_rgba_unmultiplied(
                        cfg.color[0],
                        cfg.color[1],
                        cfg.color[2],
                        cfg.color[3],
                    );
                    let outline_color = egui::Color32::from_rgba_unmultiplied(
                        cfg.outline_color[0],
                        cfg.outline_color[1],
                        cfg.outline_color[2],
                        cfg.outline_color[3],
                    );

                    let mut r = cfg.spacing_m;
                    while r <= cfg.max_distance_m + 1e-3 {
                        let mut screen_points = Vec::with_capacity(RANGE_CIRCLE_SEGMENTS);
                        for i in 0..RANGE_CIRCLE_SEGMENTS {
                            let theta =
                                (i as f64) / (RANGE_CIRCLE_SEGMENTS as f64) * std::f64::consts::TAU;
                            let (pt_lat, pt_lon) = crate::engine::terrain::geodesic_destination(
                                node.lat,
                                node.lon,
                                theta,
                                r,
                            );
                            let pt_screen = projector.project(Position::new(pt_lon, pt_lat));
                            screen_points.push(egui::pos2(pt_screen.x, pt_screen.y));
                        }

                        // Outer contrasting outline
                        if cfg.outline_width > 0.0 {
                            ui.painter().add(egui::Shape::closed_line(
                                screen_points.clone(),
                                egui::Stroke::new(cfg.outline_width, outline_color),
                            ));
                        }
                        // Inner circle line with chosen color
                        if cfg.line_width > 0.0 {
                            ui.painter().add(egui::Shape::closed_line(
                                screen_points,
                                egui::Stroke::new(cfg.line_width, fill_color),
                            ));
                        }

                        let label_opt = cfg
                            .distance_labels
                            .format_distance_in(r, self.unit_system.prefers_feet());

                        if let Some(label_text) = label_opt {
                            let (top_lat, top_lon) = crate::engine::terrain::geodesic_destination(
                                node.lat,
                                node.lon,
                                0.0,
                                r,
                            );
                            let top_screen = projector.project(Position::new(top_lon, top_lat));
                            let label_pos = egui::pos2(top_screen.x, top_screen.y - 3.0);
                            let font_id = egui::FontId::proportional(cfg.text_size.max(6.0));

                            if cfg.outline_width > 0.0 {
                                let outline_r = (cfg.outline_width * 0.5).clamp(0.5, 8.0);
                                let steps = (outline_r.ceil() as usize).max(1);
                                for step in 1..=steps {
                                    let r = (step as f32 / steps as f32) * outline_r;
                                    let num_samples = 8 * step;
                                    for i in 0..num_samples {
                                        let angle =
                                            (i as f32 / num_samples as f32) * std::f32::consts::TAU;
                                        let offset = egui::vec2(angle.cos() * r, angle.sin() * r);
                                        ui.painter().text(
                                            label_pos + offset,
                                            egui::Align2::CENTER_BOTTOM,
                                            &label_text,
                                            font_id.clone(),
                                            outline_color,
                                        );
                                    }
                                }
                            }
                            ui.painter().text(
                                label_pos,
                                egui::Align2::CENTER_BOTTOM,
                                label_text,
                                font_id,
                                fill_color,
                            );
                        }

                        r += cfg.spacing_m;
                    }
                }

                // --- Coverage Range Rings for Selected Nodes ---
                // For each selected node, draw a ring at its max coverage test distance.
                // Where rings from multiple selected nodes overlap, only the outer
                // (union) boundary gets the thick black+white glow treatment; the
                // arcs that fall inside another selected node's ring are drawn as
                // faint thin lines, producing a Venn-diagram-like overlap.
                // The ring geometry (including the union/overlap split) is cached by
                // `range_ring_cache`, keyed on node positions and ranges.
                if !selected_nodes.is_empty() {
                    let mut key_nodes = Vec::new();
                    for node in &nodes {
                        if node.hidden || !selected_nodes.contains(&node.id) {
                            continue;
                        }
                        let range_m = node.coverage_range_m.unwrap_or(self.coverage_range_m);
                        if range_m <= 0.0 {
                            continue;
                        }
                        key_nodes.push(crate::app::range_rings::RangeRingNodeKey {
                            id: node.id,
                            lat_bits: node.lat.to_bits(),
                            lon_bits: node.lon.to_bits(),
                            range_bits: range_m.to_bits(),
                            label: node.active_name().to_string(),
                        });
                    }

                    if !key_nodes.is_empty() {
                        let key = crate::app::range_rings::RangeRingGeomKey {
                            default_range_bits: self.coverage_range_m.to_bits(),
                            nodes: key_nodes,
                        };
                        let rings = self.range_ring_cache.get_or_update(key);

                        let glow_black = egui::Color32::from_black_alpha(70);
                        let core_black = egui::Color32::BLACK;
                        let faint_color = egui::Color32::from_rgba_unmultiplied(128, 128, 128, 140);

                        for ring in rings {
                            for chain in &ring.outer_chains {
                                if chain.len() >= 2 {
                                    let screen: Vec<egui::Pos2> = chain
                                        .iter()
                                        .map(|&(lat, lon)| projector.project(Position::new(lon, lat)).to_pos2())
                                        .collect();
                                    ui.painter().add(egui::Shape::line(screen.clone(), egui::Stroke::new(3.0, glow_black)));
                                    ui.painter().add(egui::Shape::line(screen, egui::Stroke::new(0.75, core_black)));
                                }
                            }
                            for chain in &ring.faint_chains {
                                if chain.len() >= 2 {
                                    let screen: Vec<egui::Pos2> = chain
                                        .iter()
                                        .map(|&(lat, lon)| projector.project(Position::new(lon, lat)).to_pos2())
                                        .collect();
                                    ui.painter().add(egui::Shape::line(screen, egui::Stroke::new(0.5, faint_color)));
                                }
                            }
                        }

                        // Hover tooltip: report which node a ring belongs to and its
                        // coverage test distance, e.g. "Node 1 - 5km limit".
                        if let Some(hover) = response.hover_pos() {
                            const HOVER_THRESHOLD_PX: f32 = 6.0;
                            let mut best: Option<(f32, &crate::app::range_rings::GeographicRing)> = None;
                            for ring in rings {
                                let n = ring.points.len();
                                for i in 0..n {
                                    let p0 = projector.project(Position::new(ring.points[i].1, ring.points[i].0)).to_pos2();
                                    let p1 = projector.project(Position::new(ring.points[(i + 1) % n].1, ring.points[(i + 1) % n].0)).to_pos2();
                                    let seg = p1 - p0;
                                    let len_sq = seg.length_sq();
                                    let t = if len_sq > 0.0 {
                                        ((hover - p0).dot(seg) / len_sq).clamp(0.0, 1.0)
                                    } else {
                                        0.0
                                    };
                                    let closest = p0 + seg * t;
                                    let dist = (hover - closest).length();
                                    if dist < HOVER_THRESHOLD_PX && best.as_ref().is_none_or(|(bd, _)| dist < *bd) {
                                        best = Some((dist, ring));
                                    }
                                }
                            }

                            if let Some((_, ring)) = best {
                                let distance_label = self.unit_system.distance(ring.range_m);
                                let layer_id = egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("coverage_ring_hover"));
                                if !pointer_over_node && show_map_tooltips {
                                    show_tooltip_at_pointer(ui.ctx(), layer_id, egui::Id::new("coverage_ring_hover_id"), |ui| {
                                        ui.label(format!("{} - {} check range", ring.label, distance_label));
                                        ui.label("Note: This is the range we're checking, not the max range of the radio.");
                                    });
                                }
                            }
                        }
                    }
                }

                // --- Tile Manager Mode ---
                // Drawn over the network layers: in this mode the tiles are the
                // subject, and they are what a click acts on.
                if tile_manager_active {
                    self.tile_manager.sync(terrain_manager, ui.ctx());
                    crate::app::ui::tile_manager::draw_and_handle_clicks(
                        &mut self.tile_manager,
                        ui,
                        response,
                        projector,
                    );
                }

                let is_primary_down = ui.input(|i| i.pointer.button_down(egui::PointerButton::Primary));
                let ruler_edit = ruler::edit(
                    ui, response, projector, ruler_points, ruler_anchor_press,
                    !tile_manager_active && !packet_picker_active,
                );
                let ruler_consumed_pointer = ruler_edit != ruler::Edit::None;
                ruler_profile_refresh |= ruler_edit == ruler::Edit::Changed;
                ruler::paint(ui.painter(), projector, ruler_points, self.unit_system);

                // Shift+drag moves a node (plain drag pans the map). The node is moved live in the
                // mesh; a (GPU) coverage preview is requested only when it enters a new coverage hex, and
                // the full recalculation (with the start position, for undo) runs on release.
                let (has_shift, has_ctrl) = ui.input(|i| (i.modifiers.shift, i.modifiers.ctrl));
                // Nodes are not draggable in Tile Manager mode: nothing about a
                // node responds to the pointer while tiles own it.
                let is_dragging = node_access.edit_nodes
                    && !tile_manager_active
                    && !packet_picker_active
                    && is_primary_down
                    && !ruler_consumed_pointer
                    && (dragging_node.is_some() || (has_shift && !has_ctrl && lasso_points.is_none()));

                if is_dragging {
                    if let Some(pos) = ui.input(|i| i.pointer.latest_pos()) {
                        let pointer_vec2 = pos.to_vec2();
                        if dragging_node.is_none()
                            && let Some(press) = ui.input(|i| i.pointer.press_origin())
                            && response.is_pointer_button_down_on()
                            && let Some(node) = nearest_map_node(
                                mesh.nodes().filter(|node| node_visible(node)), projector, press, 20.0,
                            ) {
                                    // The coverage on screen was computed for this node where it
                                    // started, if it is part of a finished run. Previews wait until
                                    // the node leaves that cell.
                                    let visible = (drag_has_visible_coverage
                                        && selected_nodes.contains(&node.id))
                                    .then_some((node.lat, node.lon));
                                    *dragging_node = Some(crate::app::DraggingNodeState {
                                        id: node.id,
                                        start_lat: node.lat,
                                        start_lon: node.lon,
                                        last_hex: None,
                                        preview: crate::app::drag_preview::DragPreview::starting_on(
                                            visible,
                                        ),
                                    });
                        }

                        if let Some(crate::app::DraggingNodeState {
                            id,
                            last_hex,
                            preview,
                            ..
                        }) = dragging_node.as_mut()
                        {
                            let geo_pos = projector.unproject(pointer_vec2);
                            if let Some(mut n) = mesh.get_node(*id).cloned()
                                && ((n.lat - geo_pos.y()).abs() > 1e-6 || (n.lon - geo_pos.x()).abs() > 1e-6) {
                                    n.lat = geo_pos.y();
                                    n.lon = geo_pos.x();

                                    let hex_res_m = self.coverage_hex_resolution_m.max(10.0);
                                    let current_hex =
                                        crate::engine::site_finder::latlon_to_hex_global(
                                            n.lat,
                                            n.lon,
                                            hex_res_m,
                                        );

                                    if last_hex.as_ref() != Some(&current_hex) {
                                        *last_hex = Some(current_hex);
                                        trigger_preview = true;
                                    }
                                    if preview.needs_preview((n.lat, n.lon), drag_cell_m) {
                                        trigger_coverage_preview = true;
                                    }

                                    mesh.update_node(*id, n);
                                }
                        }
                    }
                } else {
                    if let Some(drag) = dragging_node.take() && node_access.edit_nodes {
                        recalc_after_drag = Some((drag.id, drag.start_lat, drag.start_lon));
                    }
                }

                // --- Lasso Selection Interaction & Drawing ---
                // Ctrl+drag draws a screen-space polygon (points thinned to 2 px); on release it
                // selects nodes (or tiles, in Tile Manager mode) inside it, Shift appending.
                if lasso_points.is_none() {
                    if has_ctrl && is_primary_down && dragging_node.is_none()
                        && !ruler_consumed_pointer && !packet_picker_active
                        && response.is_pointer_button_down_on()
                        && let Some(pos) = ui.input(|i| i.pointer.press_origin()) {
                            *lasso_points = Some(vec![pos]);
                        }
                } else {
                    if is_primary_down {
                        if let Some(points) = lasso_points.as_mut()
                            && let Some(pos) = ui.input(|i| i.pointer.latest_pos()) {
                                let should_push = match points.last() {
                                    Some(&last_pt) => (last_pt - pos).length() > 2.0,
                                    None => true,
                                };
                                if should_push {
                                    points.push(pos);
                                }
                            }
                    } else {
                        if let Some(points) = lasso_points.take()
                            && points.len() >= 3 {
                                let append = ui.input(|i| i.modifiers.shift);
                                if tile_manager_active {
                                    self.tile_manager.select_in_polygon(points, append, projector);
                                    // The highlight is painted from a selection
                                    // this frame's draw pass has already missed.
                                    ui.ctx().request_repaint();
                                } else {
                                    if !append {
                                        selected_nodes.clear();
                                    }
                                    for node in mesh.nodes().filter(|node| node_visible(node)) {
                                        let screen_pos = projector.project(Position::new(node.lon, node.lat)).to_pos2();
                                        if is_point_in_polygon(screen_pos, &points) {
                                            selected_nodes.insert(node.id);
                                        }
                                    }
                                    if show_amateur_overlay {
                                        let geographic_polygon = points
                                            .iter()
                                            .map(|point| {
                                                let position = projector.unproject(point.to_vec2());
                                                (position.y(), position.x())
                                            })
                                            .collect();
                                        amateur_lasso_request =
                                            Some((geographic_polygon, append));
                                    }
                                }
                            }
                    }
                }

                if let Some(points) = lasso_points.as_ref()
                    && points.len() >= 2 {
                        let stroke = egui::Stroke::new(2.0, egui::Color32::from_rgb(0, 191, 255));
                        if points.len() >= 3 {
                            ui.painter().add(egui::Shape::convex_polygon(
                                points.clone(),
                                egui::Color32::from_rgba_unmultiplied(0, 191, 255, 30),
                                egui::Stroke::NONE,
                            ));
                            ui.painter().add(egui::Shape::closed_line(
                                points.clone(),
                                stroke,
                            ));
                        } else {
                            ui.painter().line_segment([points[0], points[1]], stroke);
                        }
                    }

                // Packet Delivery interactive origin pick / target pick / circle drawing.
                if !tile_manager_active
                    && packet_delivery_interaction
                        != crate::app::packet_delivery::PacketMapInteraction::None
                    && ui.input(|i| i.key_pressed(egui::Key::Escape))
                {
                    packet_cancel_interaction_request = true;
                }

                let mut live_preview_circle: Option<(f64, f64, f64)> = None;
                if !tile_manager_active
                    && !packet_cancel_interaction_request
                    && !ruler_consumed_pointer
                    && !has_ctrl
                    && packet_delivery_interaction
                        != crate::app::packet_delivery::PacketMapInteraction::None
                {
                    use crate::app::packet_delivery::PacketMapInteraction;
                    match packet_delivery_interaction {
                        PacketMapInteraction::None => {}
                        PacketMapInteraction::PickOrigin => {
                            if response.clicked()
                                && let Some(pos) = response.interact_pointer_pos()
                            {
                                let geo = projector.unproject(pos.to_vec2());
                                packet_pick_origin_request = Some((geo.y(), geo.x()));
                            }
                        }
                        PacketMapInteraction::PickTargetPoint => {
                            if response.clicked()
                                && let Some(pos) = response.interact_pointer_pos()
                            {
                                let geo = projector.unproject(pos.to_vec2());
                                packet_pick_target_request = Some((geo.y(), geo.x()));
                            }
                        }
                        PacketMapInteraction::DrawTargetCircle { center, dragging } => {
                            let pointer_pos = ui.input(|i| i.pointer.latest_pos());
                            match (center, dragging) {
                                (None, _) => {
                                    if response.is_pointer_button_down_on()
                                        && is_primary_down
                                        && let Some(press) = ui.input(|i| i.pointer.press_origin())
                                        && let Some(latest) = pointer_pos
                                    {
                                        let c_geo = projector.unproject(press.to_vec2());
                                        let c_lat = c_geo.y();
                                        let c_lon = c_geo.x();
                                        if (latest - press).length() >= 8.0 {
                                            let e_geo = projector.unproject(latest.to_vec2());
                                            let r_m = crate::engine::terrain::haversine_distance_m(
                                                c_lat,
                                                c_lon,
                                                e_geo.y(),
                                                e_geo.x(),
                                            )
                                            .clamp(50.0, 200_000.0);
                                            packet_draw_circle_state_request = Some(
                                                PacketMapInteraction::DrawTargetCircle {
                                                    center: Some((c_lat, c_lon)),
                                                    dragging: true,
                                                },
                                            );
                                            live_preview_circle = Some((c_lat, c_lon, r_m));
                                        }
                                    } else if response.clicked()
                                        && let Some(pos) = response.interact_pointer_pos()
                                    {
                                        let c_geo = projector.unproject(pos.to_vec2());
                                        let (c_lat, c_lon) = (c_geo.y(), c_geo.x());
                                        packet_draw_circle_state_request = Some(
                                            PacketMapInteraction::DrawTargetCircle {
                                                center: Some((c_lat, c_lon)),
                                                dragging: false,
                                            },
                                        );
                                        live_preview_circle =
                                            Some((c_lat, c_lon, packet_circle_default_radius));
                                    }
                                }
                                (Some((c_lat, c_lon)), true) => {
                                    if is_primary_down && let Some(latest) = pointer_pos {
                                        let e_geo = projector.unproject(latest.to_vec2());
                                        let r_m = crate::engine::terrain::haversine_distance_m(
                                            c_lat,
                                            c_lon,
                                            e_geo.y(),
                                            e_geo.x(),
                                        )
                                        .clamp(50.0, 200_000.0);
                                        live_preview_circle = Some((c_lat, c_lon, r_m));
                                    } else if !is_primary_down {
                                        let r_m = pointer_pos
                                            .map(|latest| {
                                                let e_geo = projector.unproject(latest.to_vec2());
                                                crate::engine::terrain::haversine_distance_m(
                                                    c_lat,
                                                    c_lon,
                                                    e_geo.y(),
                                                    e_geo.x(),
                                                )
                                                .clamp(50.0, 200_000.0)
                                            })
                                            .unwrap_or(packet_circle_default_radius);
                                        packet_draw_circle_finish_request =
                                            Some((c_lat, c_lon, r_m));
                                    }
                                }
                                (Some((c_lat, c_lon)), false) => {
                                    if let Some(hover) = pointer_pos {
                                        let e_geo = projector.unproject(hover.to_vec2());
                                        let r_m = crate::engine::terrain::haversine_distance_m(
                                            c_lat,
                                            c_lon,
                                            e_geo.y(),
                                            e_geo.x(),
                                        )
                                        .clamp(50.0, 200_000.0);
                                        live_preview_circle = Some((c_lat, c_lon, r_m));
                                        if response.clicked()
                                            && let Some(click_pos) =
                                                response.interact_pointer_pos()
                                        {
                                            let f_geo = projector.unproject(click_pos.to_vec2());
                                            let f_r =
                                                crate::engine::terrain::haversine_distance_m(
                                                    c_lat,
                                                    c_lon,
                                                    f_geo.y(),
                                                    f_geo.x(),
                                                )
                                                .clamp(50.0, 200_000.0);
                                            packet_draw_circle_finish_request =
                                                Some((c_lat, c_lon, f_r));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // Tile Manager mode has already consumed this click for a tile:
                // nodes, links, markers and Site Finder cells are all inert.
                if !tile_manager_active
                    && packet_delivery_interaction
                        == crate::app::packet_delivery::PacketMapInteraction::None
                    && response.clicked() && !ui.input(|i| i.modifiers.shift)
                    && !ruler_consumed_pointer
                    && let Some(pos) = response.interact_pointer_pos() {
                        if let Some(id) = nearest_map_node(
                            mesh.nodes().filter(|node| node_visible(node)), projector, pos, 10.0,
                        ).map(|node| node.id) {
                            *evaluate_link = None;
                            *selected_link = None;
                            *selected_link_eval = None;
                            if ui.input(|i| i.modifiers.ctrl) {
                                if selected_nodes.contains(&id) {
                                    selected_nodes.remove(&id);
                                } else {
                                    selected_nodes.insert(id);
                                }
                            } else {
                                if node_access.edit_nodes && selected_nodes.contains(&id) && selected_nodes.len() == 1 {
                                    *editing_node =
                                        mesh.get_node(id).map(|n| (id, n.clone(), n.clone()));
                                } else {
                                    selected_nodes.clear();
                                    selected_nodes.insert(id);
                                }
                            }
                        } else if let Some(marker) = hovered_amateur_marker {
                            *evaluate_link = None;
                            *selected_link = None;
                            *selected_link_eval = None;
                            selected_nodes.clear();
                            *editing_node = None;
                            if let Some(license) = marker.single.clone() {
                                amateur_license_click = Some((
                                    license,
                                    ui.input(|i| i.modifiers.ctrl),
                                ));
                            } else {
                                amateur_marker_request = Some((marker.clone(), memory.zoom()));
                            }
                        } else {
                            if !response.dragged() && site_hover.apply_map_click(hovered_link.is_some(), &mut self.highlighted_site) {
                                refresh_selected_site = true;
                                // Site Finder hit-testing is geometric rather
                                // than widget-based, preserving reverse paint order.
                                // Clicking the provisional link must not clear the
                                // selection that keeps it on screen.
                                if !self.hovered_link_is_preview {
                                    selected_nodes.clear();
                                }
                                *editing_node = None;
                                if hovered_link.is_none() {
                                    *selected_link = None;
                                    *selected_link_eval = None;
                                    *evaluate_link = None;
                                }
                                if !ruler_points.is_empty()
                                    && site_hover.is_empty_map(hovered_link.is_some())
                                {
                                    let geo_pos = projector.unproject(pos.to_vec2());
                                    ruler_points.push((geo_pos.y(), geo_pos.x()));
                                    ruler_profile_refresh = true;
                                }
                                self.selected_download_id = None;
                                self.selected_download_bounds = None;
                                if site_hover.is_empty_map(hovered_link.is_some()) {
                                    clear_amateur_selection = true;
                                }
                            }
                        }
                    }

                let pointer_pos = ui.input(|i| i.pointer.interact_pos());
                if let Some(node) = hovered_node.and_then(|id| mesh.get_node(id))
                    && show_map_tooltips
                {
                    let tooltip_id = egui::Id::new("node_hover");
                    let layer = egui::LayerId::new(egui::Order::Tooltip, tooltip_id);
                    show_tooltip_at_pointer(ui.ctx(), layer, tooltip_id.with("card"), |ui| {
                        detail_rows::layout(ui, 320.0);
                        node_tooltip::identity(
                            ui, mesh, node, &self.shortname, self.unit_system, self.coverage_range_m,
                        );
                        if node.node_type == crate::graph::models::NodeType::Marker {
                            detail_rows::section(ui, "Node score");
                            ui.label("Scores apply to radio nodes");
                        } else if !node.enabled {
                            detail_rows::section(ui, "Node score");
                            ui.label("Score unavailable for disabled radios");
                        } else {
                            match effective_palette {
                                EffectivePalette::Connectivity => node_tooltip::connectivity_health(
                                    ui, mesh, node.id, &graph_colors, self.global_snr_threshold,
                                ),
                                EffectivePalette::HarmonicConnectivity => {
                                    node_tooltip::harmonic_connectivity(ui, connectivity_scores.as_deref(), node.id);
                                }
                                EffectivePalette::HopDistance => node_tooltip::hop_distance(
                                    ui, mesh, &hop_frame, node.id, self.global_snr_threshold,
                                ),
                                EffectivePalette::SiteFinder => {
                                    let rank = site_finder_range.as_ref().and_then(|(scores, _, _)| {
                                        let score = scores.get(&node.id)?;
                                        let higher = scores.values().filter(|other| *other > score).count();
                                        Some((higher + 1, scores.len()))
                                    });
                                    node_tooltip::site_score(
                                        ui,
                                        effective_icon_view,
                                        self.site_score_cache
                                            .get(effective_icon_view.is_population(), node.id),
                                        rank,
                                    );
                                }
                                EffectivePalette::Owners => node_tooltip::coverage_owner(
                                    ui, effective_merge_mode,
                                    self.best_unit_node_colors.contains_key(&node.id),
                                    best_unit_pending_ids.binary_search(&node.id).is_ok(),
                                ),
                            }
                        }
                    });
                }

                if context_menu_requested {
                    // Right-clicking a node outside the current selection
                    // retargets the selection onto that node, matching the
                    // left-click convention; right-clicking a node that is
                    // already selected leaves the whole selection intact so the
                    // menu can act on all of it.
                    let target_node = if keyboard_menu {
                        nearest_map_node(mesh.nodes().filter(|node| node_visible(node)), projector, response.rect.center(), 10.0).map(|node| node.id)
                    } else { hovered_node };
                    if let Some(id) = target_node.as_ref()
                        && !selected_nodes.contains(id)
                    {
                        selected_nodes.clear();
                        selected_nodes.insert(*id);
                    }
                    self.context_menu_target_node = target_node;
                    self.context_menu_target_link = if keyboard_menu { None } else { *hovered_link };
                    self.context_menu_target_link_is_preview = self.hovered_link_is_preview;
                    site_hover.capture_menu(
                        &mut self.context_menu_target_result, &mut self.context_menu_site_pending,
                    );
                    self.context_menu_pointer_pos = if keyboard_menu { Some(response.rect.center()) } else { pointer_pos };
                    self.context_menu_location = target_node
                        .and_then(|id| mesh.get_node(id))
                        .map(|node| Position::new(node.lon, node.lat))
                        .or_else(|| self.context_menu_pointer_pos.map(|pos| projector.unproject(pos.to_vec2())));
                    self.context_menu_hovered_coverage.capture(coverage_source,coverage_cells,coverage_lookup);
                }

                if !tile_manager_active {
                let mut menu = egui::Popup::context_menu(response);
                if keyboard_menu {
                    menu = menu.open_memory(egui::SetOpenCommand::Bool(true));
                }
                if let Some(anchor) = self.context_menu_pointer_pos {
                    menu = menu.at_position(anchor);
                }
                let mut packet_menu_hover = None;
                if let Some(menu) = menu.show(|ui| {
                    if let Some(point) = self.context_menu_location {
                        super::google_maps_menu_item(ui, point);
                        ui.separator();
                    }

                    // Everything the node section of the menu acts on: the whole
                    // selection when the right-clicked node belongs to it,
                    // otherwise just that node. Built here rather than every
                    // frame, and sorted so the batch order is stable.
                    let context_menu_nodes: Vec<crate::graph::models::NodeId> =
                        match self.context_menu_target_node.as_ref() {
                            Some(id) if selected_nodes.contains(id) && selected_nodes.len() > 1 => {
                                let mut ids: Vec<crate::graph::models::NodeId> = selected_nodes.iter().copied().collect();
                                ids.sort();
                                ids
                            }
                            Some(id) if mesh.get_node(*id).is_some() => vec![*id],
                            _ => Vec::new(),
                        };

                    if !context_menu_nodes.is_empty() {
                        use crate::app::ui::windows::NodeMenuRequest;
                        match crate::app::ui::windows::node_context_menu_items(
                            ui,
                            mesh,
                            &context_menu_nodes,
                            node_access,
                        ) {
                            Some(NodeMenuRequest::Edit(ids)) => edit_nodes_request = Some(ids),
                            Some(NodeMenuRequest::Duplicate(id)) => {
                                if let Some(node) = mesh.get_node(id) {
                                    let screen_pos =
                                        projector.project(Position::new(node.lon, node.lat));
                                    let new_screen_pos = screen_pos
                                        + egui::vec2(response.rect.width() * 0.1, 0.0);
                                    let new_geo_pos = projector.unproject(new_screen_pos);
                                    duplicate_node_request = Some((node.clone(), new_geo_pos));
                                }
                            }
                            Some(NodeMenuRequest::SetHidden(ids, hidden)) => {
                                set_hidden_request = Some((ids, hidden))
                            }
                            Some(NodeMenuRequest::SetEnabled(ids, enabled)) => {
                                set_enabled_request = Some((ids, enabled))
                            }
                            Some(NodeMenuRequest::Delete(ids)) => {
                                remove_nodes_request = Some(ids)
                            }
                            Some(
                                request @ (NodeMenuRequest::ShowIndependentPaths(..)
                                | NodeMenuRequest::ToggleGroup(..)
                                | NodeMenuRequest::RemoveFromAllGroups(..)
                                | NodeMenuRequest::OpenGroupsManager),
                            ) => node_menu_request = Some(request),
                            None => {}
                        }
                        ui.separator();
                    }

                    if advanced {
                    if self.independent_paths.pinned().is_some()
                        && ui
                            .button("Clear Independent Paths")
                            .on_hover_text("Stop drawing the pinned independent paths.")
                            .clicked()
                    {
                        self.independent_paths.unpin();
                        ui.close();
                    }

                    if let Some(node_id) = self.context_menu_target_node
                        && ui
                            .button("Show Neighbors")
                            .on_hover_text(
                                "Temporarily hide every node without a viable link to this node in either direction.",
                            )
                            .clicked()
                    {
                        show_neighbors_request = Some(node_id);
                        ui.close();
                    }
                    if self.neighbor_filter.is_some()
                        && ui
                            .button("Show All Nodes")
                            .on_hover_text("Clear the temporary neighbor filter and restore every visible node.")
                            .clicked()
                    {
                        clear_neighbor_filter_request = true;
                        ui.close();
                    }
                    if selected_nodes.len() == 2
                        && ui
                            .add_enabled(route_graph_blocker.is_none(), egui::Button::new("Find Best 5 Routes"))
                            .on_hover_text(
                                "Open route search for the two selected nodes and choose fewer links or higher reliability.",
                            )
                            .on_disabled_hover_text(route_graph_blocker.unwrap_or_default())
                            .clicked()
                    {
                        best_paths_request = true;
                        ui.close();
                    }
                    if selected_nodes.len() == 2
                        && ui.button("Propose Repeater Chain")
                            .on_hover_text("Search a bounded corridor for allowed repeater sites with modeled radio hops, then preview before adding nodes.")
                            .clicked()
                    {
                        repeater_path_request = true;
                        ui.close();
                    }
                    if let Some(node_id) = self.context_menu_target_node {
                        match packet_menu::show(ui, true, &mut packet_menu_hover) {
                            Some(packet_menu::Action::Origin) => {
                                packet_pick_origin_node_request = Some(node_id);
                            }
                            Some(packet_menu::Action::Target) => {
                                packet_pick_target_node_request = Some(node_id);
                            }
                            _ => {}
                        }
                    }
                    if self.context_menu_target_node.is_some() {
                        ui.separator();
                    }
                    }

                    if self.context_menu_site_pending {
                        ui.label("Site lookup updating — reopen this menu when ready.");
                    }
                    let context_menu_on_empty_space = !self.context_menu_site_pending
                        && self.context_menu_target_node.is_none()
                        && self.context_menu_target_link.is_none()
                        && self.context_menu_target_result.is_none();
                    if context_menu_on_empty_space
                        && let Some(pos) = self.context_menu_pointer_pos
                    {
                        let geo_pos = projector.unproject(pos.to_vec2());
                        let label = if ruler_points.is_empty() {
                            "Start Ruler Here"
                        } else {
                            "Add Ruler Point Here"
                        };
                        if ui
                            .button(label)
                            .on_hover_text("Start or extend a multi-point distance measurement.")
                            .clicked()
                        {
                            if ruler_points.is_empty() {
                                ruler_start_request = Some(geo_pos);
                            } else {
                                ruler_add_request = Some(geo_pos);
                            }
                            ui.close();
                        }
                        if ruler_points.len() >= 2
                            && ui
                                .button("Show Ruler Profile")
                                .on_hover_text("Open the terrain elevation profile along the measured path.")
                                .clicked()
                        {
                            self.ruler_profile_visible = true;
                            ui.close();
                        }
                        if !ruler_points.is_empty()
                            && ui
                                .button("Clear Ruler")
                                .on_hover_text("Remove all ruler points and the terrain profile.")
                                .clicked()
                        {
                            ruler_clear_request = true;
                            ui.close();
                        }
                        ui.separator();
                    }


                    if let Some((src_id, dst_id)) = self.context_menu_target_link.as_ref() {
                        let hover_text = if self.context_menu_target_link_is_preview {
                            "Open the 2D path profile and propagation details for this path. It is not a viable link. A completed profile is reused; Refresh profile prepares new data."
                        } else {
                            "Open the 2D path profile and propagation details for this link. A completed profile is reused; Refresh profile prepares new data."
                        };
                        if ui
                            .button("Show Link Profile")
                            .on_hover_text(hover_text)
                            .clicked()
                        {
                            evaluate_link_request = Some((*src_id, *dst_id));
                            ui.close();
                        }
                        ui.separator();
                    }

                    if advanced && let Some(res) = self.context_menu_target_result.as_ref() {
                        if let Some(origin) = res.evaluated_origin {
                            if ui.button("Copy evaluated site coordinates").on_hover_text("Copy the actual transmitter origin evaluated by this candidate scan, rather than the hex center or pointer location.").clicked() { ui.ctx().copy_text(format!("{:.8}, {:.8}",origin.lat,origin.lon)); }
                            if ui.button("Review node at evaluated origin…").on_hover_text("Open Site Finder to confirm the frozen transmitter radio and create an undoable node at its actual sampled origin.").clicked() { self.highlighted_site = Some(res.clone()); refresh_selected_site = true; self.show_site_finder_window = true; ui.close(); }
                        } else { ui.label("Evaluated origin unknown (legacy result)."); }

                        if ui
                            .add_enabled(refinement_blocker.is_none(), egui::Button::new("Subdivide and Scan"))
                            .on_hover_text("Scan seven finer children using the saved inputs and backend.")
                            .on_disabled_hover_text(refinement_blocker.unwrap_or_default())
                            .clicked()
                        {
                            trigger_subdivide_scan = Some(res.clone());
                            ui.close();
                        }
                        ui.separator();
                    }
                    if ui
                        .add_enabled(node_access.edit_nodes, egui::Button::new("Add Node Here"))
                        .on_disabled_hover_text(super::windows::VIEW_ONLY_NETWORK)
                        .on_hover_text("Create a new network node at this map location.")
                        .clicked()
                        && let Some(pos) = self.context_menu_pointer_pos {
                            let geo_pos = projector.unproject(pos.to_vec2());
                            add_node_request = Some(geo_pos);
                            ui.close();
                        }
                    if ui
                        .add_enabled(node_access.edit_nodes, egui::Button::new("Add Marker Here"))
                        .on_disabled_hover_text(super::windows::VIEW_ONLY_NETWORK)
                        .on_hover_text("Place a visual marker and annotation at this location.")
                        .clicked()
                        && let Some(pos) = self.context_menu_pointer_pos {
                            let geo_pos = projector.unproject(pos.to_vec2());
                            add_marker_request = Some(geo_pos);
                            ui.close();
                        }

                    if let Some(pos) = self.context_menu_pointer_pos {
                        let geo_pos = projector.unproject(pos.to_vec2());
                        let lat = geo_pos.y();
                        let lon = geo_pos.x();

                        ui.separator();

                        if advanced {
                            match packet_menu::show(ui, false, &mut packet_menu_hover) {
                                Some(packet_menu::Action::Origin) => {
                                    packet_pick_origin_request = Some((lat, lon));
                                }
                                Some(packet_menu::Action::Target) => {
                                    packet_pick_target_request = Some((lat, lon));
                                }
                                Some(packet_menu::Action::CircleCenter) => {
                                    packet_center_circle_request = Some((lat, lon));
                                }
                                None => {}
                            }
                        }

                        if ui
                            .button("Copy Lat/Long")
                            .on_hover_text("Copy the coordinates of this point to the clipboard.")
                            .clicked()
                            && let Ok(mut clipboard) = arboard::Clipboard::new()
                        {
                            let _ = clipboard.set_text(format!("{:.5}, {:.5}", lat, lon));
                            ui.close();
                        }

                        ui.menu_button("Details at Point", |ui| {
                            point_details::show(ui, |ui| {
                                use detail_rows::{row, row_with_detail, section};

                                ui.strong("Location & terrain");
                                row(ui, "Latitude", format!("{lat:.5}"));
                                row(ui, "Longitude", format!("{lon:.5}"));
                                let ground = terrain_queries.details.request(
                                    terrain_manager, ui.ctx(), (lat, lon), map_terrain::details,
                                );
                                match ground {
                                    Some(sample) if sample.source == crate::engine::terrain::ElevationSource::Fallback => {
                                        row(ui, "Ground elevation", "Unavailable in cache");
                                    }
                                    Some(sample) => {
                                        row_with_detail(
                                            ui, "Ground elevation", self.unit_system.height(sample.elevation_m),
                                            Some(sample.source.label()),
                                        );
                                    }
                                    None => {
                                        row(ui, "Ground elevation", "Checking cache…");
                                    }
                                }

                                let land_cover = land_cover_manager
                                    .loaded_tile_for_point(lat, lon)
                                    .map(|tile| tile.get_pixel(lat, lon));
                                if let Some(class) = land_cover {
                                    let class_name = crate::engine::landcover::LandCoverClass::from_value(class).label();
                                    row(ui, "Land cover", class_name);
                                } else {
                                    row(ui, "Land cover", "No tile loaded");
                                }

                                if advanced {
                                    let measured = crate::engine::itm_dsm::cached_surface_at_with_settings(
                                        lat, lon, &self.propagation_settings,
                                    );
                                    let support = if measured.is_none() {
                                        crate::engine::itm_dsm::cached_support_at_with_settings(
                                            lat, lon, &self.propagation_settings,
                                        )
                                    } else {
                                        None
                                    };
                                    if land_cover.is_some() || measured.is_some() || support.is_some() {
                                        section(ui, "Surface & clutter");
                                    }
                                    if let Some(surface) = measured {
                                        row(ui, "Surface estimate", self.unit_system.height(surface.obstruction_height_m))
                                            .on_hover_text("Estimated height above ground from the cached surface.");
                                        ui.small(surface.evidence_description()).on_hover_text(
                                            "Direct counts saturate at 255+. Donors count immediate cells. Distances bound original source cell centers and round upward to 0.1 m. They do not represent statistical confidence or laser accuracy.",
                                        );
                                    }
                                    if let Some(support) = support {
                                        ui.small(support.to_string()).on_hover_text(
                                            "The cached crop has support metadata here but lacks a usable numeric height above ground.",
                                        );
                                    }

                                    // Open water and permanent ice keep the categorical height.
                                    let usable = measured.filter(|surface| {
                                        surface.policy_usable()
                                            && self.propagation_settings.itm_dsm.enabled()
                                            && self.propagation_settings.model == crate::engine::propagation::PropagationModel::ItmLongleyRice
                                            && !matches!(land_cover, Some(11 | 12))
                                    });
                                    if let Some(surface) = usable {
                                        let response = row_with_detail(
                                            ui, "Clutter height", self.unit_system.height(surface.obstruction_height_m),
                                            Some("Surface under selected policy"),
                                        );
                                        if let Some(class) = land_cover {
                                            let categorical = self.land_cover_config.clutter_height(class);
                                            response.on_hover_text(format!(
                                                "Height above ground from the cached surface. The land-cover table would use {}.",
                                                self.unit_system.height(categorical),
                                            ));
                                            if let Some(dsm) = surface.dsm_elevation_m {
                                                row(ui, "Surface elevation", self.unit_system.height(dsm))
                                                    .on_hover_text("Absolute elevation at the top of the cached surface.");
                                            }
                                        }
                                    } else if let Some(class) = land_cover {
                                        row_with_detail(
                                            ui, "Clutter height", self.unit_system.height(self.land_cover_config.clutter_height(class)),
                                            Some("Land-cover estimate"),
                                        )
                                        .on_hover_text(
                                            "The land-cover table estimates obstruction height when a cached surface is unavailable or cannot be used by the active model and ground policy. Open water and permanent ice use the table height.",
                                        );
                                    }

                                    if let Some(class) = land_cover {
                                        let density = self.land_cover_config.clutter_density(class);
                                        let attenuation = self.land_cover_config.clutter_attenuation_rate(class);
                                        row(ui, "Clutter density", format!("{density:.0}%"));
                                        row(ui, "Clutter attenuation", self.unit_system.attenuation(attenuation));
                                        if !self.propagation_settings.uses_legacy_clutter_penalty() {
                                            ui.small("The active model does not use these ITM clutter-loss settings.");
                                        }
                                    }
                                }

                                let coverage_target = self.context_menu_hovered_coverage.lookup(coverage_source, coverage_cells);
                                if coverage_target == crate::app::coverage_hover::Lookup::Pending {
                                    section(ui, "Map results");
                                    ui.label("Map results are updating. Reopen this menu to check again.");
                                }
                                if let Some(cov) = coverage_target.ordinal().and_then(|i| coverage_cache.get(i)) {
                                    if cov.unavailable_offline {
                                        if packet_overlay_active {
                                            section(ui, "Packet Delivery");
                                            row(ui, "RF estimate", "Unavailable")
                                                .on_hover_text("This cell was excluded from the probability averages.");
                                        } else {
                                            section(ui, "RF coverage");
                                            row(ui, "Status", "Missing terrain").on_hover_text(missing_terrain_help);
                                        }
                                    } else if self.height_study.show_impact {
                                        section(ui, "Transmitter Height Impact");
                                        let gained = cov.color_rgba == crate::app::height_study::HEIGHT_GAIN_COLOR;
                                        row(ui, "Coverage", if gained { "Gained at higher height" } else { "Lost at higher height" });
                                        row_with_detail(
                                            ui, "Fade margin", format!("{:.1} dB", cov.snr_db),
                                            Some(if gained { "Higher height" } else { "Baseline height" }),
                                        );
                                    } else if packet_overlay_active {
                                        section(ui, "Packet Delivery");
                                        let pct = cov.snr_db;
                                        if pct <= 0.0 {
                                            row_with_detail(ui, "Delivery chance", "0.0%", Some("Unreached"));
                                        } else {
                                            row(ui, "Delivery chance", format!("{pct:.1}%"));
                                            if let (Some(owner), Some(result)) =
                                                (&cov.best_unit, &packet_delivery_last_result)
                                            {
                                                let (_, contributors) =
                                                    crate::analysis::packet_delivery::hexel_repeater_contributions(
                                                        owner,
                                                        &result.reachability.repeater_probs,
                                                        result.config.prob_model,
                                                        result.config.minimum_margin_db,
                                                        result.config.minimum_success_prob,
                                                    );
                                                if !contributors.is_empty() {
                                                    ui.label("Top repeaters");
                                                    for repeater in contributors.iter().take(3) {
                                                        let factors = format!(
                                                            "Node {:.0}% × Link {:.0}%",
                                                            repeater.repeater_rx_prob * 100.0,
                                                            repeater.link_prob * 100.0,
                                                        );
                                                        row_with_detail(
                                                            ui, &repeater.display_name,
                                                            format!("{:.1}%", repeater.combined_contribution * 100.0),
                                                            Some(&factors),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        section(ui, "RF coverage");
                                        if let Some(owner) = &cov.best_unit
                                            && let Some(winner) = owner.nodes.get(owner.winner_index as usize)
                                        {
                                            row(ui, "Best site", winner.name.as_str());
                                        }
                                        row(ui, "Fade margin", format!("{:.1} dB", cov.snr_db));
                                    }
                                }
                            });
                        })
                        .response
                        .on_hover_text(if advanced {
                            "Inspect coordinates, cached terrain and surface data, clutter estimates, and results from the active map overlay."
                        } else {
                            "Inspect coordinates, cached terrain and land cover, and results from the active map overlay."
                        });
                    }
                }) && !menu.response.should_close()
                    && let Some(hover) = packet_menu_hover
                {
                    hover.show(menu.response.rect);
                }
                }

                // While the Site Finder window previews its resolution, draw one example hex at the
                // map center sized to the chosen resolution, so the user can judge cell size on the map.
                if site_finder_resolution_preview {
                    let center = response.rect.center();
                    let center_geo = projector.unproject(center.to_vec2());
                    let meters_per_pixel = 156543.03392
                        * center_geo.y().to_radians().cos().abs().max(0.01)
                        / 2.0_f64.powf(memory.zoom());
                    let radius_px = (site_finder_resolution_m / meters_per_pixel) as f32;
                    let x_radius_px = radius_px
                        * crate::engine::site_finder::hex_ground_x_scale(center_geo.y()) as f32;
                    let points = (0..6)
                        .map(|index| {
                            let angle = (30.0 + index as f32 * 60.0).to_radians();
                            center + egui::vec2(
                                x_radius_px * angle.cos(),
                                -radius_px * angle.sin(),
                            )
                        })
                        .collect();
                    ui.painter().add(egui::Shape::convex_polygon(
                        points,
                        egui::Color32::from_rgba_unmultiplied(30, 170, 255, 48),
                        egui::Stroke::new(2.0, egui::Color32::from_rgb(20, 120, 220)),
                    ));

                    let label_offset =
                        (radius_px + 8.0).clamp(18.0, response.rect.height() * 0.35);
                    let label_position = center + egui::vec2(0.0, label_offset);
                    let label = format!(
                        "Example evaluation hex · {}",
                        self.unit_system.height(site_finder_resolution_m)
                    );
                    ui.painter().text(
                        label_position + egui::vec2(1.0, 1.0),
                        egui::Align2::CENTER_TOP,
                        &label,
                        egui::FontId::proportional(12.0),
                        egui::Color32::from_black_alpha(220),
                    );
                    ui.painter().text(
                        label_position,
                        egui::Align2::CENTER_TOP,
                        label,
                        egui::FontId::proportional(12.0),
                        egui::Color32::WHITE,
                    );
                }

                if packet_delivery_active || live_preview_circle.is_some() {
                    if let (Some(route), Some(origin)) = (&packet_route, packet_origin_coords)
                        && live_preview_circle.is_none()
                    {
                        paint_packet_route(
                            ui.painter(), projector, mesh, origin, route,
                            PacketRouteStyle {
                                settings: &self.link_display,
                                mode: effective_link_view_mode,
                                range: packet_link_range,
                                connectivity: connectivity_scores.as_deref(),
                            },
                        );
                    }
                    paint_packet_delivery_overlays(
                        ui.painter(),
                        projector,
                        mesh,
                        packet_origin_coords,
                        packet_target_coords.or_else(|| {
                            packet_route.as_ref().filter(|_| live_preview_circle.is_none()).map(|route| route.target)
                        }),
                        live_preview_circle.or(packet_circle_coords),
                        packet_network_result,
                    );
                }

                // Published after the closure as `visible_bounds` (west, south, east, north);
                // downloads, ham loading and fit-to-view use it, so it lags the camera by a frame.
                let nw = projector.unproject(response.rect.min.to_vec2());
                let se = projector.unproject(response.rect.max.to_vec2());
                new_visible_bounds = Some((
                    nw.x().min(se.x()), // min_lon
                    se.y().min(nw.y()), // min_lat
                    se.x().max(nw.x()), // max_lon
                    nw.y().max(se.y()), // max_lat
                ));
                if keyboard_navigation && !keyboard_menu && !packet_picker_active {
                    let (offset, zoom) = ui.input_mut(|input| {
                        let mut key = |key| input.consume_key(egui::Modifiers::NONE, key);
                        let horizontal = i32::from(key(egui::Key::ArrowRight)) - i32::from(key(egui::Key::ArrowLeft));
                        let vertical = i32::from(key(egui::Key::ArrowDown)) - i32::from(key(egui::Key::ArrowUp));
                        let zoom = i32::from(key(egui::Key::Plus) || key(egui::Key::Equals)) - i32::from(key(egui::Key::Minus));
                        (egui::vec2(horizontal as f32, vertical as f32) * 56.0, zoom)
                    });
                    if offset != egui::Vec2::ZERO || zoom != 0 {
                        if offset != egui::Vec2::ZERO {
                            keyboard_pan = Some(projector.unproject(response.rect.center().to_vec2() + offset));
                        }
                        keyboard_zoom = zoom;
                        ui.ctx().request_repaint();
                    }
                }
                if map_focused {
                    ui.painter().rect_stroke(
                        response.rect,
                        0.0,
                        egui::Stroke::new(1.5, ui.visuals().selection.stroke.color),
                        egui::StrokeKind::Inside,
                    );
                }
                amateur_map_zoom = memory.zoom();
            });

            if let Some(center) = keyboard_pan {
                map_manager.memory.center_at(center);
            }
            if keyboard_zoom != 0 {
                let _ = map_manager.memory.set_zoom(map_manager.memory.zoom() + f64::from(keyboard_zoom));
            }
            super::map_attribution::show(ui, viewport, basemap_credit, show_srtm);

            if self.tile_manager.active
                && crate::app::ui::tile_manager::show_mode_header(ui, viewport)
            {
                let ctx = ui.ctx().clone();
                self.set_tile_manager_mode(false, &ctx);
            }
            if self.packet_delivery.map_interaction
                != crate::app::packet_delivery::PacketMapInteraction::None
                && show_packet_interaction_banner(
                    ui,
                    viewport,
                    self.packet_delivery.map_interaction,
                )
            {
                packet_cancel_interaction_request = true;
            }

            self.visible_bounds = new_visible_bounds;
            if show_amateur_overlay
                && let Some((min_lon, min_lat, max_lon, max_lat)) = self.visible_bounds
            {
                self.amateur.set_view(
                    crate::amateur::HamBounds {
                        west: min_lon,
                        south: min_lat,
                        east: max_lon,
                        north: max_lat,
                    },
                    amateur_map_zoom,
                );
            }
            if let Some((license, toggle)) = amateur_license_click.take() {
                if toggle {
                    if let std::collections::hash_map::Entry::Vacant(e) = self.amateur.selected.entry(license.uls_id) {
                        e.insert(license);
                    } else {
                        self.amateur.selected.remove(&license.uls_id);
                    }
                } else {
                    self.amateur.selected.clear();
                    self.amateur.selected.insert(license.uls_id, license);
                }
                self.amateur.candidate_links.clear();
            }
            if let Some((marker, zoom)) = amateur_marker_request.take() {
                if zoom < 15.0 && marker.address_count > 1 {
                    self.map_manager
                        .memory
                        .center_at(Position::new(marker.lon, marker.lat));
                    let _ = self.map_manager.memory.set_zoom((zoom + 2.0).min(18.0));
                } else {
                    self.amateur.open_group(marker);
                }
            }
            if let Some((polygon, append)) = amateur_lasso_request.take() {
                self.amateur
                    .select_in_polygon(polygon, append, ui.ctx().clone());
            }
            if clear_amateur_selection {
                self.amateur.selected.clear();
                self.amateur.candidate_links.clear();
            }

            if let Some(res) = trigger_subdivide_scan {
                self.start_site_refinement(ui.ctx(), res);
            }
            if refresh_selected_site && self.site_finder_suppression_work.is_busy() {
                self.request_site_suppression(self.site_finder_cluster_radius, self.site_finder_jealousy, ui.ctx());
            }

            // The map closure only records what the user asked for (`*_request` locals); those
            // are applied below, after the closure's field borrows of `self` have ended.
            // A finished drag becomes one undoable move if the node actually moved (> ~1 m).
            if let Some((id, start_lat, start_lon)) = recalc_after_drag
                && let Some(n) = self.mesh.get_node(id) {
                    let end_lat = n.lat;
                    let end_lon = n.lon;
                    if (start_lat - end_lat).abs() > 0.00001
                        || (start_lon - end_lon).abs() > 0.00001
                        || (self.is_online_network() && (start_lat != end_lat || start_lon != end_lon))
                    {
                        self.commit_online_node_drag(id, end_lat, end_lon);
                        self.push_command(NetworkCommand::NodeMoved {
                            id,
                            before_lat: start_lat,
                            before_lon: start_lon,
                            after_lat: end_lat,
                            after_lon: end_lon,
                        });
                        self.save_network();
                        self.trigger_recalculation(ui.ctx(), Some(id));
                        self.trigger_coverage_for_selection(ui.ctx(), false);
                    }
                }

            // A node dragged out of the cell its visible coverage was computed on starts a new
            // viewport-bounded GPU preview. Starting it cancels the one still running, so the
            // preview follows the node without queueing work.
            if trigger_coverage_preview
                && let Some(dragging_id) = self.dragging_node.map(|drag| drag.id)
                && let Some(at) = self.mesh.get_node(dragging_id).map(|node| (node.lat, node.lon))
            {
                self.trigger_coverage_for_selection(ui.ctx(), true);
                let version = self.active_coverage_version;
                if let Some(drag) = self.dragging_node.as_mut() {
                    drag.preview.requested(version, at);
                }
            }

            if let Some(geo_pos) = add_node_request
                && let Some(new_id) = self.allocate_node_id_for_edit() {
                let new_node = NodeProfile {
                    id: new_id,
                    name: format!("Node {}", self.mesh.node_count() + 1),
                    lat: geo_pos.y(),
                    lon: geo_pos.x(),
                    coverage_resolution_m: self.coverage_hex_resolution_m,
                    coverage_angular_resolution_deg: self.coverage_angular_resolution_deg,
                    ..NodeProfile::default()
                };
                self.mesh.add_node(new_node.clone());
                self.selected_nodes.clear();
                self.selected_nodes.insert(new_id);
                self.push_command(NetworkCommand::NodeAdded(new_node));
                self.save_network();
                self.trigger_recalculation(ui.ctx(), Some(new_id));
            }

            if let Some(geo_pos) = add_marker_request
                && let Some(new_id) = self.allocate_node_id_for_edit() {
                let new_node = crate::graph::models::NodeProfile {
                    id: new_id,
                    name: format!("Marker {}", self.mesh.node_count() + 1),
                    lat: geo_pos.y(),
                    lon: geo_pos.x(),
                    node_type: crate::graph::models::NodeType::Marker,
                    marker_icon: Some(crate::graph::models::MarkerIcon::Pin),
                    ..crate::graph::models::NodeProfile::default()
                };
                self.mesh.add_node(new_node.clone());
                self.push_command(crate::app::NetworkCommand::NodeAdded(new_node));
                self.save_network();
            }



            if let Some((node_profile, geo_pos)) = duplicate_node_request {
                let ctx = ui.ctx().clone();
                self.duplicate_node(&ctx, &node_profile, geo_pos.y(), geo_pos.x());
            }

            if let Some(ids) = remove_nodes_request {
                self.request_node_removal(&ids);
            }
        });

                if let Some((src_id, dst_id)) = evaluate_link_request {
                    crate::app::actions::select_link_profile(
                        &mut self.evaluate_link,
                        src_id,
                        dst_id,
                    );
                }

                if ruler_clear_request {
                    self.ruler_points.clear();
                    self.ruler_anchor_press = None;
                    self.ruler_profile_visible = false;
                    self.refresh_ruler_profile(ui.ctx());
                } else if let Some(geo_pos) = ruler_start_request {
                    self.ruler_points = vec![(geo_pos.y(), geo_pos.x())];
                    self.ruler_profile_visible = false;
                    self.refresh_ruler_profile(ui.ctx());
                } else if let Some(geo_pos) = ruler_add_request {
                    self.ruler_points.push((geo_pos.y(), geo_pos.x()));
                    self.ruler_profile_visible = self.ruler_points.len() >= 2;
                    self.refresh_ruler_profile(ui.ctx());
                } else if ruler_profile_refresh {
                    self.ruler_profile_visible = self.ruler_points.len() >= 2;
                    self.refresh_ruler_profile(ui.ctx());
                }

                if trigger_preview
                    && let Some((source_id, target_id)) = preview_link_pair(
                        &self.mesh,
                        &self.selected_nodes,
                        self.dragging_node.is_some(),
                    )
                    && let Some(endpoints) = self
                        .mesh
                        .get_node(source_id)
                        .zip(self.mesh.get_node(target_id))
                        .map(|(source, target)| {
                            [(source.lat, source.lon), (target.lat, target.lon)]
                        })
                {
                    self.request_link_path(
                        crate::app::LinkPathKind::Preview,
                        source_id,
                        target_id,
                        endpoints,
                    );
                }

                if let Some((source_id, target_id)) = self.selected_link
                    && self.selected_link_eval.is_none()
                {
                    let endpoints = self
                        .mesh
                        .get_node(source_id)
                        .zip(self.mesh.get_node(target_id))
                        .map(|(source, target)| {
                            [(source.lat, source.lon), (target.lat, target.lon)]
                        });
                    if let Some(endpoints) = endpoints {
                        self.request_link_path(
                            crate::app::LinkPathKind::SelectedOverlay,
                            source_id,
                            target_id,
                            endpoints,
                        );
                    }
                }

                if let Some(request) = node_menu_request {
                    self.handle_node_menu_request(ui.ctx(), request);
                }
                if let Some(ids) = edit_nodes_request {
                    self.open_node_editor(&ids);
                }

                if let Some((ids, hidden)) = set_hidden_request {
                    self.set_nodes_hidden(&ids, hidden);
                }

                if let Some((ids, enabled)) = set_enabled_request {
                    self.set_nodes_enabled(ui.ctx(), &ids, enabled);
                }
                if let Some(node_id) = show_neighbors_request {
                    self.neighbor_filter = Some(node_id);
                }
                if clear_neighbor_filter_request {
                    self.neighbor_filter = None;
                }
                if best_paths_request {
                    self.open_best_paths_dialog();
                }
                if repeater_path_request {
                    self.open_repeater_path();
                }
                if packet_cancel_interaction_request {
                    self.packet_delivery.map_interaction =
                        crate::app::packet_delivery::PacketMapInteraction::None;
                }
                if let Some((lat, lon)) = packet_pick_origin_request {
                    self.open_packet_delivery_window();
                    self.packet_delivery.set_origin_point(lat, lon);
                    self.packet_delivery.map_interaction =
                        crate::app::packet_delivery::PacketMapInteraction::None;
                }
                if let Some(node_id) = packet_pick_origin_node_request {
                    self.open_packet_delivery_window();
                    self.packet_delivery.set_origin_node(node_id);
                    self.packet_delivery.map_interaction =
                        crate::app::packet_delivery::PacketMapInteraction::None;
                }
                if let Some((lat, lon)) = packet_pick_target_request {
                    self.open_packet_delivery_window();
                    self.packet_delivery.scope =
                        crate::app::packet_delivery::PacketDeliveryScope::SingleTargetPoint;
                    self.packet_delivery.set_target_point(lat, lon);
                    self.packet_delivery.map_interaction =
                        crate::app::packet_delivery::PacketMapInteraction::None;
                }
                if let Some(node_id) = packet_pick_target_node_request {
                    self.open_packet_delivery_window();
                    self.packet_delivery.scope =
                        crate::app::packet_delivery::PacketDeliveryScope::SingleTargetPoint;
                    self.packet_delivery.target_mode =
                        crate::app::packet_delivery::EndpointMode::ExistingNode;
                    self.packet_delivery.target_node_id = Some(node_id);
                    self.packet_delivery.map_interaction =
                        crate::app::packet_delivery::PacketMapInteraction::None;
                }
                if !packet_cancel_interaction_request
                    && let Some(next_interaction) = packet_draw_circle_state_request
                {
                    self.packet_delivery.map_interaction = next_interaction;
                }
                if !packet_cancel_interaction_request
                    && let Some((lat, lon, radius_m)) = packet_draw_circle_finish_request
                {
                    self.packet_delivery.scope =
                        crate::app::packet_delivery::PacketDeliveryScope::TargetCircle;
                    self.packet_delivery.set_circle(lat, lon, radius_m);
                    self.packet_delivery.map_interaction =
                        crate::app::packet_delivery::PacketMapInteraction::None;
                }
                if let Some((lat, lon)) = packet_center_circle_request {
                    self.open_packet_delivery_window();
                    self.packet_delivery.scope =
                        crate::app::packet_delivery::PacketDeliveryScope::TargetCircle;
                    self.packet_delivery.set_circle_center(lat, lon);
                    self.packet_delivery.map_interaction =
                        crate::app::packet_delivery::PacketMapInteraction::None;
                }
            },
        );
    }
}

fn show_packet_interaction_banner(
    ui: &egui::Ui,
    viewport: egui::Rect,
    interaction: crate::app::packet_delivery::PacketMapInteraction,
) -> bool {
    use crate::app::packet_delivery::PacketMapInteraction;
    let prompt = match interaction {
        PacketMapInteraction::None => return false,
        PacketMapInteraction::PickOrigin => "Click the map to place the Packet Origin (TX)",
        PacketMapInteraction::PickTargetPoint => "Click the map to place the Target Point (RX)",
        PacketMapInteraction::DrawTargetCircle { center: None, .. } => {
            "Drag on the map (or click center then edge) to draw the Target Circle"
        }
        PacketMapInteraction::DrawTargetCircle {
            center: Some(_), ..
        } => "Move to size radius and click (or release drag) to finish Target Circle",
    };
    let mut cancel = false;
    egui::Area::new(egui::Id::new("packet_delivery_mode_header"))
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(viewport.center().x, viewport.top() + 10.0))
        .pivot(egui::Align2::CENTER_TOP)
        .constrain_to(viewport)
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style())
                .fill(ui.style().visuals.window_fill.gamma_multiply(0.95))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(prompt).strong());
                        if ui
                            .button("Cancel (Esc)")
                            .on_hover_text("Cancel Packet Delivery map picking / circle drawing.")
                            .clicked()
                        {
                            cancel = true;
                        }
                    });
                });
        });
    cancel
}

struct PacketRouteStyle<'a> {
    settings: &'a LinkDisplaySettings,
    mode: LinkViewMode,
    range: Option<ColorRange>,
    connectivity: Option<&'a crate::graph::connectivity::ConnectivityScores>,
}

fn paint_packet_route(
    painter: &egui::Painter,
    projector: &walkers::Projector,
    mesh: &crate::graph::routing::MeshNetwork,
    origin: (f64, f64),
    route: &PacketRoute,
    style: PacketRouteStyle<'_>,
) {
    let mut points = Vec::with_capacity(route.repeaters.len() + 2);
    points.push((None, origin));
    for &id in &route.repeaters {
        let Some(node) = mesh.get_node(id) else {
            return;
        };
        points.push((Some(id), (node.lat, node.lon)));
    }
    points.push((None, route.target));
    let legs: Vec<_> = points
        .windows(2)
        .zip(&route.hops)
        .map(|(ends, hop)| {
            let [(from, (lat1, lon1)), (to, (lat2, lon2))] = [ends[0], ends[1]];
            let distance = crate::engine::terrain::haversine_distance_m(lat1, lon1, lat2, lon2);
            let score = from
                .zip(to)
                .and_then(|(from, to)| style.connectivity?.link(from, to))
                .map(|score| score.score);
            (
                Position::new(lon1, lat1),
                Position::new(lon2, lat2),
                distance,
                f64::from(hop.margin_db),
                score,
            )
        })
        .collect();
    let range = style.range.unwrap_or_else(|| {
        ColorRange::from_values(legs.iter().map(
            |&(_, _, distance, margin, score)| match style.mode {
                LinkViewMode::ConnectivityPotential => score.unwrap_or(f64::NAN),
                LinkViewMode::Fortuity => style.settings.fortuity_scale.score(distance, margin),
                _ => distance,
            },
        ))
    });
    for (from, to, distance, margin, score) in legs {
        let color = if style.mode == LinkViewMode::ConnectivityPotential {
            if score.is_some() {
                style.settings.potential_color(score, range)
            } else {
                style
                    .settings
                    .color(LinkViewMode::FadeMargin, distance, margin, range)
            }
        } else {
            style.settings.color(style.mode, distance, margin, range)
        };
        paint_dashed_route_link(
            painter,
            projector.project(from).to_pos2(),
            projector.project(to).to_pos2(),
            color,
        );
    }
}

fn paint_dashed_route_link(
    painter: &egui::Painter,
    from: egui::Pos2,
    to: egui::Pos2,
    color: egui::Color32,
) {
    if !from.is_finite() || !to.is_finite() {
        return;
    }
    // Leave room beside the regular directional link so the dash gaps remain visible.
    let direction = (to - from).normalized();
    let offset = egui::vec2(-direction.y, direction.x) * 6.0;
    let clip = painter.clip_rect().expand(8.0);
    let Some(geom) = directional_link_geometry(from + offset, to + offset, 7.0, 7.0, clip, None)
    else {
        return;
    };
    let Some((start, end)) = clip_line_to_rect(geom.start, geom.end, clip) else {
        return;
    };
    let width = LINK_BASE_STROKE_WIDTH * LINK_SELECTED_WIDTH_SCALE;
    for (width, color) in [
        (width + 2.0, egui::Color32::from_black_alpha(190)),
        (width, color),
    ] {
        let stroke = egui::Stroke::new(width, color);
        painter.extend(egui::Shape::dashed_line(&[start, end], stroke, 9.0, 6.0));
        painter.line_segment([geom.whisker_start, geom.whisker_end], stroke);
    }
}

fn paint_packet_delivery_overlays(
    painter: &egui::Painter,
    projector: &walkers::Projector,
    mesh: &crate::graph::routing::MeshNetwork,
    origin_coords: Option<(f64, f64)>,
    target_coords: Option<(f64, f64)>,
    circle: Option<(f64, f64, f64)>,
    last_result: Option<&crate::app::packet_delivery::PacketDeliveryUiResult>,
) {
    // 1. Target circle ring
    if let Some((clat, clon, radius_m)) = circle {
        const MERCATOR_LIMIT: f64 = 85.051_128_78;
        let destination = |bearing| {
            let (lat, lon) =
                crate::engine::terrain::geodesic_destination(clat, clon, bearing, radius_m);
            let unwrapped_lon = clon + (lon - clon + 180.0).rem_euclid(360.0) - 180.0;
            projector
                .project(walkers::Position::new(
                    unwrapped_lon,
                    lat.clamp(-MERCATOR_LIMIT, MERCATOR_LIMIT),
                ))
                .to_pos2()
        };
        let pts: Vec<egui::Pos2> = (0..=72)
            .map(|i| destination((i as f64 / 72.0) * std::f64::consts::TAU))
            .collect();
        let top_px = pts[0];
        painter.add(egui::Shape::line(
            pts.clone(),
            egui::Stroke::new(4.5, egui::Color32::from_black_alpha(150)),
        ));
        painter.add(egui::Shape::line(
            pts,
            egui::Stroke::new(2.2, egui::Color32::from_rgb(56, 189, 248)),
        ));
        let center_px = projector
            .project(walkers::Position::new(
                clon,
                clat.clamp(-MERCATOR_LIMIT, MERCATOR_LIMIT),
            ))
            .to_pos2();
        painter.circle_filled(center_px, 4.0, egui::Color32::from_rgb(56, 189, 248));
        let label = if radius_m >= 1000.0 {
            format!("Target Circle · r = {:.2} km", radius_m / 1000.0)
        } else {
            format!("Target Circle · r = {:.0} m", radius_m)
        };
        paint_pill_label(
            painter,
            top_px - egui::vec2(0.0, 12.0),
            &label,
            egui::Color32::from_rgb(186, 230, 253),
        );
    }

    // 2. Stage-1 ingress rays from origin to hearing repeaters/nodes
    if let (Some((olat, olon)), Some(res)) = (origin_coords, last_result) {
        let origin_px = projector
            .project(walkers::Position::new(olon, olat))
            .to_pos2();
        let visible = painter.clip_rect().expand(8.0);
        for obs in &res.ingress {
            if obs.is_origin_node || !obs.policy_accepted || obs.ingress_prob <= 0.0 {
                continue;
            }
            let Some(node) = mesh.get_node(obs.node_id) else {
                continue;
            };
            let dst_px = projector
                .project(walkers::Position::new(node.lon, node.lat))
                .to_pos2();
            let color = if obs.ingress_prob >= 0.80 {
                egui::Color32::from_rgb(34, 197, 94)
            } else if obs.ingress_prob >= 0.40 {
                egui::Color32::from_rgb(250, 204, 21)
            } else {
                egui::Color32::from_rgb(249, 115, 22)
            };
            // egui builds every dash eagerly, so an unclipped street-zoom ray many kilometers
            // long would emit thousands of shapes per frame. Dash only the visible part and keep
            // the dash phase anchored at the origin so panning does not make the dashes crawl.
            if let Some((start, end)) = clip_line_to_rect(origin_px, dst_px, visible) {
                const DASH_PX: f32 = 6.0;
                const GAP_PX: f32 = 4.0;
                painter.add(egui::Shape::dashed_line_with_offset(
                    &[start, end],
                    egui::Stroke::new(2.0, color),
                    &[DASH_PX],
                    &[GAP_PX],
                    (start - origin_px).length() % (DASH_PX + GAP_PX),
                ));
            }
            let mid = egui::pos2(
                (origin_px.x + dst_px.x) * 0.5,
                (origin_px.y + dst_px.y) * 0.5,
            );
            if visible.contains(mid) {
                paint_pill_label(
                    painter,
                    mid,
                    &format!("{:.0}%", obs.ingress_prob * 100.0),
                    color,
                );
            }
        }
    }

    // Origin & target markers
    if let Some((olat, olon)) = origin_coords {
        let px = projector
            .project(walkers::Position::new(olon, olat))
            .to_pos2();
        painter.circle_filled(px, 7.5, egui::Color32::from_rgb(59, 130, 246));
        painter.circle_stroke(px, 7.5, egui::Stroke::new(2.0, egui::Color32::WHITE));
        paint_pill_label(
            painter,
            px + egui::vec2(0.0, 16.0),
            "TX Origin",
            egui::Color32::from_rgb(147, 197, 253),
        );
    }

    if let Some((tlat, tlon)) = target_coords {
        let px = projector
            .project(walkers::Position::new(tlon, tlat))
            .to_pos2();
        painter.circle_filled(px, 7.5, egui::Color32::from_rgb(236, 72, 153));
        painter.circle_stroke(px, 7.5, egui::Stroke::new(2.0, egui::Color32::WHITE));
        paint_pill_label(
            painter,
            px + egui::vec2(0.0, 16.0),
            "RX Target",
            egui::Color32::from_rgb(249, 168, 212),
        );
    }
}

fn paint_pill_label(painter: &egui::Painter, center: egui::Pos2, text: &str, color: egui::Color32) {
    let galley = painter.layout_no_wrap(text.to_string(), egui::FontId::proportional(11.0), color);
    let rect = egui::Rect::from_center_size(center, galley.size() + egui::vec2(8.0, 4.0));
    painter.rect_filled(rect, 4.0, egui::Color32::from_black_alpha(190));
    painter.galley(rect.left_top() + egui::vec2(4.0, 2.0), galley, color);
}

#[cfg(test)]
mod tests {
    use super::{
        HamSiteScoreLookup, LINK_SELECTED_WIDTH_SCALE, LINK_UNRELATED_ALPHA_SCALE,
        LinkSelectionEmphasis, MIN_CHILD_CENTERS_FOR_REFINED_PARENT, PREVIEW_LINK_DASH_PX,
        PREVIEW_LINK_GAP_PX, SITE_FINDER_EDGE_NEIGHBORS, add_line_quad, fade_color,
        ham_operator_class_symbol, link_selection_emphasis, owns_site_finder_edge,
        paint_dashed_polyline, preview_link_pair, refined_parents, site_score_shade,
    };

    #[test]
    fn the_best_site_score_is_the_green_end() {
        assert_eq!(site_score_shade(9.0, 1.0, 9.0), 1.0);
        assert_eq!(site_score_shade(1.0, 1.0, 9.0), 0.0);
        assert_eq!(site_score_shade(5.0, 5.0, 5.0), 0.5);
    }
    use crate::app::test_frame::RunTestFrame;
    use crate::graph::models::{DirectedLink, NodeProfile, NodeType};
    use crate::graph::routing::MeshNetwork;

    fn snapshot_rows(count: usize, score: f32) -> std::sync::Arc<crate::site_results::SiteResults> {
        std::sync::Arc::new(
            vec![
                crate::app::SiteFinderResult {
                    explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                        calculation: None,
                        diversity: None,
                        evaluated_origin: None
                    }),
                    lat: 47.366,
                    lon: -122.336,
                    score,
                    base_score: score,
                    count_good: 0,
                    count_fair: 0,
                    count_marg: 0,
                    count_none: 0,
                    count_unavailable: 0,
                    resolution_m: 100.0,
                };
                count
            ]
            .into(),
        )
    }

    #[test]
    fn site_snapshot_completed_capture_reuses_result_storage() {
        let results = snapshot_rows(super::SITE_FINDER_RASTER_PREVIEW_MIN_HEXES + 1, 1.0);
        let overlays = snapshot_rows(1, 2.0);
        let mut slot = None;
        let snapshot =
            super::SiteFinderResultsSnapshot::get_or_create(&mut slot, 1, &results, &overlays);
        assert!(std::sync::Arc::ptr_eq(&snapshot.results, &results));
        assert!(std::sync::Arc::ptr_eq(&snapshot.overlays, &overlays));
        assert_eq!(std::sync::Arc::strong_count(&results), 2);
        assert_eq!(std::sync::Arc::strong_count(&overlays), 2);
    }

    #[test]
    fn site_snapshot_equal_length_replacement_captures_current_rows() {
        let original = snapshot_rows(1, 1.0);
        let replacement = snapshot_rows(1, 9.0);
        let overlays = snapshot_rows(0, 0.0);
        let mut slot = None;
        super::SiteFinderResultsSnapshot::get_or_create(&mut slot, 1, &original, &overlays);
        let snapshot =
            super::SiteFinderResultsSnapshot::get_or_create(&mut slot, 1, &replacement, &overlays);
        assert_eq!(snapshot.results[0].score, 9.0);
        assert!(std::sync::Arc::ptr_eq(&snapshot.results, &replacement));
        assert_eq!(std::sync::Arc::strong_count(&original), 1);
    }

    #[test]
    fn site_snapshot_small_vector_view_launches_shared_background_geometry() {
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut memory = walkers::MapMemory::default();
        memory.center_at(walkers::Position::new(-122.336, 47.366));
        let _ = memory.set_zoom(13.0);
        let results = snapshot_rows(1, 1.0);
        let overlays = snapshot_rows(0, 0.0);
        let mut cache = None;
        let mut work = super::SiteFinderVectorWork::default();
        let mut frame = || {
            let mut first_rendered = None;
            let _ = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(rect),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        walkers::Map::new(
                            None,
                            &mut memory,
                            walkers::Position::new(-122.336, 47.366),
                        )
                        .show(ui, |ui, response, projector, memory| {
                            let rendered = super::paint_site_finder_vector_overlay(
                                ui.painter(),
                                super::SiteFinderVectorRenderInput {
                                    clip_rect: response.rect,
                                    projector,
                                    zoom: memory.zoom(),
                                    results: &results,
                                    overlays: &overlays,
                                    opacity: 0.7,
                                    blend_mode: crate::map::tiles::OverlayBlendMode::Normal,
                                    revision: 1,
                                    scan_version: 1,
                                },
                                &mut cache,
                                &mut work,
                            );
                            first_rendered.get_or_insert(rendered);
                        });
                    });
                },
            );
            first_rendered.expect("the map ran its render callback")
        };
        assert!(!frame(), "even one row must build outside the UI frame");
        let started = std::time::Instant::now();
        while !frame() {
            assert!(started.elapsed() < std::time::Duration::from_secs(3));
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(cache.is_some());
        let snapshot = work.snapshot.as_ref().expect("render input was captured");
        assert!(std::sync::Arc::ptr_eq(&snapshot.results, &results));
        assert!(std::sync::Arc::ptr_eq(&snapshot.overlays, &overlays));
    }

    #[test]
    fn wheel_zoom_step_is_stable_across_frame_intervals() {
        fn sample(frame_dt: f64) -> Vec<f64> {
            let ctx = egui::Context::default();
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 800.0));
            let mut memory = walkers::MapMemory::default();
            memory.center_at(walkers::Position::new(-122.336, 47.366));
            let _ = memory.set_zoom(13.0);
            let mut zoom_deltas = Vec::new();
            for frame in 0..48 {
                let raw = egui::RawInput {
                    screen_rect: Some(rect),
                    time: Some(frame as f64 * frame_dt),
                    predicted_dt: 1.0 / 60.0,
                    events: if frame < 24 {
                        vec![egui::Event::PointerMoved(rect.center())]
                    } else {
                        vec![
                            egui::Event::PointerMoved(rect.center()),
                            egui::Event::MouseWheel {
                                unit: egui::MouseWheelUnit::Point,
                                delta: egui::vec2(0.0, 12.0),
                                phase: egui::TouchPhase::Move,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ]
                    },
                    ..Default::default()
                };
                let before = memory.zoom();
                let _ = ctx.run_test_frame(raw, |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        walkers::Map::new(
                            None,
                            &mut memory,
                            walkers::Position::new(-122.336, 47.366),
                        )
                        .zoom_with_ctrl(false)
                        .zoom_speed(ui.input(super::map_zoom_speed))
                        .show(ui, |_, _, _, _| {});
                    });
                });
                if frame >= 24 {
                    zoom_deltas.push(memory.zoom() - before);
                }
            }
            zoom_deltas
        }
        let mut median_steps = Vec::new();
        for frame_dt in [1.0 / 60.0, 1.0 / 30.0, 1.0 / 15.0] {
            let deltas = sample(frame_dt);
            median_steps.push(deltas[12]);
            eprintln!(
                "wheel input interval={:.1}ms median_zoom_step={:.5} min={:.5} max={:.5}",
                frame_dt * 1000.0,
                deltas[12],
                deltas.iter().copied().fold(f64::INFINITY, f64::min),
                deltas.iter().copied().fold(f64::NEG_INFINITY, f64::max)
            );
        }
        for step in median_steps.iter().skip(1) {
            assert!(
                (step - median_steps[0]).abs() < 0.01,
                "same wheel event zoomed by {step} instead of {}",
                median_steps[0]
            );
        }
        fn single_event_total(frame_dt: f64, normalized: bool) -> f64 {
            let ctx = egui::Context::default();
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 800.0));
            let mut memory = walkers::MapMemory::default();
            memory.center_at(walkers::Position::new(-122.336, 47.366));
            let _ = memory.set_zoom(13.0);
            for frame in 0..100 {
                let mut events = vec![egui::Event::PointerMoved(rect.center())];
                if frame == 24 {
                    events.push(egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, 120.0),
                        phase: egui::TouchPhase::Move,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                let raw = egui::RawInput {
                    screen_rect: Some(rect),
                    time: Some(frame as f64 * frame_dt),
                    predicted_dt: 1.0 / 60.0,
                    events,
                    ..Default::default()
                };
                let _ = ctx.run_test_frame(raw, |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let speed = if normalized {
                            ui.input(super::map_zoom_speed)
                        } else {
                            2.0
                        };
                        walkers::Map::new(
                            None,
                            &mut memory,
                            walkers::Position::new(-122.336, 47.366),
                        )
                        .zoom_with_ctrl(false)
                        .zoom_speed(speed)
                        .show(ui, |_, _, _, _| {});
                    });
                });
            }
            memory.zoom() - 13.0
        }
        let mut normalized_totals = Vec::new();
        for normalized in [false, true] {
            for frame_dt in [1.0 / 60.0, 1.0 / 30.0, 1.0 / 15.0] {
                let total = single_event_total(frame_dt, normalized);
                eprintln!(
                    "single wheel normalized={normalized} interval={:.1}ms total_zoom={:.5}",
                    frame_dt * 1000.0,
                    total
                );
                if normalized {
                    normalized_totals.push(total);
                }
            }
        }
        for total in normalized_totals.iter().skip(1) {
            assert!(
                (total - normalized_totals[0]).abs() < 0.01,
                "one wheel event changed zoom by {total} instead of {}",
                normalized_totals[0]
            );
        }
    }

    #[test]
    fn raster_worker_publishes_only_the_current_scan_and_zoom() {
        let ctx = egui::Context::default();
        let results = std::sync::Arc::new(crate::site_results::SiteResults::from(vec![
            crate::app::SiteFinderResult {
                explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                    calculation: None,
                    diversity: None,
                    evaluated_origin: None,
                }),
                lat: 47.366,
                lon: -122.336,
                score: 1.0,
                base_score: 1.0,
                count_good: 0,
                count_fair: 0,
                count_marg: 0,
                count_none: 0,
                count_unavailable: 0,
                resolution_m: 100.0,
            },
        ]));
        let overlays = std::sync::Arc::new(crate::site_results::SiteResults::new());
        let mut work = super::SiteFinderRasterWork::default();
        let input = |zoom, revision| super::SiteFinderRasterInput {
            results: &results,
            overlays: &overlays,
            zoom,
            opacity: 0.7,
            revision,
            scan_version: revision,
            blend_mode: crate::map::tiles::OverlayBlendMode::Normal,
        };
        assert!(super::poll_site_finder_raster(&ctx, input(12.0, 1), &mut work).is_none());
        work.cancel();
        assert!(super::poll_site_finder_raster(&ctx, input(13.0, 2), &mut work).is_none());
        let started = std::time::Instant::now();
        let ready = loop {
            if let Some(ready) = super::poll_site_finder_raster(&ctx, input(13.0, 2), &mut work) {
                break ready;
            }
            assert!(started.elapsed() < std::time::Duration::from_secs(3));
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        assert_eq!(ready.key.revision, 2);
        assert_eq!(ready.key.zoom_bits, 13.0_f32.to_bits());
        assert!(ready.size[0] > 0 && ready.size[1] > 0);
    }

    fn selection(
        ids: &[crate::graph::models::NodeId],
    ) -> std::collections::HashSet<crate::graph::models::NodeId> {
        ids.iter().copied().collect()
    }

    /// A two-node mesh with no links, i.e. the state that earns a provisional
    /// link.
    fn unlinked_pair() -> MeshNetwork {
        let mut mesh = MeshNetwork::new();
        for id in [1, 2] {
            mesh.add_node(NodeProfile {
                id,
                name: id.to_string(),
                lat: 47.5,
                lon: -122.0,
                ..Default::default()
            });
        }
        mesh
    }

    #[test]
    fn exactly_two_unlinked_nodes_earn_a_provisional_link() {
        let mesh = unlinked_pair();

        assert_eq!(
            preview_link_pair(&mesh, &selection(&[2, 1]), false),
            Some((1, 2)),
            "the pair should be ordered by id regardless of selection order"
        );

        // Any other selection size leaves nothing to preview, which is what
        // makes the link disappear.
        assert_eq!(preview_link_pair(&mesh, &selection(&[1]), false), None);
        assert_eq!(preview_link_pair(&mesh, &selection(&[]), false), None);

        // Endpoints move every frame during a drag, and each move would cost a
        // full ITM sweep.
        assert_eq!(preview_link_pair(&mesh, &selection(&[1, 2]), true), None);
    }

    #[test]
    fn a_pair_with_a_real_link_never_gets_a_provisional_one() {
        let mut mesh = unlinked_pair();
        // Direction must not matter: a link either way means the calculation
        // already found the pair viable.
        mesh.add_link(DirectedLink {
            source_id: 2,
            target_id: 1,
            path_loss_db: 120.0,
            snr_db: 15.0,
            rsl_dbm: -90.0,
            receiver_noise: None,
            provenance: Default::default(),
        });

        assert_eq!(preview_link_pair(&mesh, &selection(&[1, 2]), false), None);
    }

    #[test]
    fn unusable_nodes_are_not_given_a_provisional_link() {
        for mutate in [
            (|node: &mut NodeProfile| node.enabled = false) as fn(&mut NodeProfile),
            |node: &mut NodeProfile| node.hidden = true,
            |node: &mut NodeProfile| node.node_type = NodeType::Marker,
        ] {
            let mut mesh = unlinked_pair();
            let mut node = mesh.get_node(2).expect("node b exists").clone();
            mutate(&mut node);
            mesh.update_node(2, node);

            assert_eq!(
                preview_link_pair(&mesh, &selection(&[1, 2]), false),
                None,
                "a node that cannot carry a link should not be given a provisional one"
            );
        }

        // A pair that is missing entirely (stale selection) is also skipped.
        let mesh = MeshNetwork::new();
        assert_eq!(preview_link_pair(&mesh, &selection(&[1, 2]), false), None);
    }

    #[test]
    fn dashed_polyline_alternates_lit_runs_and_terminates() {
        let painter = egui::Painter::new(
            egui::Context::default(),
            egui::LayerId::debug(),
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 1000.0)),
        );

        // One long horizontal run plus a zero-length segment, which the phase
        // walk must step over rather than spin on.
        let period = PREVIEW_LINK_DASH_PX + PREVIEW_LINK_GAP_PX;
        let length = period * 4.0;
        let points = [
            (egui::pos2(0.0, 0.0), egui::Color32::RED),
            (egui::pos2(length, 0.0), egui::Color32::GREEN),
            (egui::pos2(length, 0.0), egui::Color32::BLUE),
        ];

        paint_dashed_polyline(&painter, &points, 3.0);
        let shapes = painter.ctx().graphics_mut(|graphics| {
            graphics
                .get(painter.layer_id())
                .map_or(0, |list| list.next_idx().0)
        });

        // Four dash periods over the run, so four lit runs — proof the gaps are
        // actually left unpainted rather than the whole line being drawn.
        assert_eq!(shapes, 4);
    }

    #[test]
    fn packet_route_link_paints_clipped_dashes_and_a_direction_whisker() {
        let ctx = egui::Context::default();
        let color = egui::Color32::LIGHT_BLUE;
        let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            let bounds = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(180.0, 110.0));
            super::paint_dashed_route_link(
                &ui.painter().with_clip_rect(bounds),
                egui::pos2(-10_000.0, 50.0),
                egui::pos2(10_000.0, 50.0),
                color,
            );
        });
        let lines = output.shapes.iter().filter_map(|shape| match &shape.shape {
            egui::Shape::LineSegment { points, stroke } if stroke.color == color => Some(points),
            _ => None,
        });
        let (dashes, whiskers): (Vec<&[egui::Pos2; 2]>, Vec<&[egui::Pos2; 2]>) =
            lines.partition(|points| (points[0].y - points[1].y).abs() < 0.01);
        assert!(dashes.len() > 5 && dashes.len() < 20);
        assert!(dashes.windows(2).all(|pair| pair[0][1].x < pair[1][0].x));
        assert_eq!(whiskers.len(), 1);
        assert!(whiskers[0][0].x > whiskers[0][1].x);
    }

    #[test]
    fn link_emphasis_bolds_selected_links_and_fades_the_rest() {
        let selection = std::collections::HashSet::from([1, 3]);

        // Nothing selected renders exactly as before.
        assert_eq!(
            link_selection_emphasis(&std::collections::HashSet::new(), 1, 2),
            LinkSelectionEmphasis::NEUTRAL
        );

        // Touching any selected node counts, from either end.
        for (src, dst) in [(1, 2), (2, 1), (2, 3), (1, 3)] {
            let emphasis = link_selection_emphasis(&selection, src, dst);
            assert_eq!(emphasis.width_scale, LINK_SELECTED_WIDTH_SCALE);
            assert_eq!(emphasis.alpha_scale, 1.0);
        }

        // Links clear of the selection stay their normal width but dim.
        let unrelated = link_selection_emphasis(&selection, 2, 4);
        assert_eq!(unrelated.width_scale, 1.0);
        assert_eq!(unrelated.alpha_scale, LINK_UNRELATED_ALPHA_SCALE);
    }

    #[test]
    fn fading_a_link_color_is_multiplicative() {
        let translucent = egui::Color32::from_black_alpha(150);
        let faded = fade_color(translucent, LINK_UNRELATED_ALPHA_SCALE);

        // Already-transparent colors only ever get dimmer, never brighter.
        assert!(faded.a() < translucent.a());
        // A neutral (or greater) scale leaves the color untouched.
        assert_eq!(fade_color(translucent, 1.0), translucent);
    }

    #[test]
    fn shared_vector_edge_has_one_owner() {
        let occupied = std::collections::HashSet::from([(0, 0), (1, 0)]);
        assert!(owns_site_finder_edge((0, 0), (1, 0), &occupied));
        assert!(!owns_site_finder_edge((1, 0), (0, 0), &occupied));
        assert!(owns_site_finder_edge((0, 0), (0, -1), &occupied));
    }

    #[test]
    fn vector_edge_order_matches_axial_neighbors() {
        let resolution = 100.0;
        let lat_to_m = crate::engine::site_finder::GRID_LAT_M_PER_DEG;
        let lon_to_m = crate::engine::site_finder::GRID_LON_M_PER_DEG;
        let corners: [(f64, f64); 6] = std::array::from_fn(|index| {
            let angle = (30.0 + index as f64 * 60.0).to_radians();
            (resolution * angle.cos(), resolution * angle.sin())
        });

        for edge_index in 0..6 {
            let a = corners[edge_index];
            let b = corners[(edge_index + 1) % 6];
            // Move just beyond the edge midpoint into the neighboring hex.
            let x = (a.0 + b.0) * 0.5 * 1.01;
            let y = (a.1 + b.1) * 0.5 * 1.01;
            let actual = crate::engine::site_finder::latlon_to_hex_global(
                y / lat_to_m,
                x / lon_to_m,
                resolution,
            );
            assert_eq!(actual, SITE_FINDER_EDGE_NEIGHBORS[edge_index]);
        }
    }

    #[test]
    fn vector_line_is_one_batched_antialiased_strip() {
        let mut mesh = egui::Mesh::default();
        add_line_quad(
            &mut mesh,
            egui::pos2(0.0, 0.0),
            egui::pos2(10.0, 0.0),
            1.0,
            egui::Color32::BLACK,
        );
        assert_eq!(mesh.vertices.len(), 8);
        assert_eq!(mesh.indices.len(), 18);
    }

    #[test]
    fn subdivision_threshold_only_marks_the_actual_parent() {
        let parent_resolution = 90.0;
        for (q, r) in [(0, 0), (37, -12), (-5_000, 9_000)] {
            let (lat, lon) =
                crate::engine::site_finder::hex_to_latlon_global(q, r, parent_resolution);
            let children = crate::engine::site_finder::subdivide_hex(lat, lon, parent_resolution);
            let refined = refined_parents(children.into_iter(), parent_resolution);
            assert_eq!(refined, std::collections::HashSet::from([(q, r)]));
        }
    }

    #[test]
    fn a_legacy_cluster_of_child_centers_still_marks_its_parent() {
        // Pre-alignment scans placed children off the lattice; four inside one parent suffice.
        let parent_resolution = 90.0;
        let (lat, lon) = crate::engine::site_finder::hex_to_latlon_global(3, 4, parent_resolution);
        let nudge = 1e-5;
        let children = (0..MIN_CHILD_CENTERS_FOR_REFINED_PARENT)
            .map(|i| (lat + nudge * i as f64 * 0.1, lon + nudge));
        assert!(refined_parents(children, parent_resolution).contains(&(3, 4)));
    }

    #[test]
    fn ham_score_lookup_prefers_the_finest_loaded_site_finder_tier() {
        let result = |resolution_m, score| crate::app::SiteFinderResult {
            explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                calculation: None,
                diversity: None,
                evaluated_origin: None,
            }),
            lat: 47.61,
            lon: -122.33,
            score,
            base_score: score,
            count_good: 0,
            count_fair: 0,
            count_marg: 0,
            count_none: 0,
            count_unavailable: 0,
            resolution_m,
        };
        let lookup =
            HamSiteScoreLookup::new(&[result(500.0, 2.0)], &[result(100.0, 9.0)]).expect("lookup");

        assert_eq!(lookup.score(47.61, -122.33), Some(9.0));
    }

    #[test]
    fn ham_marker_class_symbol_is_compact_and_explicit() {
        assert_eq!(ham_operator_class_symbol("t"), "T");
        assert_eq!(ham_operator_class_symbol(" G "), "G");
        assert_eq!(ham_operator_class_symbol(""), "?");
    }

    #[test]
    fn ham_score_lookup_finds_nearby_points_inside_a_loaded_cell() {
        let result = crate::app::SiteFinderResult {
            explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                calculation: None,
                diversity: None,
                evaluated_origin: None,
            }),
            lat: 47.61,
            lon: -122.33,
            score: 7.0,
            base_score: 7.0,
            count_good: 0,
            count_fair: 0,
            count_marg: 0,
            count_none: 0,
            count_unavailable: 0,
            resolution_m: 500.0,
        };
        let lookup = HamSiteScoreLookup::new(&[result], &[]).expect("lookup");
        let point_32_m_north = 47.61 + 32.0 / 111_320.0;

        assert_eq!(lookup.score(point_32_m_north, -122.33), Some(7.0));
        assert_eq!(lookup.score(47.61 + 700.0 / 111_320.0, -122.33), None);
    }

    #[test]
    fn ham_score_lookup_uses_local_longitude_scale_at_high_latitudes() {
        let result = |lat, lon, score| crate::app::SiteFinderResult {
            explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                calculation: None,
                diversity: None,
                evaluated_origin: None,
            }),
            lat,
            lon,
            score,
            base_score: score,
            count_good: 0,
            count_fair: 0,
            count_marg: 0,
            count_none: 0,
            count_unavailable: 0,
            resolution_m: 500.0,
        };
        // Including a distant low-latitude result must not distort the spatial
        // index used for an Alaska result in the same resolution tier.
        let lookup =
            HamSiteScoreLookup::new(&[result(0.0, 0.0, 1.0), result(71.0, -156.0, 8.0)], &[])
                .expect("lookup");
        let point_520_m_east = -156.0 + 520.0 / (111_320.0 * 71.0_f64.to_radians().cos());

        assert_eq!(lookup.score(71.0, point_520_m_east), Some(8.0));
    }
}
