use super::*;

const MAX_VISIBLE_VECTOR_HEXES: usize = 30_000;
const MAX_VISIBLE_SUBPIXEL_HEXES: usize = 2_000;
const MIN_VECTOR_FILL_RADIUS_PX: f32 = 0.35;
const MIN_VECTOR_OUTLINE_RADIUS_PX: f32 = 2.5;
pub(super) const MIN_CHILD_CENTERS_FOR_REFINED_PARENT: usize = 4;
// Neighbor across each edge between pointy-hex corners at 30° + n·60°.
pub(super) const SITE_FINDER_EDGE_NEIGHBORS: [(i32, i32); 6] =
    [(0, 1), (-1, 1), (-1, 0), (0, -1), (1, -1), (1, 0)];

/// Coarse cells (at `coarse_resolution`) that a finer tier of `children` subdivides.
///
/// Children sit on the global lattice at half resolution, so a subdivided parent has a child
/// exactly on its own center; its six other children lie on its edges, where binning them is a
/// floating-point coin toss. Scans saved before children were lattice-aligned have no exact
/// center child, so a parent holding `MIN_CHILD_CENTERS_FOR_REFINED_PARENT` child centers also
/// counts.
pub(super) fn refined_parents(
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

/// Everything a cached Site Finder vector mesh depends on, with floats stored as bits so the key
/// is `Hash`/`Eq` and a one-ulp pan counts as a change.
#[derive(Clone, Copy, Hash, PartialEq)]
pub(super) struct SiteFinderVectorViewKey {
    pub(super) revision: u64,
    pub(super) scan_version: u64,
    pub(super) result_count: usize,
    pub(super) center_lon_bits: u64,
    pub(super) center_lat_bits: u64,
    pub(super) zoom_bits: u64,
    pub(super) clip_rect_bits: [u32; 4],
    pub(super) opacity_bits: u32,
    pub(super) multiply: bool,
}

pub(crate) struct SiteFinderVectorTier {
    pub(super) fill: std::sync::Arc<egui::Mesh>,
    outline: std::sync::Arc<egui::Mesh>,
}

pub(crate) struct SiteFinderVectorCache {
    key: SiteFinderVectorViewKey,
    pub(super) tiers: Vec<SiteFinderVectorTier>,
    multiply_callback: Option<egui::PaintCallback>,
    pub(super) raster_lod: bool,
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
    pub(super) snapshot: Option<SiteFinderResultsSnapshot>,
    ready_snapshot: Option<SiteFinderResultsSnapshot>,
}

#[derive(Clone)]
pub(super) struct SiteFinderResultsSnapshot {
    revision: u64,
    pub(super) results: std::sync::Arc<crate::site_results::SiteResults>,
    pub(super) overlays: std::sync::Arc<crate::site_results::SiteResults>,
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
    pub(super) fn get_or_create<'a>(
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
pub(super) const SITE_FINDER_RASTER_PREVIEW_MIN_HEXES: usize = 10_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct SiteFinderRasterKey {
    pub(super) revision: u64,
    pub(super) scan_version: u64,
    pub(super) zoom_bits: u32,
    pub(super) opacity_bits: u32,
    pub(super) multiply: bool,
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
    pub(super) fn can_display(
        &self,
        scan: u64,
        opacity: f32,
        blend: crate::map::tiles::OverlayBlendMode,
        results: &crate::site_results::SiteResults,
        overlays: &crate::site_results::SiteResults,
    ) -> bool {
        self.ready_has_image
            && self.ready_key.is_some_and(|key| {
                key.scan_version == scan
                    && key.opacity_bits == opacity.to_bits()
                    && key.multiply == (blend == crate::map::tiles::OverlayBlendMode::Multiply)
            })
            && self
                .ready_snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.is_prefix_of(results, overlays))
    }

    pub(super) fn callback_revision(&self) -> usize {
        self.ready_key
            .map(|key| {
                (key.revision as usize).wrapping_mul(31)
                    ^ (key.zoom_bits as usize)
                    ^ (key.opacity_bits as usize)
            })
            .unwrap_or_default()
    }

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

pub(super) struct SiteFinderRaster {
    pub(super) key: SiteFinderRasterKey,
    pub(super) bounds: (f64, f64, f64, f64),
    pub(super) size: [u32; 2],
    pub(super) image: egui::ColorImage,
    pub(super) multiply_pixels: std::sync::Arc<[u8]>,
}

pub(super) struct SiteFinderRasterInput<'a> {
    pub(super) results: &'a std::sync::Arc<crate::site_results::SiteResults>,
    pub(super) overlays: &'a std::sync::Arc<crate::site_results::SiteResults>,
    pub(super) zoom: f32,
    pub(super) opacity: f32,
    pub(super) revision: u64,
    pub(super) scan_version: u64,
    pub(super) blend_mode: crate::map::tiles::OverlayBlendMode,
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
pub(super) fn add_line_quad(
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
pub(super) fn owns_site_finder_edge(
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

pub(super) fn ham_operator_class_symbol(operator_class: &str) -> String {
    operator_class
        .trim()
        .chars()
        .next()
        .map(|symbol| symbol.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string())
}

pub(super) struct SiteFinderVectorRenderInput<'a> {
    pub(super) clip_rect: egui::Rect,
    pub(super) projector: &'a walkers::Projector,
    pub(super) zoom: f64,
    pub(super) results: &'a std::sync::Arc<crate::site_results::SiteResults>,
    pub(super) overlays: &'a std::sync::Arc<crate::site_results::SiteResults>,
    pub(super) opacity: f32,
    pub(super) blend_mode: crate::map::tiles::OverlayBlendMode,
    pub(super) revision: u64,
    pub(super) scan_version: u64,
}

/// Paints the Site Finder results as vector hexes and returns whether it drew anything.
///
/// Geometry is built on a rayon worker from a snapshot of the results and swapped into `cache`
/// when finished; until then the previous cache keeps painting if it is the same view and the
/// results only grew. `false` means the caller should show the raster preview instead (too many
/// hexes on screen, or nothing built yet). Cheap enough for every frame on the UI thread.
pub(super) fn paint_site_finder_vector_overlay(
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

/// Consecutive results that share one resolution; recursive scans append finer tiers.
struct ResolutionTier<'a> {
    resolution_bits: u64,
    results: Vec<&'a SiteFinderResult>,
}

/// Screen corners of a Site Finder hex.
///
/// The grid's longitude scale is fixed, so a cell is not a regular hexagon in ground meters away
/// from the reference latitude. Drawing one anyway leaves gaps or overlaps between columns.
fn site_finder_hex_corners(center: egui::Pos2, radius: f32, lat: f64) -> [egui::Pos2; 6] {
    let x_radius = radius * crate::engine::site_finder::hex_ground_x_scale(lat) as f32;
    std::array::from_fn(|index| {
        let angle = (30.0 + index as f32 * 60.0).to_radians();
        egui::pos2(
            center.x + x_radius * angle.cos(),
            center.y - radius * angle.sin(),
        )
    })
}

fn bounds_of_corners(corners: &[egui::Pos2; 6]) -> egui::Rect {
    egui::Rect::from_points(corners)
}

/// Finer-tier hexes (as `(tier, index)`) keyed by the cell of `coarse_resolution_m` that holds
/// their center. Only tiers after `tier_index` with a strictly smaller resolution are included.
fn bin_finer_hexes(
    tiers: &[ResolutionTier<'_>],
    tier_index: usize,
    coarse_resolution_m: f64,
) -> std::collections::HashMap<(i32, i32), Vec<(usize, usize)>> {
    let mut cells: std::collections::HashMap<(i32, i32), Vec<(usize, usize)>> =
        std::collections::HashMap::new();
    for (finer_index, finer) in tiers.iter().enumerate().skip(tier_index + 1) {
        if f64::from_bits(finer.resolution_bits) >= coarse_resolution_m {
            continue;
        }
        for (result_index, result) in finer.results.iter().enumerate() {
            let cell = crate::engine::site_finder::latlon_to_hex_global(
                result.lat,
                result.lon,
                coarse_resolution_m,
            );
            cells
                .entry(cell)
                .or_default()
                .push((finer_index, result_index));
        }
    }
    cells
}

/// Screen corners of the finer hexes that can overlap the coarse hex at `coord`, whose corner
/// bounds are `coarse_bounds`. A finer hex has its center in that cell or one of its six
/// neighbors. Hexes too small to be filled are skipped, since they are never painted.
fn finer_hex_cutters(
    cells: &std::collections::HashMap<(i32, i32), Vec<(usize, usize)>>,
    tiers: &[ResolutionTier<'_>],
    projector: &walkers::Projector,
    coord: (i32, i32),
    coarse_bounds: egui::Rect,
) -> Vec<[egui::Pos2; 6]> {
    let mut cutters = Vec::new();
    if cells.is_empty() {
        return cutters;
    }
    let neighborhood = std::iter::once((0, 0)).chain(SITE_FINDER_EDGE_NEIGHBORS);
    for (dq, dr) in neighborhood {
        let Some(members) = cells.get(&(coord.0 + dq, coord.1 + dr)) else {
            continue;
        };
        for &(tier, index) in members {
            let finer = tiers[tier].results[index];
            let position = Position::new(finer.lon, finer.lat);
            let radius = f64::from_bits(tiers[tier].resolution_bits) as f32
                * projector.scale_pixel_per_meter(position);
            if radius < MIN_VECTOR_FILL_RADIUS_PX {
                continue;
            }
            let center = projector.project(position).to_pos2();
            let corners = site_finder_hex_corners(center, radius, finer.lat);
            if coarse_bounds.intersects(bounds_of_corners(&corners)) {
                cutters.push(corners);
            }
        }
    }
    cutters
}

/// Adds a filled convex polygon as a triangle fan from its first vertex.
fn add_polygon_fill(mesh: &mut egui::Mesh, polygon: &[egui::Pos2], color: egui::Color32) {
    if polygon.len() < 3 {
        return;
    }
    let first = mesh.vertices.len() as u32;
    for point in polygon {
        add_mesh_vertex(mesh, *point, color);
    }
    for i in 1..polygon.len() as u32 - 1 {
        mesh.add_triangle(first, first + i, first + i + 1);
    }
}

/// Builds the per-resolution hex fill and outline meshes for the visible part of the results.
/// Runs on a worker. Returns `None` if `cancelled` is set; returns a `raster_lod` cache with no
/// meshes when too many hexes are visible (or too many are sub-pixel) for vector drawing.
pub(super) fn build_site_finder_vector_overlay(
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

    let mut tiers: Vec<ResolutionTier<'_>> = Vec::new();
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
            tiers.push(ResolutionTier {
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

    for tier_index in 0..tiers.len() {
        if cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
            return None;
        }
        let tier = &tiers[tier_index];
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

        // Finer tiers are painted over this one, so their hexes are knocked out of it rather
        // than blended on top. Binned by this tier's lattice so each hex only inspects its own
        // cell and the six around it.
        let finer_cells = bin_finer_hexes(&tiers, tier_index, resolution_m);

        for (index, result) in tier.results.iter().copied().enumerate() {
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

            let corners = site_finder_hex_corners(center, radius, result.lat);
            let coord = crate::engine::site_finder::latlon_to_hex_global(
                result.lat,
                result.lon,
                resolution_m,
            );
            let cutters = finer_hex_cutters(
                &finer_cells,
                &tiers,
                projector,
                coord,
                bounds_of_corners(&corners),
            );
            let color = site_finder_heat_color(result.score, min_score, max_score, fill_alpha);
            if cutters.is_empty() {
                add_hex_fill(&mut fill, center, &corners, color);
            } else {
                for piece in crate::app::ui::hex_knockout::knock_out_fill(&corners, &cutters) {
                    add_polygon_fill(&mut fill, &piece, color);
                }
            }

            if radius >= MIN_VECTOR_OUTLINE_RADIUS_PX {
                if refined_coords_by_tier[tier_index].contains(&coord) {
                    continue;
                }
                for edge_index in 0..6 {
                    let direction = SITE_FINDER_EDGE_NEIGHBORS[edge_index];
                    let neighbor = (coord.0 + direction.0, coord.1 + direction.1);
                    // Lexicographic ownership draws every shared edge once;
                    // missing neighbors still get a complete exterior edge.
                    if !owns_site_finder_edge(coord, neighbor, &occupied) {
                        continue;
                    }
                    let start = corners[edge_index];
                    let end = corners[(edge_index + 1) % 6];
                    if cutters.is_empty() {
                        add_line_quad(&mut outline, start, end, 1.0, outline_color);
                    } else {
                        for (start, end) in
                            crate::app::ui::hex_knockout::knock_out_segment(start, end, &cutters)
                        {
                            add_line_quad(&mut outline, start, end, 1.0, outline_color);
                        }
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
pub(super) fn poll_site_finder_raster(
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

pub(super) fn show_site_target_picker_banner(
    ui: &egui::Ui,
    viewport: egui::Rect,
    target_count: usize,
) -> bool {
    let mut done = false;
    let prompt = format!(
        "Click the map to add a target point, or click a node to toggle it · {target_count} / {} selected",
        crate::engine::site_assumptions::MAX_TARGET_POINTS
    );
    egui::Area::new(egui::Id::new("site_target_picker_header"))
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
                            .button("Done (Esc)")
                            .on_hover_text("Exit Site Finder target picking mode.")
                            .clicked()
                        {
                            done = true;
                        }
                    });
                });
        });
    done
}

pub(super) struct DisplaySiteTarget {
    pub(super) tag: String,
    pub(super) lat: f64,
    pub(super) lon: f64,
    pub(super) is_node: bool,
}

pub(super) struct HighlightedTargetLinks {
    pub(super) origin: (f64, f64),
    pub(super) links: Vec<(f64, f64, Option<f64>)>,
    pub(super) thresholds: [f64; 3],
}

pub(super) fn paint_site_finder_targets(
    painter: &egui::Painter,
    projector: &walkers::Projector,
    targets: &[DisplaySiteTarget],
    highlighted_links: Option<&HighlightedTargetLinks>,
) {
    if let Some(highlighted) = highlighted_links {
        let origin_px = projector
            .project(Position::new(highlighted.origin.1, highlighted.origin.0))
            .to_pos2();
        for &(t_lat, t_lon, margin_db) in &highlighted.links {
            let target_px = projector.project(Position::new(t_lon, t_lat)).to_pos2();
            let color = match margin_db {
                Some(m) if m >= highlighted.thresholds[0] => {
                    egui::Color32::from_rgba_unmultiplied(46, 204, 113, 210)
                }
                Some(m) if m >= highlighted.thresholds[1] => {
                    egui::Color32::from_rgba_unmultiplied(154, 205, 50, 210)
                }
                Some(m) if m >= highlighted.thresholds[2] => {
                    egui::Color32::from_rgba_unmultiplied(243, 156, 18, 210)
                }
                Some(_) => egui::Color32::from_rgba_unmultiplied(231, 76, 60, 210),
                None => egui::Color32::from_rgba_unmultiplied(150, 150, 150, 180),
            };
            // Same casing as the network links (`LINK_BASE_STROKE_WIDTH` + 2 px of 150-alpha
            // black), dashed identically so the outline hugs every dash. Without it these
            // lines vanish into the score heatmap beneath them.
            for (width, stroke_color) in [
                (
                    LINK_BASE_STROKE_WIDTH + 2.0,
                    egui::Color32::from_black_alpha(150),
                ),
                (LINK_BASE_STROKE_WIDTH, color),
            ] {
                painter.add(egui::Shape::dashed_line(
                    &[origin_px, target_px],
                    egui::Stroke::new(width, stroke_color),
                    6.0,
                    4.0,
                ));
            }
        }
    }

    let accent = egui::Color32::from_rgb(0, 210, 211);
    for target in targets {
        let center = projector
            .project(Position::new(target.lon, target.lat))
            .to_pos2();
        if target.is_node {
            painter.circle_stroke(center, 11.5, egui::Stroke::new(2.2, egui::Color32::BLACK));
            painter.circle_stroke(center, 10.5, egui::Stroke::new(2.0, accent));
        } else {
            painter.circle_filled(
                center,
                6.0,
                egui::Color32::from_rgba_unmultiplied(0, 210, 211, 210),
            );
            painter.circle_stroke(center, 6.0, egui::Stroke::new(1.8, egui::Color32::BLACK));
            painter.circle_stroke(center, 10.0, egui::Stroke::new(1.5, accent));
        }
        let label_pos = center + egui::vec2(12.0, -10.0);
        painter.text(
            label_pos + egui::vec2(1.0, 1.0),
            egui::Align2::LEFT_CENTER,
            &target.tag,
            egui::FontId::proportional(11.0),
            egui::Color32::from_black_alpha(220),
        );
        painter.text(
            label_pos,
            egui::Align2::LEFT_CENTER,
            &target.tag,
            egui::FontId::proportional(11.0),
            egui::Color32::WHITE,
        );
    }
}
