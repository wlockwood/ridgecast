//! Candidate-site evaluation and Site Finder score processing.
//!
//! Site scans run outside the UI thread, share cancellation generations with
//! their owner, and stream bounded result chunks back to the application.

pub use super::site_assumptions::{
    EvaluatedSiteOrigin, SiteFinderRadioAssumptions, SiteOriginReference, SiteScanAssumptions,
    SiteScanMode,
};
use crate::engine::gpu::GpuEngine;
use crate::engine::terrain::{RasterBounds, TerrainManager};
use crate::jobs::{SiteFinderPhase, SiteFinderResult, SiteFinderUpdate};
use rayon::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Coverage the network already provides, binned onto the global hex grid so a
/// scan can skip sample points that are already served.
#[derive(Clone)]
pub struct ExistingCoverageFilter {
    pub map: std::collections::HashMap<(i32, i32), f32>,
    pub resolution_m: f64,
    pub cutoff_db: f64,
}

impl ExistingCoverageFilter {
    /// Bins `(lat, lon, snr_db)` coverage samples onto the global grid at
    /// `resolution_m`, keeping the strongest SNR in each cell.
    pub fn from_points(points: &[(f64, f64, f32)], resolution_m: f64, cutoff_db: f64) -> Self {
        let mut map = std::collections::HashMap::with_capacity(points.len());
        for &(lat, lon, snr) in points {
            let entry = map
                .entry(latlon_to_hex_global(lat, lon, resolution_m))
                .or_insert(f32::NEG_INFINITY);
            *entry = entry.max(snr);
        }
        Self {
            map,
            resolution_m,
            cutoff_db,
        }
    }
}

/// Unbinned existing coverage handed to a scan. Binning a large coverage run
/// is too slow for the UI thread, so the scan's worker builds the filter.
#[derive(Clone)]
pub struct ExistingCoverageSource {
    pub points: Arc<Vec<(f64, f64, f32)>>,
    pub resolution_m: f64,
    pub cutoff_db: f64,
}

impl ExistingCoverageSource {
    pub fn build(&self) -> ExistingCoverageFilter {
        ExistingCoverageFilter::from_points(&self.points, self.resolution_m, self.cutoff_db)
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Default)]
pub struct SiteScoreBreakdown {
    pub score: f32,
    pub count_good: i32,
    pub count_fair: i32,
    pub count_marg: i32,
    pub count_none: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calculation: Option<crate::jobs::SiteScoreCalculation>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub count_unavailable: u32,
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

/// Pointy-top axial `(q, r)` hex containing `(lat, lon)` for cells of radius `sf_res` meters,
/// using the supplied meters-per-degree scales. Rounds in cube coordinates (the component with
/// the largest rounding error is re-derived) so every point lands in exactly one cell.
pub fn latlon_to_hex_local(
    lat: f64,
    lon: f64,
    sf_res: f64,
    lat_to_m: f64,
    lon_to_m: f64,
) -> (i32, i32) {
    let x = lon * lon_to_m;
    let y = lat * lat_to_m;
    let q = (3.0f64.sqrt() / 3.0 * x - 1.0 / 3.0 * y) / sf_res;
    let r = (2.0 / 3.0 * y) / sf_res;

    let frac_s = -q - r;
    let mut q_round = q.round();
    let mut r_round = r.round();
    let s_round = frac_s.round();
    let q_diff = (q_round - q).abs();
    let r_diff = (r_round - r).abs();
    let s_diff = (s_round - frac_s).abs();
    if q_diff > r_diff && q_diff > s_diff {
        q_round = -r_round - s_round;
    } else if r_diff > s_diff {
        r_round = -q_round - s_round;
    }
    (q_round as i32, r_round as i32)
}

/// Meters per degree of latitude the global hex grid is defined against.
pub const GRID_LAT_M_PER_DEG: f64 = 111_320.0;

/// Meters per degree of longitude the global hex grid is defined against —
/// `111320 · cos(45°)`.
///
/// This is deliberately one constant rather than `cos(latitude)`. The grid is
/// anchored at (0, 0), so any real site sits on the order of 10^5 cells east of
/// the origin. A longitude scale that varies with latitude therefore slides the
/// whole lattice sideways by *many cells* from one row to the next: at 47° a
/// single row's worth of latitude changes the scale by ~1.3e-5, which against a
/// 9200 km easting is a 117 m shift — more than two cells at 50 m resolution.
/// The grid shears instead of tiling, which is what made coverage hexes land
/// off-center and jitter as a node moved.
///
/// Fixing the scale makes the projection a plain affine map, so the forward and
/// inverse are exact inverses and the lattice tiles everywhere. The cost is
/// that a cell's east-west ground size is `cos(latitude)/cos(45°)` of nominal:
/// within 5% across the mid-latitudes, 1.41x at the equator, 0.71x at 60°.
pub const GRID_LON_M_PER_DEG: f64 = 111_320.0 * std::f64::consts::FRAC_1_SQRT_2;

/// Cell containing a point on the global grid anchored at (0, 0); `sf_res` is the cell radius in
/// meters. See `GRID_LON_M_PER_DEG` for why the longitude scale is fixed.
pub fn latlon_to_hex_global(lat: f64, lon: f64, sf_res: f64) -> (i32, i32) {
    latlon_to_hex_local(lat, lon, sf_res, GRID_LAT_M_PER_DEG, GRID_LON_M_PER_DEG)
}

/// Exact inverse of [`latlon_to_hex_global`] at the cell's center, as `(lat, lon)` degrees.
pub fn hex_to_latlon_global(q: i32, r: i32, sf_res: f64) -> (f64, f64) {
    let y = sf_res * (1.5 * r as f64);
    let x = sf_res * (3.0f64.sqrt() * q as f64 + 3.0f64.sqrt() / 2.0 * r as f64);
    (y / GRID_LAT_M_PER_DEG, x / GRID_LON_M_PER_DEG)
}

/// The six `(lat, lon)` corners of a cell, pointy-topped, in the same
/// projection the cell coordinates come from.
///
/// Callers must draw cells from this rather than from a hexagon sized in ground
/// meters: the grid's longitude scale is fixed, so a cell's east-west extent in
/// ground meters varies with latitude and a "regular" hexagon leaves gaps or
/// overlaps away from the reference latitude.
pub fn hex_cell_polygon(q: i32, r: i32, sf_res: f64) -> [(f64, f64); 6] {
    let (lat, lon) = hex_to_latlon_global(q, r, sf_res);
    std::array::from_fn(|index| {
        let angle = (60.0 * index as f64 - 30.0).to_radians();
        (
            lat + sf_res * angle.sin() / GRID_LAT_M_PER_DEG,
            lon + sf_res * angle.cos() / GRID_LON_M_PER_DEG,
        )
    })
}

/// How wide a cell is east-west, in ground meters, relative to its nominal
/// size. Screen drawing that sizes a hexagon in ground meters must scale its
/// horizontal radius by this to match [`hex_cell_polygon`].
pub fn hex_ground_x_scale(lat: f64) -> f64 {
    111_320.0 * lat.to_radians().cos().abs().max(0.01) / GRID_LON_M_PER_DEG
}

const NUM_RAYS: usize = 360;
const PROFILE_POINTS: usize = 64;
// Score range: each ray scores `PROFILE_POINTS - 1` samples, worth +1 at best (Good, full
// weight) and -0.1 at worst (no coverage), summed over all rays.
pub const SITE_SCORE_MIN: f32 = -(NUM_RAYS as f32 * (PROFILE_POINTS - 1) as f32 * 0.1);
pub const SITE_SCORE_MAX: f32 = NUM_RAYS as f32 * (PROFILE_POINTS - 1) as f32;

/// Bounding box of terrain a scan needs: the scan bounds, or just the given `points` when
/// non-empty, padded by `range_m` on every side. Longitude padding widens with latitude (cosine
/// clamped at 0.01, latitude capped at 89 degrees) so high-latitude scans still reach `range_m`.
pub fn required_terrain_bounds(
    scan_bounds: (f64, f64, f64, f64),
    points: Option<&[(f64, f64)]>,
    range_m: f64,
) -> RasterBounds {
    let (mut west, mut south, mut east, mut north) =
        (scan_bounds.0, scan_bounds.1, scan_bounds.2, scan_bounds.3);
    if let Some(points) = points
        && !points.is_empty()
    {
        west = points
            .iter()
            .map(|(_, lon)| *lon)
            .fold(f64::INFINITY, f64::min);
        east = points
            .iter()
            .map(|(_, lon)| *lon)
            .fold(f64::NEG_INFINITY, f64::max);
        south = points
            .iter()
            .map(|(lat, _)| *lat)
            .fold(f64::INFINITY, f64::min);
        north = points
            .iter()
            .map(|(lat, _)| *lat)
            .fold(f64::NEG_INFINITY, f64::max);
    }
    let latitude_padding = range_m.max(0.0) / 111_320.0;
    let outer_latitude = (south.abs().max(north.abs()) + latitude_padding).min(89.0);
    let longitude_padding =
        range_m.max(0.0) / (111_320.0 * outer_latitude.to_radians().cos().abs().max(0.01));
    RasterBounds {
        west: (west - longitude_padding).clamp(-180.0, 180.0),
        south: (south - latitude_padding).clamp(-90.0, 90.0),
        east: (east + longitude_padding).clamp(-180.0, 180.0),
        north: (north + latitude_padding).clamp(-90.0, 90.0),
    }
}

/// Runs `operation` inside `pool` when given (so nested rayon work uses that pool's thread
/// budget), otherwise on the current thread/global pool.
fn in_parallel_pool<R: Send>(
    pool: Option<&rayon::ThreadPool>,
    operation: impl FnOnce() -> R + Send,
) -> R {
    if let Some(pool) = pool {
        pool.install(operation)
    } else {
        operation()
    }
}

/// How the transmit site's position/elevation is sampled within each hex.
// Variant names are serialized in persisted settings, so shortening them would
// break existing configuration files for cosmetic lint compliance.
#[allow(clippy::enum_variant_names)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum SiteSampleMode {
    /// Single elevation sample at the hex center (legacy behavior).
    HexCenter,
    /// Average ground elevation across the hex, antenna at the center.
    HexAverage,
    /// Antenna placed at the highest ground point in the hex.
    HexHighest,
    /// Antenna placed on top of the tallest ground + clutter (tree/building) in the hex.
    HexHighestLandCover,
}

impl SiteSampleMode {
    pub const ALL: [SiteSampleMode; 4] = [
        SiteSampleMode::HexCenter,
        SiteSampleMode::HexAverage,
        SiteSampleMode::HexHighest,
        SiteSampleMode::HexHighestLandCover,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SiteSampleMode::HexCenter => "Height at Hex Center",
            SiteSampleMode::HexAverage => "Average Height in Hex",
            SiteSampleMode::HexHighest => "Highest Point in Hex",
            SiteSampleMode::HexHighestLandCover => "Highest Point on Land Cover",
        }
    }
}

/// The coverage-color band at or above which a sample point counts as already
/// served when a scan skips existing coverage. Resolved against the network's
/// own SNR thresholds so it tracks whatever the coverage map shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub enum ExistingCoverageThreshold {
    Marginal,
    #[default]
    Fair,
    Good,
}

impl ExistingCoverageThreshold {
    pub const ALL: [ExistingCoverageThreshold; 3] = [
        ExistingCoverageThreshold::Marginal,
        ExistingCoverageThreshold::Fair,
        ExistingCoverageThreshold::Good,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ExistingCoverageThreshold::Marginal => "Marginal or better",
            ExistingCoverageThreshold::Fair => "Fair or better",
            ExistingCoverageThreshold::Good => "Good only",
        }
    }

    /// The SNR cutoff this band starts at, given the network's thresholds.
    pub fn cutoff_db(self, snr_good: f64, snr_fair: f64, snr_marginal: f64) -> f64 {
        match self {
            ExistingCoverageThreshold::Marginal => snr_marginal,
            ExistingCoverageThreshold::Fair => snr_fair,
            ExistingCoverageThreshold::Good => snr_good,
        }
    }
}

/// Where a site's rays radiate from, and what the TX stands on.
struct SiteOrigin {
    lat: f64,
    lon: f64,
    /// Overrides the profile's first elevation sample when set.
    /// Includes canopy height when `on_canopy` is true.
    elev_override: Option<f64>,
    /// TX antenna stands on top of the clutter rather than under it.
    on_canopy: bool,
}

impl SiteOrigin {
    /// The origin recorded with a result. `None` when no measured elevation exists (terrain
    /// fell back to a default) or it is not finite, so a guessed elevation is never published.
    fn published(&self, mode: SiteSampleMode, tm: &TerrainManager) -> Option<EvaluatedSiteOrigin> {
        let elevation_m = if let Some(elevation) = self.elev_override {
            elevation
        } else {
            let sample = tm.get_elevation_sample_blocking(self.lat, self.lon);
            if sample.source == crate::engine::terrain::ElevationSource::Fallback {
                return None;
            }
            sample.elevation_m
        };
        elevation_m.is_finite().then_some(EvaluatedSiteOrigin {
            lat: self.lat,
            lon: self.lon,
            elevation_m,
            reference: if self.on_canopy {
                SiteOriginReference::CanopyTop
            } else if mode == SiteSampleMode::HexAverage && self.elev_override.is_some() {
                SiteOriginReference::AverageTerrain
            } else {
                SiteOriginReference::Terrain
            },
        })
    }
}

/// Samples a small grid of points inside the hex to pick the TX origin per
/// `SiteSampleMode`. Falls back to the hex center if no sample is usable or the scan is
/// cancelled. Uses blocking terrain lookups, so it must run on a worker.
#[allow(clippy::too_many_arguments)]
fn sample_site_origin(
    mode: SiteSampleMode,
    lat: f64,
    lon: f64,
    sf_res: f64,
    lat_to_m: f64,
    lon_to_m: f64,
    tm: &TerrainManager,
    lcm: &crate::engine::landcover::LandCoverManager,
    lcc: &crate::engine::landcover::LandCoverConfig,
    cancel_flag: Option<&AtomicU64>,
    active_version: u64,
) -> SiteOrigin {
    let footprint = SiteSamplingFootprint { lat_to_m, lon_to_m };
    let center = SiteOrigin {
        lat,
        lon,
        elev_override: None,
        on_canopy: false,
    };
    if mode == SiteSampleMode::HexCenter {
        return center;
    }

    const GRID: i32 = 5; // odd, so the hex center is one of the samples
    let mut sum = 0.0;
    let mut count = 0u32;
    let mut best_elev = f64::NEG_INFINITY;
    let mut best = (lat, lon);

    for gy in 0..GRID {
        for gx in 0..GRID {
            if cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed) != active_version) {
                return center;
            }
            let dx = (gx as f64 / (GRID - 1) as f64 * 2.0 - 1.0) * sf_res;
            let dy = (gy as f64 / (GRID - 1) as f64 * 2.0 - 1.0) * sf_res;
            // Pointy-topped hexagon inclusion test (matches the raster painter).
            if dx.abs() > 0.866_025_4 * sf_res || dx.abs() * 0.577_350_3 + dy.abs() > sf_res {
                continue;
            }
            let (p_lat, p_lon) = footprint.offset(lat, lon, dx, dy);
            let sample = tm.get_elevation_sample_blocking(p_lat, p_lon);
            let mut elev = sample.elevation_m;
            if sample.source == crate::engine::terrain::ElevationSource::Fallback
                || !elev.is_finite()
            {
                continue;
            }
            if mode == SiteSampleMode::HexHighestLandCover {
                lcm.load_cached_tile_for_point(p_lat, p_lon);
                let class = lcm
                    .generate_class_profile(
                        p_lat,
                        p_lon,
                        p_lat,
                        p_lon,
                        1,
                        cancel_flag,
                        active_version,
                    )
                    .first()
                    .copied()
                    .unwrap_or(0);
                // Class 0 means no land-cover data here; skip rather than assume bare ground.
                if class == 0 {
                    continue;
                }
                elev += lcc.clutter_height(class);
            }
            sum += elev;
            count += 1;
            if elev > best_elev {
                best_elev = elev;
                best = (p_lat, p_lon);
            }
        }
    }

    if count == 0 {
        return center;
    }

    match mode {
        SiteSampleMode::HexCenter => center,
        SiteSampleMode::HexAverage => SiteOrigin {
            lat,
            lon,
            elev_override: Some(sum / count as f64),
            on_canopy: false,
        },
        SiteSampleMode::HexHighest => SiteOrigin {
            lat: best.0,
            lon: best.1,
            elev_override: Some(best_elev),
            on_canopy: false,
        },
        SiteSampleMode::HexHighestLandCover => SiteOrigin {
            lat: best.0,
            lon: best.1,
            elev_override: Some(best_elev),
            on_canopy: true,
        },
    }
}

/// One projection for every possible origin and its conservative water bounds.
#[derive(Clone, Copy)]
struct SiteSamplingFootprint {
    lat_to_m: f64,
    lon_to_m: f64,
}

impl SiteSamplingFootprint {
    /// Offsets here are physical meters around a site, at the true-ground scale the caller chose
    /// (unlike the fixed grid scale used for cell indexing).
    fn offset(self, lat: f64, lon: f64, dx: f64, dy: f64) -> (f64, f64) {
        (lat + dy / self.lat_to_m, lon + dx / self.lon_to_m)
    }

    fn bounds(self, lat: f64, lon: f64, radius: f64) -> RasterBounds {
        let half_width = radius * 3.0f64.sqrt() / 2.0 / self.lon_to_m;
        let half_height = radius / self.lat_to_m;
        RasterBounds {
            west: lon - half_width,
            east: lon + half_width,
            south: lat - half_height,
            north: lat + half_height,
        }
    }
}

/// Child-to-parent radius ratio used by recursive Site Finder scans.
///
/// At 1/2 resolution, a center child and its six immediate neighbors fully
/// cover the parent hex. Adjacent parent clusters overlap at their boundary
/// children, which callers can deduplicate by child-grid coordinate.
pub const SUBDIVISION_RESOLUTION_RATIO: f64 = 0.5;

/// Retains only the requested leaders, preserving input order for score ties.
/// This avoids copying and sorting every retained candidate on a UI frame.
pub fn top_site_results<'a>(
    results: impl IntoIterator<Item = &'a SiteFinderResult>,
    limit: usize,
) -> Vec<SiteFinderResult> {
    // Hard cap keeps the insertion-sorted list cheap even if a caller asks for far more.
    let limit = limit.min(100);
    let mut best: Vec<SiteFinderResult> = Vec::with_capacity(limit);
    if limit == 0 {
        return best;
    }
    for result in results {
        if !result.score.is_finite()
            || (best.len() == limit && result.score <= best[limit - 1].score)
        {
            continue;
        }
        let position = best
            .iter()
            .position(|kept| kept.score < result.score)
            .unwrap_or(best.len());
        best.insert(position, result.clone());
        if best.len() > limit {
            best.pop();
        }
    }
    best
}

/// Centers of the seven child hexes in a nested cluster at half the parent's
/// resolution: one centered on the parent and its six immediate neighbors.
pub fn subdivide_hex(lat: f64, lon: f64, parent_res_m: f64) -> Vec<(f64, f64)> {
    let child_res = parent_res_m * SUBDIVISION_RESOLUTION_RATIO;
    const CHILD_OFFSETS: [(i32, i32); 7] =
        [(0, 0), (1, 0), (1, -1), (0, -1), (-1, 0), (-1, 1), (0, 1)];

    // Children are cells of the global lattice at the child resolution, so they bin the same way
    // coverage filtering and cluster suppression do. A lattice-aligned parent center is itself a
    // child-lattice center (axial (2q, 2r) at half resolution).
    let (center_q, center_r) = latlon_to_hex_global(lat, lon, child_res);
    CHILD_OFFSETS
        .into_iter()
        .map(|(q, r)| hex_to_latlon_global(center_q + q, center_r + r, child_res))
        .collect()
}

/// Per-site accumulator; rays can be tallied independently and merged.
#[derive(Default)]
struct Tally {
    score: f64,
    calculation: crate::jobs::SiteScoreCalculation,
    good: u32,
    fair: u32,
    marg: u32,
    none: u32,
    unavailable: u32,
    good_pts: Vec<(f64, f64, f64)>,
    fair_pts: Vec<(f64, f64, f64)>,
    marg_pts: Vec<(f64, f64, f64)>,
}

impl Tally {
    fn into_breakdown(self) -> SiteScoreBreakdown {
        SiteScoreBreakdown {
            score: self.score as f32,
            count_good: self.good as i32,
            count_fair: self.fair as i32,
            count_marg: self.marg as i32,
            count_none: self.none as i32,
            calculation: Some(self.calculation),
            count_unavailable: self.unavailable,
        }
    }

    fn merge(mut self, mut o: Tally) -> Tally {
        self.score += o.score;
        for index in 0..3 {
            self.calculation.weighted_samples[index] += o.calculation.weighted_samples[index];
        }
        if let Some(value) = o.calculation.noise_floor_min_dbm {
            self.calculation.noise_floor_min_dbm = Some(
                self.calculation
                    .noise_floor_min_dbm
                    .map_or(value, |old| old.min(value)),
            );
        }
        if let Some(value) = o.calculation.noise_floor_max_dbm {
            self.calculation.noise_floor_max_dbm = Some(
                self.calculation
                    .noise_floor_max_dbm
                    .map_or(value, |old| old.max(value)),
            );
        }
        self.good += o.good;
        self.fair += o.fair;
        self.marg += o.marg;
        self.none += o.none;
        self.unavailable += o.unavailable;
        self.good_pts.append(&mut o.good_pts);
        self.fair_pts.append(&mut o.fair_pts);
        self.marg_pts.append(&mut o.marg_pts);
        self
    }

    fn into_result(self, lat: f64, lon: f64, resolution_m: f64) -> SiteFinderResult {
        SiteFinderResult {
            explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                calculation: Some(self.calculation),
                diversity: None,
                evaluated_origin: None,
            }),
            lat,
            lon,
            score: self.score as f32,
            base_score: self.score as f32,
            count_good: self.good,
            count_fair: self.fair,
            count_marg: self.marg,
            count_none: self.none,
            count_unavailable: self.unavailable,
            resolution_m,
        }
    }
}

/// One ray of terrain (and optional land cover) data radiating out from a site.
struct RayData {
    site: usize,
    /// Elevations with clutter heights already added (they obstruct interior points).
    profile: Vec<f64>,
    /// Per-sample clutter heights; empty when land cover is off.
    clutter: Vec<f64>,
    /// Per-sample land cover classes; empty when land cover is off.
    classes: Vec<u8>,
    hlat: f64,
    hlon: f64,
}

/// Default fraction of normal value awarded to coverage over deep water (10%).
pub const DEFAULT_WATER_WEIGHT: f64 = 0.1;

/// Default toggle for attenuating water area scores by distance to the nearest coastline.
pub const DEFAULT_COASTLINE_ATTENUATION: bool = true;

/// Default characteristic coastline distance over which water scores attenuate (3 km).
pub const DEFAULT_COASTLINE_FALLOFF_M: f64 = 3000.0;

/// Determines if a point is water using land cover classification when available,
/// falling back to sea-level elevation heuristic. Class 0 is treated as "no data".
pub fn is_water_sample(class: Option<u8>, elevation_m: f64) -> bool {
    if let Some(c) = class
        && c != 0
    {
        c == crate::engine::landcover::LandCoverClass::OpenWater as u8
    } else {
        elevation_m <= 0.0
    }
}

/// Computes the distance (in meters) to the nearest land sample along the ray profile for each point.
/// Returns whether the ray contains any water samples.
///
/// Only the first 64 samples are examined (the water mask is a `u64`), which equals
/// `PROFILE_POINTS`. All-land rays get 0 and all-water rays `f64::MAX` ("no coast in sight").
pub fn compute_ray_coastline_distances(
    profile: &[f64],
    classes: &[u8],
    step_m: f64,
    dists_out: &mut [f64],
) -> bool {
    let len = profile.len();
    debug_assert!(dists_out.len() >= len);

    let mut has_water = false;
    let mut has_land = false;
    let mut water_mask: u64 = 0;

    for (i, &elev) in profile.iter().enumerate().take(len.min(64)) {
        let is_w = is_water_sample(classes.get(i).copied(), elev);
        if is_w {
            has_water = true;
            water_mask |= 1 << i;
        } else {
            has_land = true;
        }
    }

    if !has_water {
        dists_out[..len].fill(0.0);
        return false;
    }

    if !has_land {
        dists_out[..len].fill(f64::MAX);
        return true;
    }

    // Forward pass: distance from previous land point
    let mut last_land_idx = None;
    for (i, dist) in dists_out.iter_mut().enumerate().take(len.min(64)) {
        if (water_mask & (1 << i)) == 0 {
            last_land_idx = Some(i);
            *dist = 0.0;
        } else if let Some(land_i) = last_land_idx {
            *dist = (i - land_i) as f64 * step_m;
        } else {
            *dist = f64::MAX;
        }
    }

    // Backward pass: distance to next land point
    let mut next_land_idx = None;
    for i in (0..len.min(64)).rev() {
        if (water_mask & (1 << i)) == 0 {
            next_land_idx = Some(i);
        } else if let Some(land_i) = next_land_idx {
            let d = (land_i - i) as f64 * step_m;
            if d < dists_out[i] {
                dists_out[i] = d;
            }
        }
    }

    true
}

/// Everything needed to turn one path loss sample into a score contribution.
struct ScoreCtx<'a> {
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    cov_filter: Option<&'a ExistingCoverageFilter>,
    lcc: Option<&'a crate::engine::landcover::LandCoverConfig>,
    grade_by_population: bool,
    water_weight: f64,
    coastline_attenuation: bool,
    coastline_falloff_m: f64,
    legacy_clutter_penalty: bool,
}

impl ScoreCtx<'_> {
    fn is_covered(&self, lat: f64, lon: f64) -> bool {
        let Some(filter) = self.cov_filter else {
            return false;
        };
        // The filter is binned on the global grid; looking it up with this
        // scan's local longitude scale would land in unrelated cells.
        filter
            .map
            .get(&latlon_to_hex_global(lat, lon, filter.resolution_m))
            .is_some_and(|&snr| snr as f64 >= filter.cutoff_db)
    }

    /// Extra loss for an antenna buried below the local clutter canopy,
    /// mirroring the coverage engine's endpoint clutter handling.
    fn clutter_penalty(&self, antenna_m: f64, clutter_m: f64, class: u8) -> f64 {
        if !self.legacy_clutter_penalty {
            return 0.0;
        }
        let Some(lcc) = self.lcc else { return 0.0 };
        if antenna_m < clutter_m {
            (clutter_m - antenna_m) * lcc.clutter_attenuation_rate(class)
        } else {
            0.0
        }
    }

    /// Multiplier for a sample's score: 1 on land, `water_weight` over water, and with coastline
    /// attenuation an exponential blend from 1 at the shore down to `water_weight` far offshore.
    /// `f64::MAX` as the distance means no land on the ray.
    fn sample_water_weight(&self, is_water: bool, dist_to_coast_m: f64) -> f64 {
        if !is_water {
            1.0
        } else if self.coastline_attenuation {
            if dist_to_coast_m <= 0.0 {
                1.0
            } else if dist_to_coast_m >= f64::MAX / 2.0 {
                self.water_weight
            } else {
                let falloff = (-dist_to_coast_m / self.coastline_falloff_m.max(100.0)).exp();
                self.water_weight + (1.0 - self.water_weight) * falloff
            }
        } else {
            self.water_weight
        }
    }

    /// Grades one sample by SNR (`eirp - loss + gain - system loss - noise floor`) and adds it to
    /// `t`: Good +1, Fair +0.5, Marginal +0.1 (each times `weight`), otherwise a flat -0.1 that
    /// ignores `weight`. Population-graded scans also keep the sample's location and area.
    #[allow(clippy::too_many_arguments)]
    fn tally_path_loss(
        &self,
        path_loss_db: f64,
        lat: f64,
        lon: f64,
        sample_area_m2: f64,
        weight: f64,
        noise_floor_dbm: f64,
        t: &mut Tally,
    ) {
        t.calculation.noise_floor_min_dbm = Some(
            t.calculation
                .noise_floor_min_dbm
                .map_or(noise_floor_dbm, |value| value.min(noise_floor_dbm)),
        );
        t.calculation.noise_floor_max_dbm = Some(
            t.calculation
                .noise_floor_max_dbm
                .map_or(noise_floor_dbm, |value| value.max(noise_floor_dbm)),
        );
        let rx_power = self.eirp - path_loss_db + self.ant_gain - self.sys_loss;
        let snr = rx_power - noise_floor_dbm;
        if snr >= self.snr_good {
            t.calculation.weighted_samples[0] += weight;
            t.score += 1.0 * weight;
            t.good += 1;
            if self.grade_by_population {
                t.good_pts.push((lat, lon, sample_area_m2));
            }
        } else if snr >= self.snr_fair {
            t.calculation.weighted_samples[1] += weight;
            t.score += 0.5 * weight;
            t.fair += 1;
            if self.grade_by_population {
                t.fair_pts.push((lat, lon, sample_area_m2));
            }
        } else if snr >= self.snr_marg {
            t.calculation.weighted_samples[2] += weight;
            t.score += 0.1 * weight;
            t.marg += 1;
            if self.grade_by_population {
                t.marg_pts.push((lat, lon, sample_area_m2));
            }
        } else {
            t.score -= 0.1;
            t.none += 1;
        }
    }
}

/// Floor the SNR thresholds are calibrated against when no environmental noise
/// is modeled. It is `SystemProfile::default().rx_sensitivity_dbm`: the sweep
/// scores a generic radio, so it assumes the same receiver a freshly added node
/// resolves to.
pub const BASELINE_NOISE_FLOOR_DBM: f64 = -100.0;

/// Front-end noise figure assumed for the reference radio, in dB.
///
/// Stated outright rather than derived from [`BASELINE_NOISE_FLOOR_DBM`],
/// because a sensitivity figure is a demodulation threshold and not a thermal
/// noise floor. Deriving one from the other implies a ~23 dB noise figure at
/// 125 kHz, which sits so far above the modeled ambient that no land cover or
/// population on Earth could move it at UHF. 6 dB is an ordinary VHF/UHF
/// receiver, and it is what makes the environmental penalty mean something.
pub const REFERENCE_NOISE_FIGURE_DB: f64 = 6.0;

/// The receiver the sweep scores against.
///
/// The Site Finder evaluates hypothetical sites rather than placed nodes, so
/// this stands in for the node profile the rest of the app resolves, alongside
/// the reference transmitter the sweep already assumes. See
/// `docs/concepts/link-budget-and-noise.md`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReferenceReceiver {
    /// Operating threshold the SNR grades are measured from.
    pub sensitivity_dbm: f64,
    pub noise_equivalent_bandwidth_hz: f64,
    /// `None` derives the figure from the sensitivity exactly as
    /// `NodeProfile::resolve` does for a node that declares neither.
    pub noise_figure_db: Option<f64>,
}

impl Default for ReferenceReceiver {
    fn default() -> Self {
        Self {
            sensitivity_dbm: BASELINE_NOISE_FLOOR_DBM,
            noise_equivalent_bandwidth_hz:
                crate::graph::models::default_noise_equivalent_bandwidth_hz(),
            noise_figure_db: Some(REFERENCE_NOISE_FIGURE_DB),
        }
    }
}

impl ReferenceReceiver {
    /// Configured bandwidth, or the app default if it is non-finite or non-positive.
    fn bandwidth_hz(&self) -> f64 {
        if self.noise_equivalent_bandwidth_hz.is_finite()
            && self.noise_equivalent_bandwidth_hz > 0.0
        {
            self.noise_equivalent_bandwidth_hz
        } else {
            crate::graph::models::default_noise_equivalent_bandwidth_hz()
        }
    }

    /// The explicit figure, else the one implied by sensitivity over thermal noise in the
    /// bandwidth; never below 0 dB.
    fn resolved_noise_figure_db(&self) -> f64 {
        self.noise_figure_db
            .unwrap_or_else(|| {
                self.sensitivity_dbm
                    - (crate::engine::ambient_noise::BOLTZMANN_290K_DBM_PER_HZ
                        + 10.0 * self.bandwidth_hz().log10())
            })
            .max(0.0)
    }
}

/// Environmental noise for candidate sites, sampled with the same model, data
/// and configuration the per-node and per-link noise floors use.
///
/// Constructing one is the opt-in: a `None` where this is expected means the
/// sweep scores against [`BASELINE_NOISE_FLOOR_DBM`] alone.
#[derive(Clone)]
pub struct SiteNoiseModel {
    land_cover: Arc<crate::engine::landcover::LandCoverManager>,
    population: Option<Arc<crate::engine::population::PopulationManager>>,
    config: crate::engine::ambient_noise::AmbientNoiseConfig,
    receiver: ReferenceReceiver,
    receiver_radio: Option<crate::graph::models::ResolvedNodeProfile>,
}

impl SiteNoiseModel {
    pub fn new(
        land_cover: Arc<crate::engine::landcover::LandCoverManager>,
        population: Option<Arc<crate::engine::population::PopulationManager>>,
        config: crate::engine::ambient_noise::AmbientNoiseConfig,
        receiver: ReferenceReceiver,
    ) -> Self {
        Self {
            land_cover,
            population,
            config,
            receiver,
            receiver_radio: None,
        }
    }

    /// The historical candidate noise sample is retained when atmospheric
    /// noise is disabled. Its spatial component instead belongs to the actual
    /// receiving point, with the frozen radio's compatible measurements.
    /// Returns NaN when the noise floor cannot be completed (the caller must not grade it).
    fn receiver_noise_floor_dbm(
        &self,
        coordinate: (f64, f64),
        frequency_mhz: f64,
        legacy_floor_dbm: f64,
        cancel_flag: Option<&AtomicU64>,
        active_version: u64,
    ) -> f64 {
        if self.config.atmospheric.is_none() {
            return legacy_floor_dbm;
        }
        let default_radio;
        let radio = if let Some(radio) = &self.receiver_radio {
            radio
        } else {
            let mut radio = crate::graph::models::NodeProfile::default().resolve(None);
            radio.rx_sensitivity_dbm = self.receiver.sensitivity_dbm;
            radio.receiver_noise_figure_db = self.receiver.resolved_noise_figure_db();
            radio.noise_equivalent_bandwidth_hz = self.receiver.bandwidth_hz();
            default_radio = radio;
            &default_radio
        };
        let explanation = crate::engine::ambient_noise::calculate_for_receiver(
            crate::engine::ambient_noise::ReceiverNoiseLocation { radio, coordinate },
            frequency_mhz,
            &self.land_cover,
            self.population.as_deref(),
            &self.config,
            cancel_flag,
            active_version,
        );
        let Some(effective_floor) = explanation.complete_noise_floor_dbm() else {
            return f64::NAN;
        };
        if explanation.noise_floor_source
            == crate::engine::ambient_noise::NoiseFloorSource::MeasuredOverride
        {
            effective_floor
        } else {
            self.receiver.sensitivity_dbm + explanation.environmental_noise_penalty_db.max(0.0)
        }
    }

    /// Noise floor in dBm for a candidate site: the reference floor raised by
    /// however much the modeled man-made noise adds on top of the receiver's
    /// own thermal noise.
    ///
    /// Call only from a worker. A cold cache makes the land-cover and
    /// population queries read from disk or the network, so `cancel_flag` and
    /// `active_version` are the sweep's flag rather than a placeholder: a
    /// canceled scan must stop histogramming and downloading tiles.
    pub fn noise_floor_dbm(
        &self,
        lat: f64,
        lon: f64,
        frequency_mhz: f64,
        cancel_flag: Option<&AtomicU64>,
        active_version: u64,
    ) -> f64 {
        let local_radius = self.config.local_radius_m.max(1.0);
        let context_radius = self.config.context_radius_m.max(local_radius);
        let local = self.land_cover.ambient_noise_area_histogram(
            lat,
            lon,
            0.0,
            local_radius,
            cancel_flag,
            active_version,
        );
        let context = (context_radius > local_radius).then(|| {
            self.land_cover.ambient_noise_area_histogram(
                lat,
                lon,
                local_radius,
                context_radius,
                cancel_flag,
                active_version,
            )
        });
        let population_density_per_km2 = self
            .population
            .as_ref()
            .and_then(|mgr| mgr.population_density_in_circle(lat, lon, local_radius));

        // The model is asked for the environmental penalty, not for an absolute
        // floor: its receiver reference is the reference radio's, while the
        // grades are calibrated against `sensitivity_dbm`. Out-of-range
        // frequencies and unusable data both come back as a zero penalty, so
        // there is no separate fallback to guess at here.
        let explanation = crate::engine::ambient_noise::calculate_noise_floor(
            crate::engine::ambient_noise::NoiseFloorInput {
                receiver_coordinate: Some((lat, lon)),
                frequency_mhz,
                receiver_noise_figure_db: self.receiver.resolved_noise_figure_db(),
                noise_equivalent_bandwidth_hz: self.receiver.bandwidth_hz(),
                equipment_configuration_id: "",
                mode: crate::engine::ambient_noise::NoiseFloorMode::ModeledOnly,
                measurements: &[],
                local: &local,
                context: context.as_ref(),
                population_density_per_km2,
                now_unix_seconds: 0,
            },
            &self.config,
        );

        self.receiver.sensitivity_dbm + explanation.environmental_noise_penalty_db.max(0.0)
    }
}

/// Enumerates the hexagonal grid centers within the given rectangular geographic bounds
/// `(min_lon, min_lat, max_lon, max_lat)`.
///
/// Returns `(lat, lon)` centers inside the bounds, each one an exact cell center of the global
/// lattice (`hex_to_latlon_global`), so `latlon_to_hex_global` maps it back to its own cell and
/// coverage filtering and cluster suppression bin it consistently. Order is deterministic
/// (ascending `q`, then `r`). Empty for non-finite bounds or a non-positive `sf_res`.
pub fn scan_points_for_bounds(bounds: (f64, f64, f64, f64), sf_res: f64) -> Vec<(f64, f64)> {
    if !sf_res.is_finite() || sf_res <= 0.0 {
        return Vec::new();
    }
    let min_lon = bounds.0.min(bounds.2);
    let max_lon = bounds.0.max(bounds.2);
    let min_lat = bounds.1.min(bounds.3);
    let max_lat = bounds.1.max(bounds.3);
    if !min_lon.is_finite() || !min_lat.is_finite() || !max_lon.is_finite() || !max_lat.is_finite()
    {
        return Vec::new();
    }
    let hex_to_latlon = |q: i32, r: i32| -> (f64, f64) { hex_to_latlon_global(q, r, sf_res) };
    let latlon_to_hex =
        |lat: f64, lon: f64| -> (i32, i32) { latlon_to_hex_global(lat, lon, sf_res) };

    // In axial coordinates, q depends on both x and y (q = c1*x - c2*y).
    // An axis-aligned rectangle's extreme q values occur at the off-diagonal
    // corners (min_lon, max_lat) and (max_lon, min_lat). Evaluating all four
    // corners guarantees full coverage of the bounding box without skipping
    // points in the off-diagonal quadrants.
    let c1 = latlon_to_hex(min_lat, min_lon);
    let c2 = latlon_to_hex(min_lat, max_lon);
    let c3 = latlon_to_hex(max_lat, min_lon);
    let c4 = latlon_to_hex(max_lat, max_lon);

    let q_start = c1.0.min(c2.0).min(c3.0).min(c4.0) - 1;
    let q_end = c1.0.max(c2.0).max(c3.0).max(c4.0) + 1;
    let r_start = c1.1.min(c2.1).min(c3.1).min(c4.1) - 1;
    let r_end = c1.1.max(c2.1).max(c3.1).max(c4.1) + 1;

    let mut test_points = Vec::new();
    for q in q_start..=q_end {
        for r in r_start..=r_end {
            let (lat, lon) = hex_to_latlon(q, r);
            if lat >= min_lat && lat <= max_lat && lon >= min_lon && lon <= max_lon {
                test_points.push((lat, lon));
            }
        }
    }
    test_points
}

/// Desktop publication retains the earlier overlay prefix on the worker.
pub struct SiteScanPublication {
    pub prior_overlays: Arc<crate::site_results::SiteResults>,
    pub overlay_baseline: usize,
    pub is_overlay: bool,
    published: crate::site_results::SiteResults,
    published_count: usize,
    pub water: Option<SiteWaterPublication>,
    #[cfg(test)]
    fast_test_execution: Option<FastTestExecution>,
}

#[cfg(test)]
#[derive(Clone)]
struct FastTestExecution {
    adapters: Vec<Arc<GpuEngine>>,
    cpu_lane: bool,
    /// false injects a fallible dispatch; true injects a backend panic.
    dispatch_failure: Option<bool>,
}

/// Water-vector inputs for a scan. `retained` keeps the frozen snapshot so a later refinement
/// can reuse exactly the water data the original scan saw (`reuse`) instead of re-requesting.
pub struct SiteWaterPublication {
    pub service: Arc<crate::map::water_vector::WaterVectorService>,
    pub retained: Arc<std::sync::Mutex<Option<crate::map::water_vector::WaterVectorSnapshot>>>,
    pub reuse: bool,
}

impl SiteScanPublication {
    pub fn with_water(
        mut self,
        service: Arc<crate::map::water_vector::WaterVectorService>,
        retained: Arc<std::sync::Mutex<Option<crate::map::water_vector::WaterVectorSnapshot>>>,
        reuse: bool,
    ) -> Self {
        self.water = Some(SiteWaterPublication {
            service,
            retained,
            reuse,
        });
        self
    }
    pub fn new(
        prior_overlays: Arc<crate::site_results::SiteResults>,
        overlay_baseline: usize,
        is_overlay: bool,
    ) -> Self {
        let published = if is_overlay {
            prior_overlays.prefix(overlay_baseline)
        } else {
            Default::default()
        };
        Self {
            prior_overlays,
            overlay_baseline,
            is_overlay,
            published,
            published_count: 0,
            water: None,
            #[cfg(test)]
            fast_test_execution: None,
        }
    }

    /// Appends results not yet published and returns a shared copy of everything published so
    /// far. `None` if the scan was superseded (`flag != version`), so stale data is never shown.
    fn snapshot(
        &mut self,
        results: &[SiteFinderResult],
        flag: &AtomicU64,
        version: u64,
    ) -> Option<Arc<crate::site_results::SiteResults>> {
        if flag.load(Ordering::Relaxed) != version {
            return None;
        }
        self.published
            .append(&results[self.published_count.min(results.len())..]);
        self.published_count = results.len();
        Some(Arc::new(self.published.clone()))
    }

    /// Rebuilds the published set from scratch (prior overlays plus all `results`) and, when a
    /// `display` is given, marks resolution tiers that did not exist before this scan as
    /// suppressed. `None` if the scan was superseded.
    fn final_snapshot(
        &mut self,
        results: &[SiteFinderResult],
        flag: &AtomicU64,
        version: u64,
        display: Option<crate::site_export::SiteScoreDisplay>,
    ) -> Option<Arc<crate::site_results::SiteResults>> {
        self.published = if self.is_overlay {
            self.prior_overlays.prefix(self.overlay_baseline)
        } else {
            Default::default()
        };
        self.published_count = 0;
        let prior_tiers: std::collections::HashSet<_> = self
            .published
            .iter()
            .map(|row| row.resolution_m.to_bits())
            .collect();
        self.snapshot(results, flag, version)?;
        if let Some(display) = display {
            for resolution in results
                .iter()
                .map(|row| row.resolution_m.to_bits())
                .collect::<std::collections::HashSet<_>>()
            {
                if !prior_tiers.contains(&resolution) {
                    self.published
                        .mark_tier_suppressed(f64::from_bits(resolution), display);
                }
            }
        }
        Some(Arc::new(self.published.clone()))
    }
}

/// The scan's sender, noting what the scan reports in its performance record.
#[derive(Clone)]
struct SiteSender {
    inner: crate::site_results::SiteUpdateSender,
    record: Option<Arc<std::sync::Mutex<crate::perf_log::TaskRecord>>>,
}

impl From<crate::site_results::SiteUpdateSender> for SiteSender {
    fn from(inner: crate::site_results::SiteUpdateSender) -> Self {
        Self {
            inner,
            record: None,
        }
    }
}

/// Sends `update` and mirrors progress into the scan's performance record. When the update
/// carries a snapshot, its `results` chunk is dropped: the snapshot already contains them and
/// shipping both would copy the data twice.
fn send_site_update(tx: &SiteSender, mut update: SiteFinderUpdate) {
    if let Some(record) = &tx.record {
        let mut record = record.lock().unwrap_or_else(|e| e.into_inner());
        record.set("evaluated_cells", update.evaluated_cells);
        record.set("total_cells", update.total_cells);
        if update.is_finished {
            match &update.phase {
                Some(SiteFinderPhase::Failed(reason)) => record.failed(reason.clone()),
                _ => {
                    record.set("candidates", update.results.len());
                    record.finished();
                }
            }
        }
    }
    if update.snapshot.is_some() {
        update.results = Vec::new();
    }
    tx.inner.send(update);
}

/// Starts a Site Finder scan on a new thread and returns immediately; progress and results
/// arrive as `SiteFinderUpdate`s on `tx`, each followed by `wake.notify()`. The scan ends with
/// an update where `is_finished` is true (including failures, reported as
/// `SiteFinderPhase::Failed`), or silently if `cancel_flag` no longer equals `version`.
///
/// `points` supplies explicit candidate centers (a refinement of a saved scan); otherwise
/// candidates are generated from `bounds`. The scan works on forked, frozen copies of the
/// terrain, land-cover and population managers so edits made while it runs cannot change its
/// inputs.
#[allow(clippy::too_many_arguments)]
pub fn run_site_finder(
    bounds: (f64, f64, f64, f64),
    points: Option<Vec<(f64, f64)>>,
    sf_res: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    tm: Arc<TerrainManager>,
    gpu_opt: Option<Arc<GpuEngine>>,
    tx: impl Into<crate::site_results::SiteUpdateSender>,
    cancel_flag: Arc<AtomicU64>,
    version: u64,
    existing_coverage: Option<ExistingCoverageSource>,
    lcm: Arc<crate::engine::landcover::LandCoverManager>,
    // Caller must pass this with `enabled` forced on; clutter heights and
    // attenuation rates read as 0 from a disabled config.
    lcc: crate::engine::landcover::LandCoverConfig,
    use_land_cover_clutter: bool,
    sample_mode: SiteSampleMode,
    pop_mgr: Option<Arc<crate::engine::population::PopulationManager>>,
    noise_model: Option<SiteNoiseModel>,
    water_weight: f64,
    coastline_attenuation: bool,
    coastline_falloff_m: f64,
    // Nudged whenever the scan has something new to report; see `jobs::Wake`.
    wake: crate::jobs::Wake,
    execution_pool: Option<Arc<rayon::ThreadPool>>,
    radio: SiteFinderRadioAssumptions,
    propagation: crate::engine::propagation::PropagationSettings,
    mut assumptions: Option<SiteScanAssumptions>,
    mut publication: Option<SiteScanPublication>,
) {
    let mut record = crate::perf_log::TaskRecord::start("site_finder");
    record.set("resolution_m", sf_res);
    record.set("range_m", global_range_m);
    record.set("model", propagation.model.coverage_model().label());
    let tx = SiteSender {
        inner: tx.into(),
        record: Some(Arc::new(std::sync::Mutex::new(record))),
    };
    std::thread::spawn(move || {
        if let Err(error) = radio.validate() {
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: None,
                    assumptions,
                    results: Vec::new(),
                    evaluated_cells: 0,
                    total_cells: 0,
                    is_finished: true,
                    phase: Some(SiteFinderPhase::Failed(error)),
                },
            );
            wake.notify();
            return;
        }
        let tm = Arc::new(tm.fork_for_site_scan());
        let Some(frozen_land_cover) = lcm.fork_for_site_scan() else {
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: None,
                    assumptions: None,
                    results: Vec::new(),
                    evaluated_cells: 0,
                    total_cells: 0,
                    is_finished: true,
                    phase: Some(SiteFinderPhase::Failed(
                        "Land-cover sources are changing. Retry the scan once the update finishes."
                            .into(),
                    )),
                },
            );
            wake.notify();
            return;
        };
        let lcm = Arc::new(frozen_land_cover);
        let original_population = pop_mgr.clone();
        let pop_mgr = pop_mgr.map(|manager| Arc::new(manager.fork_for_site_scan()));
        let mut noise_model = noise_model;
        if let Some(model) = &mut noise_model {
            model.land_cover = lcm.clone();
            model.population = model.population.as_ref().map(|manager| {
                if original_population
                    .as_ref()
                    .is_some_and(|original| Arc::ptr_eq(original, manager))
                    && let Some(frozen) = &pop_mgr
                {
                    frozen.clone()
                } else {
                    Arc::new(manager.fork_for_site_scan())
                }
            });
        }
        let refining_saved_scan = points.is_some();
        let refinement_water = if refining_saved_scan {
            match assumptions
                .as_ref()
                .and_then(|snapshot| snapshot.water_source_identity.as_deref())
            {
                None => Some(crate::map::water_vector::WaterVectorSnapshot::default()),
                Some(expected) => {
                    let retained = publication
                        .as_ref()
                        .and_then(|publication| publication.water.as_ref())
                        .and_then(|water| {
                            water
                                .retained
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .clone()
                        })
                        .filter(|water| water.identity() == expected);
                    if retained.is_none() {
                        send_site_update(
                            &tx,
                            SiteFinderUpdate {
                                refinement_seeds: Vec::new(),
                                snapshot: None,
                                assumptions: None,
                                results: Vec::new(),
                                evaluated_cells: 0,
                                total_cells: 0,
                                is_finished: true,
                                phase: Some(SiteFinderPhase::Failed(
                                    "The saved scan's original water snapshot is unavailable. Start a new scan before refining.".into(),
                                )),
                            },
                        );
                        wake.notify();
                        return;
                    }
                    retained
                }
            }
        } else {
            None
        };
        if refining_saved_scan
            && assumptions.as_ref().is_some_and(|snapshot| {
                serde_json::to_value(tm.config()).ok().as_ref() != Some(&snapshot.terrain_sources)
                    || lcm.worldcover_sources() != snapshot.land_cover.worldcover_sources
                    || pop_mgr
                        .as_ref()
                        .is_some_and(|manager| manager.sources() != snapshot.population_sources)
                    || noise_model
                        .as_ref()
                        .and_then(|model| model.population.as_ref())
                        .is_some_and(|manager| manager.sources() != snapshot.population_sources)
            })
        {
            send_site_update(&tx, SiteFinderUpdate { refinement_seeds: Vec::new(), snapshot: None, assumptions: None, results: Vec::new(), evaluated_cells: 0,
                total_cells: 0, is_finished: true, phase: Some(SiteFinderPhase::Failed("Configured terrain, population or land-cover sources differ from the saved scan. Restore those sources or start a new scan.".into())) });
            wake.notify();
            return;
        }
        if !refining_saved_scan && let Some(snapshot) = &mut assumptions {
            let requested = snapshot.land_cover.worldcover_sources.clone();
            snapshot.terrain_sources =
                serde_json::to_value(tm.config()).unwrap_or(serde_json::Value::Null);
            snapshot.land_cover.worldcover_sources = lcm.worldcover_sources();
            snapshot.population_sources = pop_mgr
                .as_ref()
                .map(|manager| manager.sources())
                .or_else(|| {
                    noise_model
                        .as_ref()
                        .and_then(|model| model.population.as_ref())
                        .map(|manager| manager.sources())
                })
                .unwrap_or_else(|| snapshot.population_sources.clone());
            if requested != snapshot.land_cover.worldcover_sources {
                snapshot.data_availability.push_str(" Requested WorldCover sources were unavailable at capture; the scan uses the active sources recorded here.");
            }
        }
        let fast = assumptions
            .as_ref()
            .is_some_and(|snapshot| snapshot.backend == SiteScanMode::Fast.backend_identity());
        let requested_full = assumptions
            .as_ref()
            .is_some_and(|snapshot| snapshot.backend == "cpu");
        let requested_legacy_gpu = assumptions
            .as_ref()
            .is_some_and(|snapshot| snapshot.backend == "gpu");
        let unsupported = assumptions.as_ref().and_then(|snapshot| snapshot.scan_mode().err()).or_else(|| {
            (fast && (!propagation.supports_gpu() || !radio.supports_gpu()
                || noise_model.as_ref().is_some_and(|model| model.config.atmospheric.is_some())))
                .then(|| "Fast Site Finder requires legacy ITM settings, ground-referenced antennas without elevation patterns, and no atmospheric noise. Choose Full quality for these inputs.".into())
        });
        if let Some(error) = unsupported {
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: None,
                    assumptions,
                    results: Vec::new(),
                    evaluated_cells: 0,
                    total_cells: 0,
                    is_finished: true,
                    phase: Some(SiteFinderPhase::Failed(error)),
                },
            );
            wake.notify();
            return;
        }
        let _snapshot = crate::engine::propagation::enter_settings_snapshot(propagation.clone());
        let gpu_opt = gpu_opt.filter(|_| {
            !requested_full
                && !fast
                && propagation.supports_gpu()
                && radio.supports_gpu()
                && noise_model
                    .as_ref()
                    .is_none_or(|model| model.config.atmospheric.is_none())
        });
        if requested_legacy_gpu && gpu_opt.is_none() {
            send_site_update(&tx, SiteFinderUpdate { refinement_seeds: Vec::new(), snapshot: None, assumptions, results: Vec::new(), evaluated_cells: 0,
                total_cells: 0, is_finished: true, phase: Some(SiteFinderPhase::Failed("The saved legacy GPU scan requires a compatible GPU. Start a new Fast scan to use approximate CPU fallback.".into())) });
            wake.notify();
            return;
        }
        if let Some(model) = &mut noise_model {
            model.receiver_radio = Some(radio.receiver.clone());
            model.receiver = ReferenceReceiver {
                sensitivity_dbm: radio.receiver.rx_sensitivity_dbm,
                noise_equivalent_bandwidth_hz: radio.receiver.noise_equivalent_bandwidth_hz,
                noise_figure_db: Some(radio.receiver.receiver_noise_figure_db),
            };
        }
        // Bin, then drop the shared point list: holding it for the whole scan
        // would make the streaming coverage receiver copy it on every chunk.
        if let Some(snapshot) = &mut assumptions {
            snapshot.coverage_cutoff_db = existing_coverage.as_ref().map(|source| source.cutoff_db);
            if !fast {
                snapshot.backend = if gpu_opt.is_some() { "gpu" } else { "cpu" }.into();
            }
            snapshot.coverage_exclusion = existing_coverage.as_ref().map(|source| {
                use sha2::{Digest, Sha256};
                let mut digest = Sha256::new();
                digest.update(source.resolution_m.to_le_bytes());
                digest.update(source.cutoff_db.to_le_bytes());
                for &(lat, lon, margin) in source.points.iter() {
                    if cancel_flag.load(Ordering::Relaxed) != version {
                        break;
                    }
                    digest.update(lat.to_le_bytes());
                    digest.update(lon.to_le_bytes());
                    digest.update(margin.to_le_bytes());
                }
                format!("sha256:{:x}", digest.finalize())
            });
        }
        let cov_filter = existing_coverage.map(|source| source.build());
        let required_terrain = required_terrain_bounds(bounds, points.as_deref(), global_range_m);
        let status_tx = tx.clone();
        let status_wake = wake.clone();
        tm.prepare_site_finder_terrain(required_terrain, &cancel_flag, version, move |estimate| {
            if estimate.total_tiles() > 0 {
                send_site_update(
                    &status_tx,
                    SiteFinderUpdate {
                        refinement_seeds: Vec::new(),
                        snapshot: None,
                        assumptions: None,
                        results: Vec::new(),
                        evaluated_cells: 0,
                        total_cells: 0,
                        is_finished: false,
                        phase: Some(SiteFinderPhase::WaitingForTerrain(estimate.clone())),
                    },
                );
                status_wake.notify();
            }
        });
        if cancel_flag.load(Ordering::Relaxed) != version {
            return;
        }
        if let Some(ref mgr) = pop_mgr {
            let countries = crate::engine::population::country_codes_for_bounds(&required_terrain);
            for country in countries {
                mgr.fetch_tile_for_country(country);
            }
        }
        if cancel_flag.load(Ordering::Relaxed) != version {
            return;
        }
        let (_, min_lat, _, max_lat) = bounds;
        let mid_lat = (min_lat + max_lat) / 2.0;
        let lat_to_m = 111320.0;
        let lon_to_m = 111320.0 * mid_lat.to_radians().cos().max(0.1);

        let mut test_points = if let Some(pts) = points {
            pts
        } else {
            scan_points_for_bounds(bounds, sf_res)
        };
        if assumptions
            .as_ref()
            .is_none_or(|snapshot| snapshot.exclude_fully_water)
        {
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: None,
                    assumptions: assumptions.clone(),
                    results: Vec::new(),
                    evaluated_cells: 0,
                    total_cells: 0,
                    is_finished: false,
                    phase: Some(SiteFinderPhase::LocatingCandidates),
                },
            );
            wake.notify();
            let footprint = SiteSamplingFootprint { lat_to_m, lon_to_m };
            let footprints: Vec<_> = test_points
                .iter()
                .map(|&(lat, lon)| footprint.bounds(lat, lon, sf_res))
                .collect();
            let water = publication
                .as_ref()
                .and_then(|publication| publication.water.as_ref())
                .map(|water| {
                    if water.reuse {
                        return refinement_water.clone().unwrap_or_default();
                    }
                    water.service.request_bounds(RasterBounds {
                        west: bounds.0,
                        south: bounds.1,
                        east: bounds.2,
                        north: bounds.3,
                    });
                    let frozen = water.service.snapshot_for_bounds_cancellable(
                        RasterBounds {
                            west: bounds.0,
                            south: bounds.1,
                            east: bounds.2,
                            north: bounds.3,
                        },
                        || cancel_flag.load(Ordering::Relaxed) != version,
                    );
                    if cancel_flag.load(Ordering::Relaxed) == version {
                        let old = water
                            .retained
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .replace(frozen.clone());
                        drop(old);
                    }
                    frozen
                });
            if let Some(snapshot) = &mut assumptions
                && let Some(water) = &water
            {
                snapshot.water_source_identity = water.has_data().then(|| water.identity());
            }
            let classified = in_parallel_pool(execution_pool.as_deref(), || {
                lcm.prepare_site_water(&footprints, &cancel_flag, version)
            });
            let excluded: Vec<bool> = in_parallel_pool(execution_pool.as_deref(), || {
                footprints
                    .par_iter()
                    .enumerate()
                    .map(|(index, &footprint)| {
                        if cancel_flag.load(Ordering::Relaxed) != version {
                            return false;
                        }
                        water
                            .as_ref()
                            .and_then(|water| {
                                water.classify_bounds_with_cancel(footprint, &|| {
                                    cancel_flag.load(Ordering::Relaxed) != version
                                })
                            })
                            .unwrap_or_else(|| classified.get(index).copied().unwrap_or(false))
                    })
                    .collect()
            });
            let mut index = 0;
            test_points.retain(|_| {
                let keep = !excluded[index];
                index += 1;
                keep
            });
        }
        if cancel_flag.load(Ordering::Relaxed) != version {
            return;
        }

        send_site_update(
            &tx,
            SiteFinderUpdate {
                refinement_seeds: Vec::new(),
                snapshot: None,
                assumptions: assumptions.clone(),
                results: Vec::new(),
                evaluated_cells: 0,
                total_cells: 0,
                is_finished: false,
                phase: Some(SiteFinderPhase::Evaluating(Instant::now())),
            },
        );
        wake.notify();

        let total_points = test_points.len();
        if total_points == 0 {
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: publication
                        .as_mut()
                        .and_then(|view| view.snapshot(&[], &cancel_flag, version)),
                    assumptions,
                    results: Vec::new(),
                    evaluated_cells: 0,
                    total_cells: 0,
                    is_finished: true,
                    phase: None,
                },
            );
            wake.notify();
            return;
        }

        let mut evaluated = 0;
        let mut pending = Vec::new();
        let mut all_results = Vec::with_capacity(total_points);
        let mut last_send = Instant::now();

        // Default Tx params
        let tx_height_m = radio.transmitter.antenna_height_agl;
        let eirp = radio.transmitter.eirp();
        let ant_gain = radio.receiver.antenna_gain_dbi;
        let sys_loss = radio.receiver.system_loss_db;
        let rx_height_m = radio.receiver.antenna_height_agl;

        let land_cover = use_land_cover_clutter.then(|| (lcm.clone(), lcc.clone()));

        let pop_mgr_ref = pop_mgr.as_deref();

        let score_ctx = ScoreCtx {
            legacy_clutter_penalty: propagation.uses_legacy_clutter_penalty(),
            snr_good,
            snr_fair,
            snr_marg,
            eirp,
            ant_gain,
            sys_loss,
            cov_filter: cov_filter.as_ref(),
            lcc: land_cover.as_ref().map(|(_, lcc)| lcc),
            grade_by_population: pop_mgr.is_some(),
            water_weight,
            coastline_attenuation,
            coastline_falloff_m,
        };

        // `ray_idx` is the ray's angle in degrees, counter-clockwise from east (not a compass
        // bearing); 360 rays give 1-degree spacing. Uses the scan-local projection above.
        let ray_end = |lat: f64, lon: f64, ray_idx: usize| -> (f64, f64) {
            let rad = (ray_idx as f64).to_radians();
            (
                lat + (global_range_m * rad.sin()) / lat_to_m,
                lon + (global_range_m * rad.cos()) / lon_to_m,
            )
        };

        let land_cover_warm = std::sync::Mutex::new(());
        // Builds one ray's terrain (and land-cover) profile. `None` means any sample is missing
        // or a fallback, or the scan was cancelled; the ray is then counted as unavailable
        // rather than scored from guessed data. Complete P.1812 keeps clutter separate from the
        // profile; every other model sees clutter added into the elevations.
        let build_ray = |site: usize, origin: &SiteOrigin, ray_idx: usize| -> Option<RayData> {
            let complete_model = propagation.model
                == crate::engine::propagation::PropagationModel::ItuRP1812Complete;
            let (hlat, hlon) = ray_end(origin.lat, origin.lon, ray_idx);
            let samples = crate::engine::download_tracker::with_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::SiteFinder,
                || {
                    tm.generate_profile_samples(
                        origin.lat,
                        origin.lon,
                        hlat,
                        hlon,
                        PROFILE_POINTS,
                        Some(&cancel_flag),
                        version,
                    )
                },
            );
            if samples.len() < 2
                || samples.iter().any(|sample| {
                    sample.source == crate::engine::terrain::ElevationSource::Fallback
                        || !sample.elevation_m.is_finite()
                })
            {
                return None;
            }
            let mut profile: Vec<f64> = samples
                .into_iter()
                .map(|sample| sample.elevation_m)
                .collect();
            if let Some(elev) = origin.elev_override {
                profile[0] = elev;
            }
            let mut clutter = Vec::new();
            let mut classes = Vec::new();
            if let Some((lcm, lcc)) = &land_cover {
                // Class profile reads memory only. Serialize cold decodes so
                // parallel rays cannot each allocate the same large cached tile.
                for index in 0..profile.len() {
                    if cancel_flag.load(Ordering::Relaxed) != version {
                        return None;
                    }
                    let ratio = index as f64 / (profile.len() - 1) as f64;
                    let _warm = land_cover_warm.lock().ok()?;
                    lcm.load_cached_tile_for_point(
                        origin.lat + (hlat - origin.lat) * ratio,
                        origin.lon + (hlon - origin.lon) * ratio,
                    );
                }
                classes = lcm.generate_class_profile(
                    origin.lat,
                    origin.lon,
                    hlat,
                    hlon,
                    profile.len(),
                    Some(&cancel_flag),
                    version,
                );
                if classes.len() == profile.len() && !classes.contains(&0) {
                    clutter = classes.iter().map(|&c| lcc.clutter_height(c)).collect();
                    if origin.on_canopy {
                        // The TX already stands on the canopy top; don't bury it.
                        clutter[0] = 0.0;
                    }
                    if !complete_model {
                        for (elev, clut) in profile.iter_mut().zip(&clutter) {
                            *elev += *clut;
                        }
                    }
                } else {
                    return None;
                }
            }
            if complete_model && clutter.is_empty() {
                clutter.resize(profile.len(), 0.0);
                classes.resize(profile.len(), 0);
            }
            Some(RayData {
                site,
                profile,
                clutter,
                classes,
                hlat,
                hlon,
            })
        };

        let site_origin = |lat: f64, lon: f64| -> SiteOrigin {
            crate::engine::download_tracker::with_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::SiteFinder,
                || {
                    sample_site_origin(
                        sample_mode,
                        lat,
                        lon,
                        sf_res,
                        lat_to_m,
                        lon_to_m,
                        &tm,
                        &lcm,
                        &lcc,
                        Some(&cancel_flag),
                        version,
                    )
                },
            )
        };

        if fast || gpu_opt.is_some() {
            #[cfg(test)]
            let fast_test_execution = publication
                .as_ref()
                .and_then(|view| view.fast_test_execution.clone());
            let discover_hardware = fast;
            #[cfg(test)]
            let discover_hardware = discover_hardware && fast_test_execution.is_none();
            let mut adapter_notes = Vec::new();
            let adapters = if discover_hardware && cancel_flag.load(Ordering::Relaxed) == version {
                let discovered =
                    super::site_fast::try_backend(|| Some(GpuEngine::hardware_adapters()));
                if discovered.is_none() {
                    adapter_notes.push("GPU discovery or initialization failed; matching CPU approximation remains active.".into());
                }
                discovered.unwrap_or_default().into_iter().filter_map(|(identity, engine)| {
                    if engine.is_none() { adapter_notes.push(format!("Unavailable physical GPU: {identity}; matching CPU approximation remains active.")); }
                    engine.map(Arc::new)
                }).collect::<Vec<_>>()
            } else if fast {
                Vec::new()
            } else {
                gpu_opt.iter().cloned().collect()
            };
            #[cfg(test)]
            let adapters = fast_test_execution
                .as_ref()
                .map_or(adapters, |execution| execution.adapters.clone());
            let failures: Vec<_> = adapters
                .iter()
                .map(|_| std::sync::atomic::AtomicBool::new(false))
                .collect();
            let device_sites: Vec<_> = adapters
                .iter()
                .map(|_| std::sync::atomic::AtomicUsize::new(0))
                .collect();
            let cpu_sites = std::sync::atomic::AtomicUsize::new(0);
            let fallback_sites = std::sync::atomic::AtomicUsize::new(0);
            let evaluate_batch = |chunk: &[(f64, f64)],
                                  gpu: Option<&GpuEngine>,
                                  device_failed: &std::sync::atomic::AtomicBool|
             -> Option<Vec<SiteFinderResult>> {
                if cancel_flag.load(Ordering::Relaxed) != version {
                    return None;
                }
                let origins: Vec<SiteOrigin> = in_parallel_pool(execution_pool.as_deref(), || {
                    chunk
                        .par_iter()
                        .map(|&(lat, lon)| site_origin(lat, lon))
                        .collect()
                });

                // Generate every ray profile for the whole chunk in one parallel pass.
                let rays: Vec<Option<RayData>> =
                    in_parallel_pool(execution_pool.as_deref(), || {
                        (0..chunk.len() * NUM_RAYS)
                            .into_par_iter()
                            .map(|job| {
                                let si = job / NUM_RAYS;
                                let ray_idx = job % NUM_RAYS;
                                build_ray(si, &origins[si], ray_idx)
                            })
                            .collect()
                    });

                if cancel_flag.load(Ordering::Relaxed) != version {
                    return None;
                }

                let valid: Vec<RayData> = rays.into_iter().flatten().collect();
                // Start every site as entirely unavailable so a site with no valid rays (or an
                // early return) reports that, not a perfect empty score.
                let mut tallies: Vec<_> = (0..chunk.len())
                    .map(|_| Tally {
                        unavailable: (NUM_RAYS * (PROFILE_POINTS - 1)) as u32,
                        ..Default::default()
                    })
                    .collect();

                if !valid.is_empty() {
                    // Rays are packed as [step_m, n, profile[cap], clutter[cap]] in the layout
                    // `site_fast::calculate_radial` and the shader share; results come back as
                    // `cap - 1` losses per ray (`rings`), indexed `vi * rings + (i - 1)`.
                    let cap = valid.iter().map(|r| r.profile.len()).max().unwrap_or(0);
                    let stride = 2 * cap + 2;
                    let mut flat_profiles = Vec::with_capacity(valid.len() * stride);
                    for ray in &valid {
                        let step_m = global_range_m / (ray.profile.len() - 1) as f64;
                        flat_profiles.push(step_m as f32);
                        flat_profiles.push(ray.profile.len() as f32);
                        flat_profiles.extend(ray.profile.iter().map(|&v| v as f32));
                        flat_profiles.resize(flat_profiles.len() + (cap - ray.profile.len()), 0.0);
                        // Clutter slots: the kernel subtracts these at the endpoints
                        // so antennas stand on the ground, not on the canopy.
                        if ray.clutter.is_empty() {
                            flat_profiles.resize(flat_profiles.len() + cap, 0.0);
                        } else {
                            flat_profiles.extend(ray.clutter.iter().map(|&v| v as f32));
                            flat_profiles
                                .resize(flat_profiles.len() + (cap - ray.clutter.len()), 0.0);
                        }
                    }

                    let gpu_params = crate::engine::gpu::ProfileParams {
                        freq_mhz: frequency_mhz as f32,
                        tx_height_m: tx_height_m as f32,
                        rx_height_m: rx_height_m as f32,
                        step_m: 0.0,
                        points_per_profile: cap as u32,
                        num_profiles: 0,
                        _padding: [0; 2],
                    };

                    let rings = cap - 1;

                    let approximate_cpu = || {
                        in_parallel_pool(execution_pool.as_deref(), || {
                            super::site_fast::calculate_radial(
                                gpu_params,
                                &flat_profiles,
                                Some((&cancel_flag, version)),
                            )
                            .unwrap_or_default()
                        })
                    };
                    let device_results = || {
                        gpu.and_then(|gpu| {
                            super::site_fast::try_backend(|| {
                                #[cfg(test)]
                                if let Some(panic) = fast_test_execution
                                    .as_ref()
                                    .and_then(|execution| execution.dispatch_failure)
                                {
                                    if panic {
                                        panic!("Injected private GPU dispatch panic");
                                    }
                                    return None;
                                }
                                gpu.try_calculate_propagation_radial(gpu_params, &flat_profiles)
                            })
                        })
                        .filter(|results| {
                            results.len() == valid.len() * rings
                                && results.iter().all(|loss| loss.is_finite())
                        })
                    };
                    let pl_results = if fast {
                        super::site_fast::retry_fast_batch(
                            || {
                                let result = device_results();
                                if gpu.is_some() && result.is_none() {
                                    device_failed.store(true, Ordering::Relaxed);
                                }
                                result
                            },
                            approximate_cpu,
                        )
                    } else {
                        device_results()?
                    };
                    if pl_results.len() != valid.len() * rings {
                        return None;
                    }

                    let mut site_rays: Vec<Vec<usize>> = vec![Vec::new(); chunk.len()];
                    for (vi, r) in valid.iter().enumerate() {
                        site_rays[r.site].push(vi);
                    }

                    tallies = in_parallel_pool(execution_pool.as_deref(), || {
                        site_rays
                            .par_iter()
                            .enumerate()
                            .map(|(si, vis)| {
                                let (lat, lon) = (origins[si].lat, origins[si].lon);
                                let site_noise_floor = noise_model.as_ref().map_or(
                                    radio.receiver.rx_sensitivity_dbm,
                                    |model| {
                                        model.noise_floor_dbm(
                                            lat,
                                            lon,
                                            frequency_mhz,
                                            Some(&cancel_flag),
                                            version,
                                        )
                                    },
                                );
                                let mut t = Tally {
                                    unavailable: ((NUM_RAYS - vis.len()) * (PROFILE_POINTS - 1))
                                        as u32,
                                    ..Default::default()
                                };
                                for &vi in vis {
                                    let ray = &valid[vi];
                                    let has_clutter = !ray.clutter.is_empty();
                                    let tx_pen = if has_clutter {
                                        score_ctx.clutter_penalty(
                                            tx_height_m,
                                            ray.clutter[0],
                                            ray.classes[0],
                                        )
                                    } else {
                                        0.0
                                    };
                                    let step_m = global_range_m / (ray.profile.len() - 1) as f64;
                                    let mut coast_dists = [0.0; PROFILE_POINTS];
                                    let ray_has_water = if score_ctx.coastline_attenuation {
                                        compute_ray_coastline_distances(
                                            &ray.profile,
                                            &ray.classes,
                                            step_m,
                                            &mut coast_dists,
                                        )
                                    } else {
                                        false
                                    };
                                    let mut boundary_cpu_losses = None;
                                    for i in 1..ray.profile.len() {
                                        if cancel_flag.load(Ordering::Relaxed) != version {
                                            return t;
                                        }
                                        let ratio = i as f64 / (ray.profile.len() - 1) as f64;
                                        let pt_lat = lat + (ray.hlat - lat) * ratio;
                                        let pt_lon = lon + (ray.hlon - lon) * ratio;
                                        if score_ctx.is_covered(pt_lat, pt_lon) {
                                            continue;
                                        }
                                        let elevation = crate::graph::models::ray_elevation_deg(
                                            ray.profile[0]
                                                + (tx_height_m
                                                    - ray.clutter.first().copied().unwrap_or(0.0))
                                                .max(1.0),
                                            ray.profile[i]
                                                + (rx_height_m
                                                    - ray.clutter.get(i).copied().unwrap_or(0.0))
                                                .max(1.0),
                                            step_m * i as f64,
                                        );
                                        let bearing = crate::graph::models::bearing_deg(
                                            lat, lon, pt_lat, pt_lon,
                                        );
                                        let mut pl = pl_results[vi * rings + (i - 1)] as f64
                                            - radio.directional_offset_db(bearing, elevation);
                                        if !pl.is_finite() {
                                            t.unavailable += 1;
                                            continue;
                                        }
                                        pl += tx_pen;
                                        if has_clutter {
                                            pl += score_ctx.clutter_penalty(
                                                rx_height_m,
                                                ray.clutter[i],
                                                ray.classes[i],
                                            );
                                        }
                                        // Canonical f32 CPU classification near grade boundaries prevents
                                        // tiny GPU transcendental differences from changing candidate scores.
                                        let snr =
                                            eirp - pl + ant_gain - sys_loss - site_noise_floor;
                                        if fast && gpu.is_some() {
                                            let raw = pl_results[vi * rings + i - 1];
                                            let canonical = super::site_fast::stabilize_grade_loss(
                                                raw,
                                                snr,
                                                [snr_good, snr_fair, snr_marg],
                                                || {
                                                    boundary_cpu_losses
                                                        .get_or_insert_with(|| {
                                                            super::site_fast::calculate_radial(
                                                                gpu_params,
                                                                &flat_profiles[vi * stride
                                                                    ..(vi + 1) * stride],
                                                                Some((&cancel_flag, version)),
                                                            )
                                                            .unwrap_or_default()
                                                        })
                                                        .get(i - 1)
                                                        .copied()
                                                },
                                            );
                                            let Some(canonical) = canonical else {
                                                t.unavailable += 1;
                                                continue;
                                            };
                                            pl += canonical as f64 - raw as f64;
                                        }
                                        let is_water = if score_ctx.coastline_attenuation {
                                            ray_has_water
                                                && (coast_dists[i] > 0.0
                                                    || is_water_sample(
                                                        ray.classes.get(i).copied(),
                                                        ray.profile[i],
                                                    ))
                                        } else {
                                            is_water_sample(
                                                ray.classes.get(i).copied(),
                                                ray.profile[i],
                                            )
                                        };
                                        let weight =
                                            score_ctx.sample_water_weight(is_water, coast_dists[i]);
                                        // Annular sector: radius * radial step * one degree.
                                        let sample_area_m2 = (i as f64)
                                            * step_m
                                            * step_m
                                            * (std::f64::consts::TAU / 360.0);
                                        score_ctx.tally_path_loss(
                                            pl,
                                            pt_lat,
                                            pt_lon,
                                            sample_area_m2,
                                            weight,
                                            site_noise_floor,
                                            &mut t,
                                        );
                                    }
                                }
                                if let Some(mgr) = pop_mgr_ref
                                    && mgr.has_loaded_data()
                                {
                                    let pop_good =
                                        mgr.sum_population_from_area_weighted_samples(&t.good_pts);
                                    let pop_fair =
                                        mgr.sum_population_from_area_weighted_samples(&t.fair_pts);
                                    let pop_marg =
                                        mgr.sum_population_from_area_weighted_samples(&t.marg_pts);
                                    let pop_score =
                                        pop_good * 1.0 + pop_fair * 0.5 + pop_marg * 0.1;
                                    t.calculation.population = Some([pop_good, pop_fair, pop_marg]);
                                    // Population dominates; the area score only breaks ties.
                                    t.score = pop_score + 0.001 * t.score;
                                }
                                t
                            })
                            .collect()
                    });
                }

                let results = tallies
                    .into_iter()
                    .enumerate()
                    .map(|(si, tally)| {
                        let (lat, lon) = chunk[si];
                        let mut result = tally.into_result(lat, lon, sf_res);
                        result.evaluated_origin = origins[si].published(sample_mode, &tm);
                        result
                    })
                    .collect();
                (cancel_flag.load(Ordering::Relaxed) == version).then_some(results)
            };
            let cpu_lane = true;
            #[cfg(test)]
            let cpu_lane = cpu_lane
                && fast_test_execution
                    .as_ref()
                    .is_none_or(|execution| execution.cpu_lane);
            // One batch size per lane. Fast: an optional single-site CPU lane plus 8 sites per
            // GPU; legacy GPU path: one lane of 32.
            let sizes = if fast {
                cpu_lane
                    .then_some(1)
                    .into_iter()
                    .chain(std::iter::repeat_n(8, adapters.len()))
                    .collect::<Vec<_>>()
            } else {
                vec![32]
            };
            let cpu_failure = std::sync::atomic::AtomicBool::new(false);
            let complete = super::site_fast::run_batches(
                total_points,
                &sizes,
                &cancel_flag,
                version,
                |lane, range| {
                    let device = if fast && cpu_lane {
                        lane.checked_sub(1)
                    } else {
                        Some(lane)
                    };
                    let failed = device.map_or(&cpu_failure, |index| &failures[index]);
                    let gpu = device
                        .filter(|_| !failed.load(Ordering::Relaxed))
                        .map(|index| adapters[index].as_ref());
                    evaluate_batch(&test_points[range.clone()], gpu, failed).map(|results| {
                        if gpu.is_some() && !failed.load(Ordering::Relaxed) {
                            device_sites[device.unwrap()].fetch_add(range.len(), Ordering::Relaxed);
                        } else if device.is_some() {
                            fallback_sites.fetch_add(range.len(), Ordering::Relaxed);
                        } else {
                            cpu_sites.fetch_add(range.len(), Ordering::Relaxed);
                        }
                        (range.start, results)
                    })
                },
                |(_start, results)| {
                    evaluated += results.len();
                    pending.extend(results.iter().cloned());
                    all_results.extend(results);
                    if last_send.elapsed() >= Duration::from_millis(200)
                        || evaluated == total_points
                    {
                        send_site_update(
                            &tx,
                            SiteFinderUpdate {
                                refinement_seeds: Vec::new(),
                                snapshot: publication.as_mut().and_then(|view| {
                                    view.snapshot(&all_results, &cancel_flag, version)
                                }),
                                assumptions: None,
                                results: std::mem::take(&mut pending),
                                evaluated_cells: evaluated,
                                total_cells: total_points,
                                is_finished: false,
                                phase: None,
                            },
                        );
                        wake.notify();
                        last_send = Instant::now();
                    }
                },
            );
            if cancel_flag.load(Ordering::Relaxed) != version {
                return;
            }
            if fast && let Some(snapshot) = &mut assumptions {
                let devices = adapters
                    .iter()
                    .zip(&failures)
                    .zip(&device_sites)
                    .map(|((gpu, failed), sites)| {
                        format!(
                            "{} ({} candidates){}",
                            gpu.identity(),
                            sites.load(Ordering::Relaxed),
                            if failed.load(Ordering::Relaxed) {
                                " (failed; identical CPU approximation retried)"
                            } else {
                                ""
                            }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                snapshot.data_availability.push_str(&format!(" Fast v1 approximation: {} candidates on the shared {}-worker CPU pool; {} candidates retried or evaluated on CPU after GPU failure; {} initialized physical GPUs: {}. {}",cpu_sites.load(Ordering::Relaxed),execution_pool.as_ref().map_or_else(rayon::current_num_threads,|pool|pool.current_num_threads()),fallback_sites.load(Ordering::Relaxed), adapters.len(), if devices.is_empty() { "none" } else { &devices },adapter_notes.join(" ")));
            }
            if !complete {
                send_site_update(
                    &tx,
                    SiteFinderUpdate {
                        refinement_seeds: Vec::new(),
                        snapshot: publication
                            .as_mut()
                            .and_then(|view| view.snapshot(&all_results, &cancel_flag, version)),
                        assumptions,
                        results: all_results,
                        evaluated_cells: evaluated,
                        total_cells: total_points,
                        is_finished: true,
                        phase: Some(SiteFinderPhase::Failed(
                            "Propagation batch failed; partial candidates were retained.".into(),
                        )),
                    },
                );
                wake.notify();
                return;
            }
        } else {
            // CPU path: rays are independent, so generate and score each ray
            // (its full set of distance rings) in parallel per site.
            for &(lat, lon) in &test_points {
                if cancel_flag.load(Ordering::Relaxed) != version {
                    return;
                }

                let origin = site_origin(lat, lon);
                let (o_lat, o_lon) = (origin.lat, origin.lon);
                let site_noise_floor =
                    noise_model
                        .as_ref()
                        .map_or(radio.receiver.rx_sensitivity_dbm, |model| {
                            model.noise_floor_dbm(
                                o_lat,
                                o_lon,
                                frequency_mhz,
                                Some(&cancel_flag),
                                version,
                            )
                        });
                let mut tally = in_parallel_pool(execution_pool.as_deref(), || {
                    (0..NUM_RAYS)
                        .into_par_iter()
                        .map(|ray_idx| {
                            let mut t = Tally::default();
                            if cancel_flag.load(Ordering::Relaxed) != version {
                                return t;
                            }
                            let Some(ray) = build_ray(0, &origin, ray_idx) else {
                                t.unavailable += (PROFILE_POINTS - 1) as u32;
                                return t;
                            };
                            let profile = &ray.profile;
                            let step_m = global_range_m / (profile.len() - 1) as f64;
                            let has_clutter = !ray.clutter.is_empty();
                            let mut coast_dists = [0.0; PROFILE_POINTS];
                            let ray_has_water = if score_ctx.coastline_attenuation {
                                compute_ray_coastline_distances(profile, &ray.classes, step_m, &mut coast_dists)
                            } else {
                                false
                            };
                            // CPU convention (matches the coverage engine): endpoint
                            // clutter shrinks the effective antenna height above the
                            // clutter-topped profile, plus a canopy attenuation penalty.
                            let tx_clut = if has_clutter { ray.clutter[0] } else { 0.0 };
                            let tx_agl = radio.transmitter.height_agl_over(tx_clut);
                            let tx_h_val = (tx_agl - tx_clut).max(1.0);
                            let tx_pen = if has_clutter {
                                score_ctx.clutter_penalty(tx_agl, tx_clut, ray.classes[0])
                            } else {
                                0.0
                            };
                            for i in 1..profile.len() {
                                let ratio = i as f64 / (profile.len() - 1) as f64;
                                let pt_lat = o_lat + (ray.hlat - o_lat) * ratio;
                                let pt_lon = o_lon + (ray.hlon - o_lon) * ratio;
                                if score_ctx.is_covered(pt_lat, pt_lon) {
                                    continue;
                                }
                                let rx_clut = if has_clutter { ray.clutter[i] } else { 0.0 };
                                let rx_agl = radio.receiver.height_agl_over(rx_clut);
                                let rx_h_val = (rx_agl - rx_clut).max(1.0);
                                let pl_res = crate::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
                                    &propagation, frequency_mhz,
                                    tx_h_val,
                                    rx_h_val,
                                    step_m,
                                    &profile[0..=i],
                                    crate::engine::propagation::TerminalContext {
                                        receiver_at_start: false,
                                        endpoints: Some([(o_lat, o_lon), (pt_lat, pt_lon)]),
                                        clutter_profile: ray.clutter.get(..=i),
                                        tx_height_agl_m: tx_agl,
                                        rx_height_agl_m: rx_agl,
                                        tx_clutter_m: tx_clut,
                                        rx_clutter_m: rx_clut,
                                    },
                                );
                                let complete_model = propagation.model == crate::engine::propagation::PropagationModel::ItuRP1812Complete;
                                // Elevation angle for the antenna pattern: complete P.1812 uses
                                // true AGL heights; the others use the clutter-adjusted ones.
                                let elevation = crate::graph::models::ray_elevation_deg(profile[0] + if complete_model { tx_agl } else { tx_h_val }, profile[i] + if complete_model { rx_agl } else { rx_h_val }, step_m * i as f64);
                                let bearing = crate::graph::models::bearing_deg(o_lat, o_lon, pt_lat, pt_lon);
                                let mut pl = pl_res.path_loss_db - radio.directional_offset_db(bearing, elevation);
                                if !pl.is_finite() { t.unavailable += 1; continue; }
                                pl += tx_pen;
                                if has_clutter {
                                    pl += score_ctx.clutter_penalty(
                                        rx_agl,
                                        rx_clut,
                                        ray.classes[i],
                                    );
                                }
                                let is_water = if score_ctx.coastline_attenuation {
                                    ray_has_water && (coast_dists[i] > 0.0 || is_water_sample(ray.classes.get(i).copied(), profile[i]))
                                } else {
                                    is_water_sample(
                                        ray.classes.get(i).copied(),
                                        profile[i],
                                    )
                                };
                                let weight = score_ctx.sample_water_weight(is_water, coast_dists[i]);
                                let step_m = global_range_m / (profile.len() - 1) as f64;
                                let sample_area_m2 = (i as f64) * step_m * step_m * (std::f64::consts::TAU / 360.0);
                                // Full quality re-samples noise at each receiving point (only
                                // differs from the site floor with atmospheric noise enabled).
                                let receiver_floor = noise_model.as_ref().map_or(site_noise_floor, |model| model.receiver_noise_floor_dbm((pt_lat, pt_lon), frequency_mhz, site_noise_floor, Some(&cancel_flag), version));
                                if !receiver_floor.is_finite() { t.unavailable += 1; continue; }
                                score_ctx.tally_path_loss(pl, pt_lat, pt_lon, sample_area_m2, weight, receiver_floor, &mut t);
                            }
                            t
                        })
                        .reduce(Tally::default, Tally::merge)
                });

                if cancel_flag.load(Ordering::Relaxed) != version {
                    return;
                }

                if let Some(mgr) = pop_mgr_ref
                    && mgr.has_loaded_data()
                {
                    let pop_good = mgr.sum_population_from_area_weighted_samples(&tally.good_pts);
                    let pop_fair = mgr.sum_population_from_area_weighted_samples(&tally.fair_pts);
                    let pop_marg = mgr.sum_population_from_area_weighted_samples(&tally.marg_pts);
                    let pop_score = pop_good * 1.0 + pop_fair * 0.5 + pop_marg * 0.1;
                    tally.calculation.population = Some([pop_good, pop_fair, pop_marg]);
                    tally.score = pop_score + 0.001 * tally.score;
                }

                let mut res = tally.into_result(lat, lon, sf_res);
                res.evaluated_origin = origin.published(sample_mode, &tm);
                pending.push(res.clone());
                all_results.push(res);
                evaluated += 1;

                if last_send.elapsed() >= Duration::from_millis(200) || evaluated == total_points {
                    send_site_update(
                        &tx,
                        SiteFinderUpdate {
                            refinement_seeds: Vec::new(),
                            snapshot: publication.as_mut().and_then(|view| {
                                view.snapshot(&all_results, &cancel_flag, version)
                            }),
                            assumptions: None,
                            results: std::mem::take(&mut pending),
                            evaluated_cells: evaluated,
                            total_cells: total_points,
                            is_finished: false,
                            phase: None,
                        },
                    );
                    wake.notify();
                    last_send = Instant::now();
                }
            }
        }

        if cancel_flag.load(Ordering::Relaxed) != version {
            return;
        }

        if fast {
            // Stream finished ranges immediately so a slow early device cannot
            // retain an unbounded reorder buffer. Restore input order before
            // stable score ranking so device ratios do not change tied leaders.
            let order: std::collections::HashMap<_, _> = test_points
                .iter()
                .enumerate()
                .map(|(index, (lat, lon))| ((lat.to_bits(), lon.to_bits()), index))
                .collect();
            all_results.sort_by_key(|result| order[&(result.lat.to_bits(), result.lon.to_bits())]);
        }
        if let Some(snapshot) = &mut assumptions {
            let unavailable: u64 = all_results
                .iter()
                .map(|result| result.count_unavailable as u64)
                .sum();
            let preparation_notes = std::mem::take(&mut snapshot.data_availability);
            snapshot.data_availability = format!(
                "{} unavailable ray samples; terrain providers captured at start; population data {}loaded; elevations are virtual model inputs, not surveyed locations.",
                unavailable,
                if pop_mgr_ref.is_some_and(|manager| manager.has_loaded_data()) {
                    ""
                } else {
                    "not "
                }
            );
            if preparation_notes.contains("unavailable at capture") || fast {
                snapshot.data_availability.push_str(&preparation_notes);
            }
            if noise_model
                .as_ref()
                .is_some_and(|model| model.config.atmospheric.is_some())
            {
                snapshot.data_availability.push_str(" Requested atmospheric noise is evaluated at each receiving location; unavailable components, including frequencies outside 20..30 MHz, produce unknown samples unless a compatible measurement overrides the modeled floor.");
            }
        }
        if let Some(snapshot) = &assumptions {
            apply_cluster_suppression_cancellable(
                &mut all_results,
                snapshot.cluster_radius,
                snapshot.cluster_jealousy,
                Some((&cancel_flag, version)),
            );
        }
        if cancel_flag.load(Ordering::Relaxed) != version {
            return;
        }

        let refinement_seeds = top_site_results(
            all_results
                .iter()
                .take_while(|_| cancel_flag.load(Ordering::Relaxed) == version),
            10,
        );
        if cancel_flag.load(Ordering::Relaxed) != version {
            return;
        }
        send_site_update(
            &tx,
            SiteFinderUpdate {
                refinement_seeds,
                snapshot: publication.as_mut().and_then(|view| {
                    view.final_snapshot(
                        &all_results,
                        &cancel_flag,
                        version,
                        assumptions
                            .as_ref()
                            .map(|snapshot| crate::site_export::SiteScoreDisplay {
                                radius: snapshot.cluster_radius,
                                jealousy: snapshot.cluster_jealousy,
                            }),
                    )
                }),
                results: all_results,
                assumptions: assumptions.take(),
                evaluated_cells: evaluated,
                total_cells: total_points,
                is_finished: true,
                phase: None,
            },
        );
        wake.notify();
    });
}

/// Best-site cluster suppression, recomputable at any time from `base_score`.
///
/// Every site keeps `score = base_score` unless a higher-scoring site sits
/// within `radius` hex steps. Suppression is smooth in distance —
/// smoothstep from full effect adjacent to zero just past the radius, so
/// donut-shaped suppression rings form around each local best site — and the
/// strongest single suppressor wins, which is continuous across basin
/// boundaries.
///
/// `jealousy` (0..=1) blends what it takes to suppress a neighbor:
///
/// - 0.0: proportional to the relative score gap ((s_best - s) / s_best).
///   Real scans often score neighboring cells within a fraction of a percent
///   of each other, so this end barely changes the picture.
/// - 1.0: winner-take-all. *Any* better site within the radius suppresses
///   this one by the full distance falloff, regardless of how small the gap
///   is — only each neighborhood's single best site keeps its score, so the
///   true peaks pop out of an otherwise uniform "goodish" plateau.
///
/// Exact ties survive together at any jealousy (neither beats the other).
pub fn apply_cluster_suppression(results: &mut [SiteFinderResult], radius: u32, jealousy: f32) {
    apply_cluster_suppression_cancellable(results, radius, jealousy, None);
}

/// Same as [`apply_cluster_suppression`], but checks `cancellation` between resolution tiers
/// and per site. When cancelled, scores are left partly updated, so callers must discard the
/// results rather than display them.
pub fn apply_cluster_suppression_cancellable(
    results: &mut [SiteFinderResult],
    radius: u32,
    jealousy: f32,
    cancellation: Option<(&AtomicU64, u64)>,
) {
    for res in results.iter_mut() {
        res.score = res.base_score;
        res.diversity = None;
    }
    if radius == 0 || results.is_empty() {
        return;
    }
    let n = radius as i32;
    let jealousy = jealousy.clamp(0.0, 1.0);

    // Recursion scans mix resolutions; hex adjacency only makes sense within
    // one resolution tier, so suppress within each tier independently.
    let mut tiers: std::collections::HashMap<u64, Vec<usize>> = std::collections::HashMap::new();
    for (i, res) in results.iter().enumerate() {
        tiers.entry(res.resolution_m.to_bits()).or_default().push(i);
    }

    // Axial-neighbor directions, in the ring-walk order used below.
    const DIRS: [(i32, i32); 6] = [(1, 0), (1, -1), (0, -1), (-1, 0), (-1, 1), (0, 1)];

    for indices in tiers.values() {
        if cancellation.is_some_and(|(flag, version)| flag.load(Ordering::Relaxed) != version) {
            return;
        }
        let coords: Vec<(i32, i32)> = indices
            .iter()
            .map(|&i| latlon_to_hex_global(results[i].lat, results[i].lon, results[i].resolution_m))
            .collect();

        // Dense grid over the tier's bounding box: the ring scan below hits it
        // hard enough that HashMap lookups would dominate. Fall back to a map
        // if stray coordinates would make the box absurd.
        let (mut q_min, mut q_max, mut r_min, mut r_max) = (i32::MAX, i32::MIN, i32::MAX, i32::MIN);
        for &(q, r) in &coords {
            q_min = q_min.min(q);
            q_max = q_max.max(q);
            r_min = r_min.min(r);
            r_max = r_max.max(r);
        }
        let w = (q_max - q_min + 1) as i64;
        let h = (r_max - r_min + 1) as i64;
        let use_dense = w * h <= 8_000_000;
        let mut dense = if use_dense {
            vec![f32::NEG_INFINITY; (w * h) as usize]
        } else {
            Vec::new()
        };
        let mut sparse: std::collections::HashMap<(i32, i32), f32> =
            std::collections::HashMap::new();
        for (k, &i) in indices.iter().enumerate() {
            let (q, r) = coords[k];
            let s = results[i].base_score;
            if use_dense {
                let cell = &mut dense[((r - r_min) as i64 * w + (q - q_min) as i64) as usize];
                *cell = cell.max(s);
            } else {
                let cell = sparse.entry((q, r)).or_insert(f32::NEG_INFINITY);
                *cell = cell.max(s);
            }
        }
        let at = |q: i32, r: i32| -> f32 {
            if use_dense {
                if q < q_min || q > q_max || r < r_min || r > r_max {
                    f32::NEG_INFINITY
                } else {
                    dense[((r - r_min) as i64 * w + (q - q_min) as i64) as usize]
                }
            } else {
                sparse.get(&(q, r)).copied().unwrap_or(f32::NEG_INFINITY)
            }
        };

        let results_ref: &[SiteFinderResult] = results;
        let new_scores: Vec<(f32, Option<crate::jobs::SiteDiversityCalculation>)> = indices
            .par_iter()
            .enumerate()
            .map(|(k, &i)| {
                let base = results_ref[i].base_score;
                if cancellation
                    .is_some_and(|(flag, version)| flag.load(Ordering::Relaxed) != version)
                {
                    return (base, None);
                }
                // Non-positive scores are left alone: the relative gap divides by the
                // neighbor's score, which only makes sense for positive scores.
                if base <= 0.0 {
                    return (base, None);
                }
                let (q0, r0) = coords[k];
                let mut supp: f32 = 0.0;
                let mut explanation = None;
                // Walk outward ring by ring. Falloff shrinks with distance and
                // contrast is capped at 1, so once falloff(d) can't beat the
                // suppression already found, no farther ring can either.
                for d in 1..=n {
                    let t = 1.0 - d as f32 / (n as f32 + 1.0);
                    let falloff = t * t * (3.0 - 2.0 * t);
                    if falloff <= supp {
                        break;
                    }
                    let mut q = q0 + DIRS[4].0 * d;
                    let mut r = r0 + DIRS[4].1 * d;
                    for dir in DIRS {
                        for _ in 0..d {
                            let s = at(q, r);
                            if s > base {
                                let gap = ((s - base) / s).clamp(0.0, 1.0);
                                // Blend from gap-proportional to winner-take-all.
                                let contrast = gap + jealousy * (1.0 - gap);
                                let candidate = falloff * contrast;
                                if candidate > supp {
                                    supp = candidate;
                                    explanation = Some(crate::jobs::SiteDiversityCalculation {
                                        radius,
                                        jealousy,
                                        neighbor_score: s,
                                        neighbor_hex: [q, r],
                                        distance: d as u32,
                                        falloff,
                                        contrast,
                                        factor: 1.0 - supp,
                                    });
                                }
                            }
                            q += dir.0;
                            r += dir.1;
                        }
                    }
                }
                (base * (1.0 - supp), explanation)
            })
            .collect();

        for (k, &i) in indices.iter().enumerate() {
            results[i].score = new_scores[k].0;
            results[i].diversity = new_scores[k].1;
        }
    }
}

/// Scores one site on the CPU: 360 rays of `PROFILE_POINTS` samples, graded by SNR and summed
/// (see `ScoreCtx::tally_path_loss`). Standalone path with simple terrain-only profiles (no
/// land-cover clutter) and the globally configured propagation model. Blocks on terrain
/// reads, so it belongs on a worker thread: every in-tree caller (hover, node sort scores,
/// per-node scoring) spawns one. The registered main thread is cache-only for downloads and
/// runs the rays serially instead of on rayon, which is a safety net rather than a supported
/// UI path. Returns `None` when cancelled, so a cancellation is never mistaken for a site with
/// no coverage (an all-zero breakdown).
#[allow(clippy::too_many_arguments)]
fn evaluate_site_score_with_cancel(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
    pop_mgr: Option<&crate::engine::population::PopulationManager>,
    water_weight: f64,
    coastline_attenuation: bool,
    coastline_falloff_m: f64,
    noise: Option<&SiteNoiseModel>,
    cancel_flag: Option<&std::sync::atomic::AtomicU64>,
    active_version: u64,
) -> Option<SiteScoreBreakdown> {
    let lat_to_m = 111320.0;
    let lon_to_m = 111320.0 * lat.to_radians().cos().max(0.1);
    let cancelled = || {
        cancel_flag
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed) != active_version)
    };

    let score_ctx = ScoreCtx {
        legacy_clutter_penalty: crate::engine::propagation::uses_legacy_clutter_penalty(),
        snr_good,
        snr_fair,
        snr_marg,
        eirp,
        ant_gain,
        sys_loss,
        cov_filter,
        lcc: None,
        grade_by_population: pop_mgr.is_some(),
        water_weight,
        coastline_attenuation,
        coastline_falloff_m,
    };

    // Sampling land cover and population can read from disk or the network, so
    // it happens once per site here rather than once per ray sample.
    let site_noise_floor = noise.map_or(BASELINE_NOISE_FLOOR_DBM, |model| {
        model.noise_floor_dbm(lat, lon, frequency_mhz, cancel_flag, active_version)
    });

    let eval_ray = |ray_idx: usize| -> Tally {
        if cancel_flag
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed) != active_version)
        {
            return Tally::default();
        }
        let rad = (ray_idx as f64).to_radians();
        let hlat = lat + (global_range_m * rad.sin()) / lat_to_m;
        let hlon = lon + (global_range_m * rad.cos()) / lon_to_m;

        let profile = tm.generate_profile(
            lat,
            lon,
            hlat,
            hlon,
            PROFILE_POINTS,
            cancel_flag,
            active_version,
        );
        let mut t = Tally::default();
        if profile.len() < 2 {
            return t;
        }
        let step_m = global_range_m / (profile.len() - 1) as f64;
        let mut coast_dists = [0.0; PROFILE_POINTS];
        let ray_has_water = if score_ctx.coastline_attenuation {
            compute_ray_coastline_distances(&profile, &[], step_m, &mut coast_dists)
        } else {
            false
        };

        for i in 1..profile.len() {
            if i % 8 == 0
                && cancel_flag.is_some_and(|flag| {
                    flag.load(std::sync::atomic::Ordering::Relaxed) != active_version
                })
            {
                return Tally::default();
            }
            let ratio = i as f64 / (profile.len() - 1) as f64;
            let pt_lat = lat + (hlat - lat) * ratio;
            let pt_lon = lon + (hlon - lon) * ratio;
            if score_ctx.is_covered(pt_lat, pt_lon) {
                continue;
            }
            let pl = crate::engine::propagation::calculate_path_loss(
                frequency_mhz,
                tx_height_m,
                rx_height_m,
                step_m,
                &profile[0..=i],
            );
            let is_water = if score_ctx.coastline_attenuation {
                ray_has_water && (coast_dists[i] > 0.0 || is_water_sample(None, profile[i]))
            } else {
                is_water_sample(None, profile[i])
            };
            let weight = score_ctx.sample_water_weight(is_water, coast_dists[i]);
            let step_m = global_range_m / (profile.len() - 1) as f64;
            let sample_area_m2 = (i as f64) * step_m * step_m * (std::f64::consts::TAU / 360.0);
            let receiver_floor = noise.map_or(site_noise_floor, |model| {
                model.receiver_noise_floor_dbm(
                    (pt_lat, pt_lon),
                    frequency_mhz,
                    site_noise_floor,
                    cancel_flag,
                    active_version,
                )
            });
            if !receiver_floor.is_finite() {
                t.unavailable += 1;
                continue;
            }
            score_ctx.tally_path_loss(
                pl.path_loss_db,
                pt_lat,
                pt_lon,
                sample_area_m2,
                weight,
                receiver_floor,
                &mut t,
            );
        }
        t
    };

    let mut tally = if crate::engine::terrain::is_main_thread() {
        (0..NUM_RAYS)
            .map(eval_ray)
            .fold(Tally::default(), Tally::merge)
    } else {
        (0..NUM_RAYS)
            .into_par_iter()
            .map(eval_ray)
            .reduce(Tally::default, Tally::merge)
    };
    if cancelled() {
        return None;
    }

    if let Some(mgr) = pop_mgr
        && mgr.has_loaded_data()
    {
        let pop_good = mgr.sum_population_from_area_weighted_samples(&tally.good_pts);
        let pop_fair = mgr.sum_population_from_area_weighted_samples(&tally.fair_pts);
        let pop_marg = mgr.sum_population_from_area_weighted_samples(&tally.marg_pts);
        let pop_score = pop_good * 1.0 + pop_fair * 0.5 + pop_marg * 0.1;
        tally.calculation.population = Some([pop_good, pop_fair, pop_marg]);
        tally.score = pop_score + 0.001 * tally.score;
    }

    Some(tally.into_breakdown())
}

/// Uncancellable CPU score with default water and coastline settings and no noise model or
/// population grading. Worker-thread use only; it blocks on terrain.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn evaluate_site_score(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
) -> SiteScoreBreakdown {
    // No cancel flag is passed, so the evaluation cannot be cancelled and `None` never occurs.
    evaluate_site_score_with_cancel(
        lat,
        lon,
        global_range_m,
        frequency_mhz,
        tm,
        tx_height_m,
        rx_height_m,
        eirp,
        ant_gain,
        sys_loss,
        snr_good,
        snr_fair,
        snr_marg,
        cov_filter,
        None,
        DEFAULT_WATER_WEIGHT,
        DEFAULT_COASTLINE_ATTENUATION,
        DEFAULT_COASTLINE_FALLOFF_M,
        None,
        None,
        0,
    )
    .unwrap_or_default()
}

/// GPU counterpart of `evaluate_site_score_with_cancel`, using the shared radial shader model.
/// Returns `None` when no ray has terrain, the scan was cancelled, or the device fails, so those
/// outcomes are distinguishable from a site that genuinely has no coverage.
#[allow(clippy::too_many_arguments)]
fn evaluate_site_score_gpu_with_cancel(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    gpu: &GpuEngine,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
    pop_mgr: Option<&crate::engine::population::PopulationManager>,
    water_weight: f64,
    coastline_attenuation: bool,
    coastline_falloff_m: f64,
    noise: Option<&SiteNoiseModel>,
    cancel_flag: Option<&std::sync::atomic::AtomicU64>,
    active_version: u64,
) -> Option<SiteScoreBreakdown> {
    let lat_to_m = 111320.0;
    let lon_to_m = 111320.0 * lat.to_radians().cos().max(0.1);

    let score_ctx = ScoreCtx {
        legacy_clutter_penalty: crate::engine::propagation::uses_legacy_clutter_penalty(),
        snr_good,
        snr_fair,
        snr_marg,
        eirp,
        ant_gain,
        sys_loss,
        cov_filter,
        lcc: None,
        grade_by_population: pop_mgr.is_some(),
        water_weight,
        coastline_attenuation,
        coastline_falloff_m,
    };

    // Sampling land cover and population can read from disk or the network, so
    // it happens once per site here rather than once per ray sample.
    let site_noise_floor = noise.map_or(BASELINE_NOISE_FLOOR_DBM, |model| {
        model.noise_floor_dbm(lat, lon, frequency_mhz, cancel_flag, active_version)
    });

    let ray_end = |ray_idx: usize| -> (f64, f64) {
        let rad = (ray_idx as f64).to_radians();
        (
            lat + (global_range_m * rad.sin()) / lat_to_m,
            lon + (global_range_m * rad.cos()) / lon_to_m,
        )
    };

    let build_ray = |ray_idx: usize| -> Option<RayData> {
        if cancel_flag
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed) != active_version)
        {
            return None;
        }
        let (hlat, hlon) = ray_end(ray_idx);
        let profile = tm.generate_profile(
            lat,
            lon,
            hlat,
            hlon,
            PROFILE_POINTS,
            cancel_flag,
            active_version,
        );
        if profile.len() < 2 {
            return None;
        }
        Some(RayData {
            site: 0,
            profile,
            clutter: Vec::new(),
            classes: Vec::new(),
            hlat,
            hlon,
        })
    };

    let valid: Vec<RayData> = (0..NUM_RAYS)
        .into_par_iter()
        .filter_map(build_ray)
        .collect();

    if valid.is_empty() {
        return None;
    }
    if cancel_flag
        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed) != active_version)
    {
        return None;
    }

    let cap = valid.iter().map(|r| r.profile.len()).max().unwrap_or(0);
    if cap < 2 {
        return None;
    }

    let rings = cap - 1;
    let stride = 2 * cap + 2;
    let mut flat_profiles = Vec::with_capacity(valid.len() * stride);
    for ray in &valid {
        let step_m = global_range_m / (ray.profile.len() - 1) as f64;
        flat_profiles.push(step_m as f32);
        flat_profiles.push(ray.profile.len() as f32);
        flat_profiles.extend(ray.profile.iter().map(|&v| v as f32));
        flat_profiles.resize(flat_profiles.len() + (cap - ray.profile.len()), 0.0);
        flat_profiles.resize(flat_profiles.len() + cap, 0.0);
    }

    let gpu_params = crate::engine::gpu::ProfileParams {
        freq_mhz: frequency_mhz as f32,
        tx_height_m: tx_height_m as f32,
        rx_height_m: rx_height_m as f32,
        step_m: 0.0,
        points_per_profile: cap as u32,
        num_profiles: 0,
        _padding: [0; 2],
    };

    let pl_results = gpu
        .try_calculate_propagation_radial(gpu_params, &flat_profiles)
        .filter(|results| results.len() == valid.len() * rings)?;

    let mut tally = Tally::default();
    for (vi, ray) in valid.iter().enumerate() {
        let has_clutter = !ray.clutter.is_empty();
        let tx_pen = if has_clutter {
            score_ctx.clutter_penalty(tx_height_m, ray.clutter[0], ray.classes[0])
        } else {
            0.0
        };
        let step_m = global_range_m / (ray.profile.len() - 1) as f64;
        let mut coast_dists = [0.0; PROFILE_POINTS];
        let ray_has_water = if score_ctx.coastline_attenuation {
            compute_ray_coastline_distances(&ray.profile, &ray.classes, step_m, &mut coast_dists)
        } else {
            false
        };
        for i in 1..ray.profile.len() {
            let ratio = i as f64 / (ray.profile.len() - 1) as f64;
            let pt_lat = lat + (ray.hlat - lat) * ratio;
            let pt_lon = lon + (ray.hlon - lon) * ratio;
            if score_ctx.is_covered(pt_lat, pt_lon) {
                continue;
            }
            let mut pl = pl_results[vi * rings + (i - 1)] as f64;
            pl += tx_pen;
            if has_clutter {
                pl += score_ctx.clutter_penalty(rx_height_m, ray.clutter[i], ray.classes[i]);
            }
            let is_water = if score_ctx.coastline_attenuation {
                ray_has_water && (coast_dists[i] > 0.0 || is_water_sample(None, ray.profile[i]))
            } else {
                is_water_sample(None, ray.profile[i])
            };
            let weight = score_ctx.sample_water_weight(is_water, coast_dists[i]);
            let step_m = global_range_m / (ray.profile.len() - 1) as f64;
            let sample_area_m2 = (i as f64) * step_m * step_m * (std::f64::consts::TAU / 360.0);
            score_ctx.tally_path_loss(
                pl,
                pt_lat,
                pt_lon,
                sample_area_m2,
                weight,
                site_noise_floor,
                &mut tally,
            );
        }
    }

    if let Some(mgr) = pop_mgr
        && mgr.has_loaded_data()
    {
        let pop_good = mgr.sum_population_from_area_weighted_samples(&tally.good_pts);
        let pop_fair = mgr.sum_population_from_area_weighted_samples(&tally.fair_pts);
        let pop_marg = mgr.sum_population_from_area_weighted_samples(&tally.marg_pts);
        let pop_score = pop_good * 1.0 + pop_fair * 0.5 + pop_marg * 0.1;
        tally.calculation.population = Some([pop_good, pop_fair, pop_marg]);
        tally.score = pop_score + 0.001 * tally.score;
    }

    Some(tally.into_breakdown())
}

/// Uncancellable GPU score with default water/coastline settings and no noise or population.
/// A GPU failure yields the all-zero breakdown here; use
/// [`try_evaluate_site_score_gpu_or_cpu_with_options`] to tell failure from "no coverage".
#[allow(dead_code, clippy::too_many_arguments)]
pub fn evaluate_site_score_gpu(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    gpu: &GpuEngine,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
) -> SiteScoreBreakdown {
    evaluate_site_score_gpu_with_cancel(
        lat,
        lon,
        global_range_m,
        frequency_mhz,
        tm,
        gpu,
        tx_height_m,
        rx_height_m,
        eirp,
        ant_gain,
        sys_loss,
        snr_good,
        snr_fair,
        snr_marg,
        cov_filter,
        None,
        DEFAULT_WATER_WEIGHT,
        DEFAULT_COASTLINE_ATTENUATION,
        DEFAULT_COASTLINE_FALLOFF_M,
        None,
        None,
        0,
    )
    .unwrap_or_default()
}

/// Uses the GPU when `gpu_opt` is given, else the CPU, with default water settings.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn evaluate_site_score_gpu_or_cpu(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    gpu_opt: Option<&GpuEngine>,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
) -> SiteScoreBreakdown {
    evaluate_site_score_gpu_or_cpu_with_options(
        lat,
        lon,
        global_range_m,
        frequency_mhz,
        tm,
        gpu_opt,
        tx_height_m,
        rx_height_m,
        eirp,
        ant_gain,
        sys_loss,
        snr_good,
        snr_fair,
        snr_marg,
        cov_filter,
        None,
        DEFAULT_WATER_WEIGHT,
        DEFAULT_COASTLINE_ATTENUATION,
        DEFAULT_COASTLINE_FALLOFF_M,
        None,
    )
}

/// Like `evaluate_site_score_gpu_or_cpu` with population, water and noise options. The GPU is
/// skipped when atmospheric noise is requested, since the shader path cannot vary the noise
/// floor per receiving point.
///
/// Prefer [`try_evaluate_site_score_gpu_or_cpu_with_options`]: this wrapper collapses a failed
/// evaluation into the all-zero breakdown, which looks like a site with no coverage.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_site_score_gpu_or_cpu_with_options(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    gpu_opt: Option<&GpuEngine>,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
    pop_mgr: Option<&crate::engine::population::PopulationManager>,
    water_weight: f64,
    coastline_attenuation: bool,
    coastline_falloff_m: f64,
    noise: Option<&SiteNoiseModel>,
) -> SiteScoreBreakdown {
    try_evaluate_site_score_gpu_or_cpu_with_options(
        lat,
        lon,
        global_range_m,
        frequency_mhz,
        tm,
        gpu_opt,
        tx_height_m,
        rx_height_m,
        eirp,
        ant_gain,
        sys_loss,
        snr_good,
        snr_fair,
        snr_marg,
        cov_filter,
        pop_mgr,
        water_weight,
        coastline_attenuation,
        coastline_falloff_m,
        noise,
    )
    .unwrap_or_default()
}

/// Same as [`evaluate_site_score_gpu_or_cpu_with_options`] but returns `None` when the
/// evaluation could not produce a score (the GPU path had no usable terrain or the device
/// failed), instead of an all-zero breakdown that reads as "no coverage".
#[allow(clippy::too_many_arguments)]
pub fn try_evaluate_site_score_gpu_or_cpu_with_options(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    gpu_opt: Option<&GpuEngine>,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
    pop_mgr: Option<&crate::engine::population::PopulationManager>,
    water_weight: f64,
    coastline_attenuation: bool,
    coastline_falloff_m: f64,
    noise: Option<&SiteNoiseModel>,
) -> Option<SiteScoreBreakdown> {
    if let Some(gpu) =
        gpu_opt.filter(|_| noise.is_none_or(|model| model.config.atmospheric.is_none()))
    {
        evaluate_site_score_gpu_with_cancel(
            lat,
            lon,
            global_range_m,
            frequency_mhz,
            tm,
            gpu,
            tx_height_m,
            rx_height_m,
            eirp,
            ant_gain,
            sys_loss,
            snr_good,
            snr_fair,
            snr_marg,
            cov_filter,
            pop_mgr,
            water_weight,
            coastline_attenuation,
            coastline_falloff_m,
            noise,
            None,
            0,
        )
    } else {
        evaluate_site_score_with_cancel(
            lat,
            lon,
            global_range_m,
            frequency_mhz,
            tm,
            tx_height_m,
            rx_height_m,
            eirp,
            ant_gain,
            sys_loss,
            snr_good,
            snr_fair,
            snr_marg,
            cov_filter,
            pop_mgr,
            water_weight,
            coastline_attenuation,
            coastline_falloff_m,
            noise,
            None,
            0,
        )
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn evaluate_site_score_gpu_or_cpu_cancellable(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    gpu_opt: Option<&GpuEngine>,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
    cancel_flag: &std::sync::atomic::AtomicU64,
    active_version: u64,
) -> Option<SiteScoreBreakdown> {
    if let Some(gpu) = gpu_opt {
        evaluate_site_score_gpu_with_cancel(
            lat,
            lon,
            global_range_m,
            frequency_mhz,
            tm,
            gpu,
            tx_height_m,
            rx_height_m,
            eirp,
            ant_gain,
            sys_loss,
            snr_good,
            snr_fair,
            snr_marg,
            cov_filter,
            None,
            DEFAULT_WATER_WEIGHT,
            DEFAULT_COASTLINE_ATTENUATION,
            DEFAULT_COASTLINE_FALLOFF_M,
            None,
            Some(cancel_flag),
            active_version,
        )
    } else {
        evaluate_site_score_with_cancel(
            lat,
            lon,
            global_range_m,
            frequency_mhz,
            tm,
            tx_height_m,
            rx_height_m,
            eirp,
            ant_gain,
            sys_loss,
            snr_good,
            snr_fair,
            snr_marg,
            cov_filter,
            None,
            DEFAULT_WATER_WEIGHT,
            DEFAULT_COASTLINE_ATTENUATION,
            DEFAULT_COASTLINE_FALLOFF_M,
            None,
            Some(cancel_flag),
            active_version,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_cached_sources() -> (
        tempfile::TempDir,
        Arc<TerrainManager>,
        Arc<crate::engine::landcover::LandCoverManager>,
    ) {
        use tiff::encoder::{
            TiffEncoder,
            colortype::{Gray8, Gray32Float},
        };
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("3dep13/USGS_13_n44w079.tif");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        encoder
            .new_image::<Gray32Float>(2, 2)
            .unwrap()
            .write_data(&[120.0; 4])
            .unwrap();
        drop(encoder);
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(root.path().into()),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        ));
        let landcover_dir = root.path().join("landcover");
        std::fs::create_dir_all(&landcover_dir).unwrap();
        let mut encoder = TiffEncoder::new(
            std::fs::File::create(landcover_dir.join("nlcd_n43_w079.tif")).unwrap(),
        )
        .unwrap();
        encoder
            .new_image::<Gray8>(2, 2)
            .unwrap()
            .write_data(&[42; 4])
            .unwrap();
        drop(encoder);
        let landcover = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
            landcover_dir,
        )));
        (root, terrain, landcover)
    }

    #[test]
    fn desktop_publication_retains_overlay_prefix_and_old_view_without_ui_appends() {
        let result = SiteFinderResult {
            lat: 43.0,
            lon: -78.0,
            resolution_m: 100.0,
            score: 1.0,
            base_score: 1.0,
            count_good: 1,
            count_fair: 0,
            count_marg: 0,
            count_none: 0,
            count_unavailable: 0,
            explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                evaluated_origin: None,
                calculation: None,
                diversity: None,
            }),
        };
        let mut view = SiteScanPublication::new(
            Arc::new(vec![result.clone(), result.clone()].into()),
            1,
            true,
        );
        let flag = AtomicU64::new(7);
        let first = view
            .snapshot(std::slice::from_ref(&result), &flag, 7)
            .unwrap();
        let second = view
            .snapshot(&[result.clone(), result.clone()], &flag, 7)
            .unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(second.len(), 3);
        assert_eq!(view.final_snapshot(&[], &flag, 7, None).unwrap().len(), 1);
        flag.store(8, Ordering::Relaxed);
        assert!(
            view.snapshot(std::slice::from_ref(&result), &flag, 7)
                .is_none()
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        send_site_update(
            &crate::site_results::SiteUpdateSender::from(sender).into(),
            SiteFinderUpdate {
                snapshot: Some(second.clone()),
                assumptions: None,
                results: vec![result],
                refinement_seeds: Vec::new(),
                evaluated_cells: 2,
                total_cells: 2,
                is_finished: false,
                phase: None,
            },
        );
        let update = receiver.recv().unwrap();
        assert!(update.results.is_empty());
        assert!(Arc::ptr_eq(update.snapshot.as_ref().unwrap(), &second));
    }

    #[test]
    fn cpu_scan_preserves_legacy_and_applies_selected_receiver_to_refinements() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let (_root, terrain, landcover) = flat_cached_sources();
        let run = |radio: SiteFinderRadioAssumptions, resolution, backend: &str| {
            let (sender, receiver) = std::sync::mpsc::channel();
            let mut snapshot = crate::engine::site_assumptions::test_snapshot();
            snapshot.radio = radio.clone();
            snapshot.backend = backend.into();
            snapshot.bounds = (-78.751, 43.249, -78.749, 43.251);
            snapshot.terrain_sources = serde_json::to_value(terrain.config()).unwrap();
            snapshot.cluster_radius = 0;
            let propagation = snapshot.propagation.clone();
            run_site_finder(
                snapshot.bounds,
                Some(vec![(43.25, -78.75)]),
                resolution,
                500.0,
                915.0,
                20.0,
                10.0,
                0.0,
                terrain.clone(),
                None,
                sender,
                Arc::new(AtomicU64::new(1)),
                1,
                None,
                landcover.clone(),
                Default::default(),
                false,
                SiteSampleMode::HexCenter,
                None,
                None,
                1.0,
                false,
                3000.0,
                crate::jobs::Wake::noop(),
                None,
                radio,
                propagation,
                Some(snapshot),
                None,
            );
            loop {
                let update = receiver
                    .recv_timeout(Duration::from_secs(30))
                    .expect("scan must finish using cached terrain");
                if update.is_finished {
                    assert!(update.assumptions.is_some());
                    assert_eq!(update.assumptions.as_ref().unwrap().backend, backend);
                    return update.results[0].clone();
                }
            }
        };
        let legacy = run(Default::default(), 100.0, "cpu");
        assert_eq!(legacy.count_unavailable, 0);
        assert_eq!(legacy.count_good, (NUM_RAYS * (PROFILE_POINTS - 1)) as u32);
        let historical = evaluate_site_score_gpu_or_cpu_with_options(
            43.25, -78.75, 500.0, 915.0, &terrain, None, 10.0, 2.0, 33.0, 5.0, 2.0, 20.0, 10.0,
            0.0, None, None, 1.0, false, 3000.0, None,
        );
        assert_eq!(legacy.score, historical.score);
        assert_eq!(legacy.count_good, historical.count_good as u32);
        let fast = run(Default::default(), 50.0, "fast_cpu_gpu_v1");
        assert_eq!(fast.count_unavailable, 0);
        let refined = run(Default::default(), 50.0, "cpu");
        assert_eq!(refined.score, legacy.score);
        assert_eq!(refined.resolution_m, 50.0);
        let mut asymmetric = SiteFinderRadioAssumptions::default();
        asymmetric.receiver.rx_sensitivity_dbm = -10.0;
        let changed = run(asymmetric, 50.0, "cpu");
        assert_eq!(changed.count_good, 0);
        assert_eq!(changed.count_none, legacy.count_good);
        assert_eq!(changed.evaluated_origin.unwrap().lat, 43.25);
        assert_eq!(changed.lat, 43.25);
    }

    #[test]
    fn fast_candidate_scores_match_cpu_real_gpu_mixed_and_failed_devices() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let (_root, terrain, landcover) = flat_cached_sources();
        let adapters: Vec<_> = GpuEngine::hardware_adapters()
            .into_iter()
            .filter_map(|(_, gpu)| gpu.map(Arc::new))
            .collect();
        let run = |devices: Vec<Arc<GpuEngine>>, cpu_lane, dispatch_failure| {
            let (sender, receiver) = std::sync::mpsc::channel();
            let mut snapshot = crate::engine::site_assumptions::test_snapshot();
            snapshot.backend = SiteScanMode::Fast.backend_identity().into();
            snapshot.terrain_sources = serde_json::to_value(terrain.config()).unwrap();
            snapshot.cluster_radius = 0;
            snapshot.radio.receiver.rx_sensitivity_dbm = -85.0;
            snapshot.radio.transmitter.antenna_directional = true;
            snapshot.radio.receiver.antenna_directional = true;
            snapshot.radio.receiver.antenna_azimuth_deg = 180.0;
            snapshot.sampling = SiteSampleMode::HexHighestLandCover;
            snapshot.use_land_cover_clutter = true;
            snapshot.factor_in_noise = true;
            snapshot.land_cover.enabled = true;
            let noise = SiteNoiseModel::new(
                landcover.clone(),
                None,
                Default::default(),
                ReferenceReceiver::default(),
            );
            let mut publication = SiteScanPublication::new(Default::default(), 0, false);
            publication.fast_test_execution = Some(FastTestExecution {
                adapters: devices,
                cpu_lane,
                dispatch_failure,
            });
            let points: Vec<_> = (0..16)
                .map(|index| {
                    (
                        43.25 + index as f64 * 0.0001,
                        -78.75 - index as f64 * 0.0001,
                    )
                })
                .collect();
            let pool = Arc::new(
                rayon::ThreadPoolBuilder::new()
                    .num_threads(4)
                    .build()
                    .unwrap(),
            );
            run_site_finder(
                snapshot.bounds,
                Some(points),
                100.0,
                500.0,
                915.0,
                20.0,
                10.0,
                0.0,
                terrain.clone(),
                None,
                sender,
                Arc::new(AtomicU64::new(1)),
                1,
                None,
                landcover.clone(),
                snapshot.land_cover.clone(),
                true,
                snapshot.sampling,
                None,
                Some(noise),
                0.37,
                true,
                3000.0,
                crate::jobs::Wake::noop(),
                Some(pool),
                snapshot.radio.clone(),
                snapshot.propagation.clone(),
                Some(snapshot),
                Some(publication),
            );
            loop {
                let update = receiver.recv_timeout(Duration::from_secs(30)).unwrap();
                if update.is_finished {
                    assert!(
                        update.phase.is_none(),
                        "Scan must finish without model switching"
                    );
                    let rows = update.snapshot.unwrap().iter().cloned().collect::<Vec<_>>();
                    assert_eq!(rows.len(), 16);
                    assert!(rows.iter().all(|row| row.count_unavailable == 0));
                    return (rows, update.assumptions.unwrap());
                }
            }
        };
        let (cpu, _) = run(Vec::new(), true, None);
        assert!(cpu[0].count_good > 0 || cpu[0].count_fair > 0 || cpu[0].count_marg > 0);
        let device_sets: Vec<_> = adapters
            .iter()
            .map(|gpu| vec![gpu.clone()])
            .chain((adapters.len() > 1).then(|| adapters.clone()))
            .collect();
        for devices in device_sets {
            for (cpu_lane, failure) in [
                (false, None),
                (true, None),
                (false, Some(false)),
                (false, Some(true)),
            ] {
                let (actual, assumptions) = run(devices.clone(), cpu_lane, failure);
                for (expected, result) in cpu.iter().zip(actual) {
                    assert_eq!(
                        (expected.lat, expected.lon, expected.evaluated_origin),
                        (result.lat, result.lon, result.evaluated_origin)
                    );
                    assert_eq!(
                        (
                            expected.count_good,
                            expected.count_fair,
                            expected.count_marg,
                            expected.count_none
                        ),
                        (
                            result.count_good,
                            result.count_fair,
                            result.count_marg,
                            result.count_none
                        )
                    );
                    assert_eq!(expected.base_score.to_bits(), result.base_score.to_bits());
                    assert_eq!(expected.score.to_bits(), result.score.to_bits());
                }
                assert_eq!(assumptions.backend, SiteScanMode::Fast.backend_identity());
                if failure.is_some() {
                    assert!(
                        assumptions
                            .data_availability
                            .contains("failed; identical CPU approximation retried")
                    );
                }
            }
        }
        if adapters.is_empty() {
            eprintln!("GPU candidate parity unqualified: no initialized physical adapter");
        }
    }

    #[test]
    fn full_scan_keeps_nonlegacy_itm_settings_and_never_adopts_supplied_gpu() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let (_root, terrain, landcover) = flat_cached_sources();
        let mut settings = crate::engine::propagation::PropagationSettings::default();
        settings.itm.climate = crate::engine::propagation::ItmClimate::MaritimeTemperateSea;
        settings.itm.confidence_percent = 90.0;
        settings.itm.reliability_percent = 99.0;
        let radio = SiteFinderRadioAssumptions::default();
        let gpu = GpuEngine::hardware_adapters()
            .into_iter()
            .find_map(|(_, gpu)| gpu.map(Arc::new));
        for propagation in [
            crate::engine::propagation::PropagationSettings::default(),
            settings,
        ] {
            let (sender, receiver) = std::sync::mpsc::channel();
            let mut snapshot = crate::engine::site_assumptions::test_snapshot();
            snapshot.propagation = propagation.clone();
            snapshot.radio = radio.clone();
            snapshot.terrain_sources = serde_json::to_value(terrain.config()).unwrap();
            snapshot.cluster_radius = 0;
            snapshot.range_m = 5_000.0;
            run_site_finder(
                snapshot.bounds,
                Some(vec![(43.25, -78.75)]),
                100.0,
                5_000.0,
                915.0,
                20.0,
                10.0,
                0.0,
                terrain.clone(),
                gpu.clone(),
                sender,
                Arc::new(AtomicU64::new(1)),
                1,
                None,
                landcover.clone(),
                Default::default(),
                false,
                SiteSampleMode::HexCenter,
                None,
                None,
                1.0,
                false,
                3000.0,
                crate::jobs::Wake::noop(),
                None,
                radio.clone(),
                propagation.clone(),
                Some(snapshot),
                None,
            );
            let finished = loop {
                let update = receiver.recv_timeout(Duration::from_secs(30)).unwrap();
                if update.is_finished {
                    break update;
                }
            };
            assert_eq!(finished.assumptions.as_ref().unwrap().backend, "cpu");
            assert_eq!(
                finished.assumptions.as_ref().unwrap().propagation,
                propagation
            );
            let result = &finished.results[0];
            let filter = ExistingCoverageFilter::from_points(&[], 100.0, 0.0);
            let mut ctx = score_ctx_with_filter(&filter);
            ctx.eirp = radio.transmitter.eirp();
            ctx.ant_gain = radio.receiver.antenna_gain_dbi;
            ctx.sys_loss = radio.receiver.system_loss_db;
            let mut expected = Tally::default();
            for ring in 1..PROFILE_POINTS {
                let path = crate::engine::propagation::calculate_path_loss_with_settings(
                    &propagation,
                    915.0,
                    radio.transmitter.antenna_height_agl,
                    radio.receiver.antenna_height_agl,
                    5_000.0 / (PROFILE_POINTS - 1) as f64,
                    &vec![120.0; ring + 1],
                );
                ctx.tally_path_loss(
                    path.path_loss_db,
                    43.25,
                    -78.75,
                    1.0,
                    1.0,
                    radio.receiver.rx_sensitivity_dbm,
                    &mut expected,
                );
            }
            assert_eq!(
                (
                    result.count_good,
                    result.count_fair,
                    result.count_marg,
                    result.count_none
                ),
                (
                    expected.good * NUM_RAYS as u32,
                    expected.fair * NUM_RAYS as u32,
                    expected.marg * NUM_RAYS as u32,
                    expected.none * NUM_RAYS as u32
                )
            );
            assert_eq!(result.count_unavailable, 0);
        }
    }

    #[test]
    fn recorded_origins_preserve_center_average_highest_and_canopy_references() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let (_root, terrain, landcover) = flat_cached_sources();
        let config = crate::engine::landcover::LandCoverConfig::default();
        for mode in SiteSampleMode::ALL {
            let origin = sample_site_origin(
                mode, 43.25, -78.75, 100.0, 111_320.0, 80_000.0, &terrain, &landcover, &config,
                None, 0,
            );
            let published = origin.published(mode, &terrain).unwrap();
            match mode {
                SiteSampleMode::HexCenter => {
                    assert_eq!((published.lat, published.lon), (43.25, -78.75));
                    assert_eq!(published.reference, SiteOriginReference::Terrain);
                }
                SiteSampleMode::HexAverage => {
                    assert_eq!((published.lat, published.lon), (43.25, -78.75));
                    assert_eq!(published.reference, SiteOriginReference::AverageTerrain);
                }
                SiteSampleMode::HexHighest => {
                    assert_eq!(published.reference, SiteOriginReference::Terrain)
                }
                SiteSampleMode::HexHighestLandCover => {
                    assert_eq!(published.reference, SiteOriginReference::CanopyTop);
                    assert_eq!(published.elevation_m, 120.0 + config.clutter_height(42));
                }
            }
            if mode != SiteSampleMode::HexHighestLandCover {
                assert_eq!(published.elevation_m, 120.0);
            }
        }
        assert!(
            !SiteFinderRadioAssumptions {
                transmitter: crate::graph::models::NodeProfile {
                    antenna_height_reference: Some(crate::graph::models::HeightReference::Surface),
                    ..Default::default()
                }
                .resolve(None),
                ..Default::default()
            }
            .supports_gpu()
        );
    }

    #[test]
    fn recorded_score_uses_actual_water_and_population_terms() {
        let filter = ExistingCoverageFilter::from_points(&[], 100.0, 0.0);
        let ctx = score_ctx_with_filter(&filter);
        let mut tally = Tally::default();
        ctx.tally_path_loss(100.0, 0.0, 0.0, 100.0, 0.25, -100.0, &mut tally);
        ctx.tally_path_loss(200.0, 0.0, 0.0, 100.0, 0.0, -95.0, &mut tally);
        let geographic = tally.calculation.geographic_score(tally.none);
        assert!((tally.score - geographic).abs() < 1e-10);
        assert_eq!(tally.calculation.noise_floor_min_dbm, Some(-100.0));
        assert_eq!(tally.calculation.noise_floor_max_dbm, Some(-95.0));
        let mut calculation = tally.calculation;
        calculation.population = Some([12.0, 4.0, 3.0]);
        assert!((calculation.raw_score(tally.none) - (14.3 + 0.001 * geographic)).abs() < 1e-10);
        let result = tally.into_result(0.0, 0.0, 100.0);
        assert_eq!(
            result.calculation.unwrap().raw_score(result.count_none) as f32,
            result.base_score
        );
    }

    #[test]
    fn recorded_diversity_math_matches_adjusted_score_and_resets() {
        let mut rows = vec![
            hex_result(0, 0, 100.0, 100.0),
            hex_result(1, 0, 100.0, 80.0),
        ];
        apply_cluster_suppression(&mut rows, 3, 0.7);
        let detail = rows[1].diversity.unwrap();
        assert_eq!(detail.neighbor_score, 100.0);
        assert_eq!(detail.distance, 1);
        let gap = (100.0 - 80.0) / 100.0;
        assert!((detail.contrast - (gap + 0.7 * (1.0 - gap))).abs() < 1e-6);
        assert_eq!(rows[1].score, rows[1].base_score * detail.factor);
        apply_cluster_suppression(&mut rows, 0, 0.7);
        assert!(rows[1].diversity.is_none());
        assert_eq!(rows[1].score, 80.0);
    }

    fn score_ctx_with_filter(filter: &ExistingCoverageFilter) -> ScoreCtx<'_> {
        ScoreCtx {
            legacy_clutter_penalty: crate::engine::propagation::uses_legacy_clutter_penalty(),
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marg: 0.0,
            eirp: 30.0,
            ant_gain: 2.0,
            sys_loss: 0.0,
            cov_filter: Some(filter),
            lcc: None,
            grade_by_population: false,
            water_weight: 1.0,
            coastline_attenuation: false,
            coastline_falloff_m: 0.0,
        }
    }

    #[test]
    fn fast_boundary_canonicalization_keeps_candidate_bands_scores_and_frozen_penalties() {
        let filter = ExistingCoverageFilter::from_points(&[], 100.0, 0.0);
        let ctx = score_ctx_with_filter(&filter);
        let noise_floor = -96.75;
        let fixed_endpoint_penalty = 7.3;
        let frozen_directional_offset = -2.8;
        let adjustment = fixed_endpoint_penalty - frozen_directional_offset;
        let mut cpu_tally = Tally::default();
        let mut gpu_tally = Tally::default();
        for threshold in [ctx.snr_good, ctx.snr_fair, ctx.snr_marg] {
            for side in [-0.0001, 0.0, 0.0001] {
                let canonical =
                    (ctx.eirp + ctx.ant_gain - ctx.sys_loss - noise_floor - threshold - adjustment
                        + side) as f32;
                for drift in [-0.006_f32, 0.006] {
                    let approximate = canonical + drift;
                    let snr = ctx.eirp - (approximate as f64 + adjustment) + ctx.ant_gain
                        - ctx.sys_loss
                        - noise_floor;
                    let corrected = super::super::site_fast::stabilize_grade_loss(
                        approximate,
                        snr,
                        [ctx.snr_good, ctx.snr_fair, ctx.snr_marg],
                        || Some(canonical),
                    )
                    .unwrap();
                    ctx.tally_path_loss(
                        canonical as f64 + adjustment,
                        47.0,
                        -122.0,
                        50.0,
                        0.37,
                        noise_floor,
                        &mut cpu_tally,
                    );
                    ctx.tally_path_loss(
                        corrected as f64 + adjustment,
                        47.0,
                        -122.0,
                        50.0,
                        0.37,
                        noise_floor,
                        &mut gpu_tally,
                    );
                }
            }
        }
        assert_eq!(
            (
                cpu_tally.good,
                cpu_tally.fair,
                cpu_tally.marg,
                cpu_tally.none
            ),
            (
                gpu_tally.good,
                gpu_tally.fair,
                gpu_tally.marg,
                gpu_tally.none
            )
        );
        assert_eq!(cpu_tally.score.to_bits(), gpu_tally.score.to_bits());
        let calls = std::sync::atomic::AtomicUsize::new(0);
        assert_eq!(
            super::super::site_fast::stabilize_grade_loss(100.0, 35.0, [20.0, 10.0, 0.0], || {
                calls.fetch_add(1, Ordering::Relaxed);
                Some(90.0)
            }),
            Some(100.0)
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(
            super::super::site_fast::stabilize_grade_loss(100.0, 20.0, [20.0, 10.0, 0.0], || None)
                .is_none()
        );
    }

    /// Coverage is binned on the global grid, so lookups must use it too:
    /// a scan's local longitude scale lands ~10^5 cells from the origin in a
    /// different cell and silently disables the filter.
    #[test]
    fn existing_coverage_filter_matches_the_cells_it_was_built_from() {
        let res = 50.0;
        let (q, r) = latlon_to_hex_global(47.6, -122.3, res);
        let (lat, lon) = hex_to_latlon_global(q, r, res);
        let filter = ExistingCoverageFilter::from_points(&[(lat, lon, 12.0)], res, 10.0);
        let ctx = score_ctx_with_filter(&filter);

        assert!(ctx.is_covered(lat, lon));
        let (far_lat, far_lon) = hex_to_latlon_global(q + 3, r, res);
        assert!(!ctx.is_covered(far_lat, far_lon));
    }

    #[test]
    fn existing_coverage_filter_keeps_the_strongest_sample_and_respects_the_cutoff() {
        let res = 50.0;
        let (lat, lon) = hex_to_latlon_global(-141_420, 70_295, res);
        let weak_then_strong = [(lat, lon, 4.0), (lat, lon, 15.0), (lat, lon, 8.0)];

        let fair = ExistingCoverageFilter::from_points(&weak_then_strong, res, 10.0);
        assert!(score_ctx_with_filter(&fair).is_covered(lat, lon));

        let good = ExistingCoverageFilter::from_points(&weak_then_strong, res, 20.0);
        assert!(!score_ctx_with_filter(&good).is_covered(lat, lon));
    }

    /// Distance in the grid's own projected plane, which is what "within one
    /// cell" has to be measured in.
    fn grid_distance_m(a: (f64, f64), b: (f64, f64)) -> f64 {
        let dy = (a.0 - b.0) * GRID_LAT_M_PER_DEG;
        let dx = (a.1 - b.1) * GRID_LON_M_PER_DEG;
        (dx * dx + dy * dy).sqrt()
    }

    #[test]
    fn test_global_hex_coordinate_roundtrip() {
        let lats = [45.5231, 37.7749, 0.0, -33.8688];
        let lons = [-122.6765, -122.4194, 0.0, 151.2093];
        let res = 100.0;

        for (&lat, &lon) in lats.iter().zip(lons.iter()) {
            let (q, r) = latlon_to_hex_global(lat, lon, res);
            let center = hex_to_latlon_global(q, r, res);

            // Re-encoding reconstructed point should yield identical (q, r)
            assert_eq!((q, r), latlon_to_hex_global(center.0, center.1, res));
        }
    }

    /// A point must land in the cell whose center it is nearest to. A grid whose
    /// forward and inverse maps disagree still round-trips, but reports centers
    /// well outside the cell — which is what draws coverage hexes off their own
    /// data and makes them jitter as a node moves.
    #[test]
    fn a_point_is_never_farther_than_one_cell_from_its_own_center() {
        for &res in &[25.0f64, 50.0, 100.0, 1000.0] {
            let mut worst = 0.0f64;
            for i in 0..120 {
                for j in 0..40 {
                    let lat = 47.36 + i as f64 * 0.0004;
                    let lon = -122.05 + j as f64 * 0.0006;
                    let (q, r) = latlon_to_hex_global(lat, lon, res);
                    worst = worst.max(grid_distance_m((lat, lon), hex_to_latlon_global(q, r, res)));
                }
            }
            assert!(
                worst <= res,
                "at {res} m resolution a point sat {worst:.1} m from its cell center"
            );
        }
    }

    /// Adjacent rows must be offset by exactly half a column. Anything else is
    /// shear: the lattice stops tiling and the drawn cells walk sideways row by
    /// row.
    #[test]
    fn rows_are_offset_by_exactly_half_a_column() {
        let res = 50.0;
        let expected_dx = 3.0f64.sqrt() / 2.0 * res;
        for r in 70_290..70_300 {
            let (_, lon_a) = hex_to_latlon_global(-141_420, r, res);
            let (_, lon_b) = hex_to_latlon_global(-141_420, r + 1, res);
            let dx = (lon_b - lon_a) * GRID_LON_M_PER_DEG;
            assert!(
                (dx - expected_dx).abs() < 1e-6,
                "row {r} to {} shears by {:.3} m",
                r + 1,
                dx - expected_dx
            );
        }
    }

    /// The drawn cell has to be the cell. Neighboring polygons must share their
    /// corners exactly, or the map shows gaps and overlaps between hexes.
    #[test]
    fn neighboring_cell_polygons_share_their_corners() {
        let res = 50.0;
        let (q, r) = (-141_420, 70_295);
        let center = hex_cell_polygon(q, r, res);
        // East neighbour shares two corners with this cell.
        let east = hex_cell_polygon(q + 1, r, res);
        let shared = center
            .iter()
            .filter(|a| east.iter().any(|b| grid_distance_m(**a, *b) < 1e-6))
            .count();
        assert_eq!(shared, 2, "east neighbour shared {shared} corners, want 2");

        // Every corner must sit exactly one circumradius from its own center.
        let cell_center = hex_to_latlon_global(q, r, res);
        for corner in center {
            let radius = grid_distance_m(corner, cell_center);
            assert!(
                (radius - res).abs() < 1e-6,
                "corner sat {radius:.4} m from the center, want {res}"
            );
        }
    }

    #[test]
    fn required_terrain_bounds_include_scan_range() {
        let bounds = required_terrain_bounds((-122.1, 47.3, -122.0, 47.4), None, 10_000.0);
        assert!(bounds.west < -122.2);
        assert!(bounds.east > -121.9);
        assert!(bounds.south < 47.22);
        assert!(bounds.north > 47.48);
    }

    #[test]
    fn recursive_scan_terrain_bounds_follow_only_the_requested_points() {
        let points = [(47.35, -122.05), (47.36, -122.33)];
        let bounds = required_terrain_bounds((-125.0, 45.0, -120.0, 50.0), Some(&points), 1_000.0);
        // The bounds hug the two points (plus the 1 km range pad), rather than
        // the much wider scan box they were requested within.
        assert!(bounds.west < -122.33 && bounds.west > -122.4);
        assert!(bounds.east > -122.05 && bounds.east < -122.0);
        assert!(bounds.south > 47.3 && bounds.south < 47.35);
        assert!(bounds.north < 47.4 && bounds.north > 47.36);
    }

    /// Builds a result whose lat/lon land exactly on hex (q, r), near the
    /// equator so the axial round-trip is exact.
    fn hex_result(q: i32, r: i32, res_m: f64, score: f32) -> SiteFinderResult {
        let lat_to_m = 111320.0;
        let x = res_m * (3.0f64.sqrt() * q as f64 + 3.0f64.sqrt() / 2.0 * r as f64);
        let y = res_m * 1.5 * r as f64;
        let lat = y / lat_to_m;
        let lon = x / (111320.0 * lat.to_radians().cos().max(0.1));
        SiteFinderResult {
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
            resolution_m: res_m,
        }
    }

    #[test]
    fn test_cluster_suppression_shape() {
        fn s(
            results: &[SiteFinderResult],
            idx: &std::collections::HashMap<(i32, i32), usize>,
            q: i32,
            r: i32,
        ) -> f32 {
            results[idx[&(q, r)]].score
        }

        let res_m = 100.0;
        let mut results = Vec::new();
        let mut idx = std::collections::HashMap::new();
        for q in -6..=6 {
            for r in -6..=6 {
                let score = match (q, r) {
                    (0, 0) | (4, 0) => 100.0, // two peaks 4 steps apart
                    (-3, 3) => 98.0,          // near-equal runner-up at distance 3
                    _ => 10.0,
                };
                idx.insert((q, r), results.len());
                results.push(hex_result(q, r, res_m, score));
            }
        }

        // Jealousy 0: suppression proportional to the relative score gap.
        apply_cluster_suppression(&mut results, 3, 0.0);

        // Peaks keep their raw score.
        assert_eq!(s(&results, &idx, 0, 0), 100.0);
        assert_eq!(s(&results, &idx, 4, 0), 100.0);
        // Donut gradient: suppression eases smoothly with distance.
        assert!(s(&results, &idx, 0, -1) < s(&results, &idx, 0, -2));
        assert!(s(&results, &idx, 0, -2) < s(&results, &idx, 0, -3));
        assert!(s(&results, &idx, 0, -3) < 10.0);
        // No cliff: just past the radius the score is untouched.
        assert!((s(&results, &idx, 0, -4) - 10.0).abs() < 1e-6);
        // Between the two peaks the rings overlap and stay suppressed.
        assert!(s(&results, &idx, 2, 0) < 6.0);
        // A near-equal site is barely affected at low jealousy.
        assert!(s(&results, &idx, -3, 3) > 95.0);
        let near_equal_gentle = s(&results, &idx, -3, 3);
        let adjacent_gentle = s(&results, &idx, 0, -1);

        // Radius 0 restores raw scores without a rescan.
        apply_cluster_suppression(&mut results, 0, 0.0);
        assert_eq!(s(&results, &idx, 0, -1), 10.0);

        // Jealousy 1: winner-take-all. Peaks are still untouched (no better
        // neighbor at any jealousy), but everything else — including a
        // near-equal runner-up whose gap-proportional suppression was almost
        // nil — now takes the full distance falloff. This is what makes the
        // best site pop out of a plateau of nearly identical scores.
        apply_cluster_suppression(&mut results, 3, 1.0);
        assert_eq!(s(&results, &idx, 0, 0), 100.0);
        assert_eq!(s(&results, &idx, 4, 0), 100.0);
        assert!(s(&results, &idx, -3, 3) < 90.0);
        assert!(s(&results, &idx, -3, 3) < near_equal_gentle);
        assert!(s(&results, &idx, 0, -1) < adjacent_gentle);
        // Distance falloff still applies past the radius even at max jealousy.
        assert!((s(&results, &idx, 0, -4) - 10.0).abs() < 1e-6);
        // The two peaks are farther apart than the radius, so both survive
        // winner-take-all: the double donut is preserved.
        assert_eq!(s(&results, &idx, 0, 0), 100.0);
        assert_eq!(s(&results, &idx, 4, 0), 100.0);
    }

    #[test]
    fn stale_site_score_request_stops_before_terrain_sampling() {
        let terrain = std::sync::Arc::new(TerrainManager::with_config_prepared(
            None,
            Default::default(),
        ));
        let generation = std::sync::atomic::AtomicU64::new(2);
        let score = evaluate_site_score_gpu_or_cpu_cancellable(
            47.61,
            -122.33,
            5_000.0,
            900.0,
            &terrain,
            None,
            10.0,
            2.0,
            33.0,
            5.0,
            2.0,
            20.0,
            10.0,
            0.0,
            None,
            &generation,
            1,
        );

        // A cancelled evaluation is `None`, not an all-zero "no coverage" breakdown.
        assert!(score.is_none());
    }

    #[test]
    fn test_subdivide_hex_returns_nested_seven_cell_cluster() {
        let parent_res = 90.0;
        let child_res = parent_res * SUBDIVISION_RESOLUTION_RATIO;
        let children = subdivide_hex(0.0, 0.0, parent_res);
        assert_eq!(children.len(), 7);
        // The parent center is one of them.
        assert!(
            children
                .iter()
                .any(|&(la, lo)| la.abs() < 1e-9 && lo.abs() < 1e-9)
        );
        let actual: std::collections::HashSet<_> = children
            .iter()
            .map(|&(la, lo)| latlon_to_hex_global(la, lo, child_res))
            .collect();
        let expected = std::collections::HashSet::from([
            (0, 0),
            (1, 0),
            (1, -1),
            (0, -1),
            (-1, 0),
            (-1, 1),
            (0, 1),
        ]);
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_subdivide_hex_covers_entire_parent() {
        let parent_res = 90.0;
        let child_res = parent_res * SUBDIVISION_RESOLUTION_RATIO;
        let children = subdivide_hex(0.0, 0.0, parent_res);
        // Children live on the global lattice, so measure in its own projected plane.
        let lat_to_m = GRID_LAT_M_PER_DEG;
        let lon_to_m = GRID_LON_M_PER_DEG;

        let inside_hex = |x: f64, y: f64, radius: f64| {
            x.abs() <= 3.0f64.sqrt() * 0.5 * radius + 1e-9
                && x.abs() / 3.0f64.sqrt() + y.abs() <= radius + 1e-9
        };

        // Sample the whole parent, including its boundary. Every point must
        // lie in at least one child; overscan outside the parent is allowed.
        for row in 0..=40 {
            let y = -parent_res + 2.0 * parent_res * row as f64 / 40.0;
            for column in 0..=40 {
                let x = -3.0f64.sqrt() * 0.5 * parent_res
                    + 3.0f64.sqrt() * parent_res * column as f64 / 40.0;
                if !inside_hex(x, y, parent_res) {
                    continue;
                }
                assert!(children.iter().any(|&(child_lat, child_lon)| {
                    let child_x = child_lon * lon_to_m;
                    let child_y = child_lat * lat_to_m;
                    inside_hex(x - child_x, y - child_y, child_res)
                }));
            }
        }
    }

    #[test]
    fn test_is_water_sample_identifies_nlcd_open_water_and_sea_level() {
        // NLCD open water class 11 is water regardless of elevation
        assert!(is_water_sample(Some(11), 50.0));
        assert!(is_water_sample(Some(11), -10.0));

        // NLCD non-water classes (e.g., 42 = Evergreen Forest) are not water even if at sea level
        assert!(!is_water_sample(Some(42), 0.0));
        assert!(!is_water_sample(Some(42), 100.0));

        // Unclassified / no land cover falls back to elevation <= 0.0
        assert!(is_water_sample(None, 0.0));
        assert!(is_water_sample(None, -5.0));
        assert!(!is_water_sample(None, 1.0));
        assert!(is_water_sample(Some(0), 0.0));
        assert!(!is_water_sample(Some(0), 10.0));
    }

    #[test]
    fn test_water_scoring_discounts_points() {
        let score_ctx = ScoreCtx {
            legacy_clutter_penalty: crate::engine::propagation::uses_legacy_clutter_penalty(),
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marg: 0.0,
            eirp: 33.0,
            ant_gain: 5.0,
            sys_loss: 2.0,
            cov_filter: None,
            lcc: None,
            grade_by_population: false,
            water_weight: 0.1,
            coastline_attenuation: false,
            coastline_falloff_m: 3000.0,
        };

        let mut land_tally = Tally::default();
        let mut water_tally = Tally::default();

        // Strong signal path loss (60 dB -> SNR = 33 - 60 + 5 - 2 - (-100) = 76 dB >= 20.0)
        let land_weight = score_ctx.sample_water_weight(false, 0.0);
        let water_weight = score_ctx.sample_water_weight(true, 0.0);
        score_ctx.tally_path_loss(
            60.0,
            45.0,
            -120.0,
            1.0,
            land_weight,
            BASELINE_NOISE_FLOOR_DBM,
            &mut land_tally,
        );
        score_ctx.tally_path_loss(
            60.0,
            45.0,
            -120.0,
            1.0,
            water_weight,
            BASELINE_NOISE_FLOOR_DBM,
            &mut water_tally,
        );

        assert!((land_tally.score - 1.0).abs() < 1e-6);
        assert!((water_tally.score - 0.1).abs() < 1e-6);
        assert_eq!(land_tally.good, 1);
        assert_eq!(water_tally.good, 1);
    }

    #[test]
    fn test_compute_ray_coastline_distances() {
        // Construct a profile of 64 points, with step = 100m.
        // Let's place land at points 0..10 (0..1000m), water at points 10..20 (1000..2000m),
        // land at points 20..64.
        let mut profile = [0.0f64; PROFILE_POINTS];
        let mut classes = [0u8; PROFILE_POINTS];
        for i in 0..PROFILE_POINTS {
            if (10..20).contains(&i) {
                // Water: class 11
                classes[i] = 11;
                profile[i] = 0.0;
            } else {
                // Land: class 41 (deciduous forest)
                classes[i] = 41;
                profile[i] = 100.0;
            }
        }

        let step_m = 100.0;
        let mut distances = [0.0f64; PROFILE_POINTS];
        let has_water = compute_ray_coastline_distances(&profile, &classes, step_m, &mut distances);

        assert!(has_water);

        // Points outside 10..20 should have dist = 0.0
        assert_eq!(distances[0], 0.0);
        assert_eq!(distances[9], 0.0);
        assert_eq!(distances[20], 0.0);

        // Point 10 is adjacent to land at point 9: distance from shoreline is 1 step = 100m.
        assert_eq!(distances[10], 100.0);
        // Point 11 is 2 steps from point 9: 200m.
        assert_eq!(distances[11], 200.0);
        // Point 19 is adjacent to land at point 20: 100m.
        assert_eq!(distances[19], 100.0);
        // Point 18 is 2 steps from point 20: 200m.
        assert_eq!(distances[18], 200.0);
    }

    #[test]
    fn test_water_coastline_attenuation() {
        let score_ctx = ScoreCtx {
            legacy_clutter_penalty: crate::engine::propagation::uses_legacy_clutter_penalty(),
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marg: 0.0,
            eirp: 33.0,
            ant_gain: 5.0,
            sys_loss: 2.0,
            cov_filter: None,
            lcc: None,
            grade_by_population: false,
            water_weight: 0.10,
            coastline_attenuation: true,
            coastline_falloff_m: 3000.0,
        };

        // Land is always 1.0
        assert_eq!(score_ctx.sample_water_weight(false, 5000.0), 1.0);

        // Water right at shoreline (dist <= 0) gets 1.0
        assert_eq!(score_ctx.sample_water_weight(true, 0.0), 1.0);

        // Water at 3000m (1 falloff distance) gets 0.10 + 0.90 * e^-1 ~ 0.10 + 0.90 * 0.367879 = 0.43109
        let weight_3km = score_ctx.sample_water_weight(true, 3000.0);
        let expected_3km = 0.10 + 0.90 * (-1.0f64).exp();
        assert!((weight_3km - expected_3km).abs() < 1e-4);

        // Deep ocean (dist -> inf) falls off to floor (0.10)
        let weight_far = score_ctx.sample_water_weight(true, 100_000.0);
        assert!((weight_far - 0.10).abs() < 1e-4);
    }

    #[test]
    fn reference_receiver_sits_near_thermal_not_at_the_grade_threshold() {
        let receiver = ReferenceReceiver::default();
        assert!((receiver.resolved_noise_figure_db() - REFERENCE_NOISE_FIGURE_DB).abs() < 1e-9);

        // The trap this guards: deriving the figure from the sensitivity puts
        // the reference front end ~23 dB above thermal, and nothing the ambient
        // model can produce at UHF lifts a floor that high. A toggle that
        // promises to move the floor would then never move it.
        let derived = ReferenceReceiver {
            noise_figure_db: None,
            ..ReferenceReceiver::default()
        };
        assert!(derived.resolved_noise_figure_db() > 20.0);
    }

    #[test]
    fn candidate_noise_floor_is_the_baseline_when_a_scan_is_canceled() {
        let cancel = AtomicU64::new(7);
        let model = SiteNoiseModel::new(
            Arc::new(crate::engine::landcover::LandCoverManager::new(None)),
            None,
            crate::engine::ambient_noise::AmbientNoiseConfig::default(),
            ReferenceReceiver::default(),
        );
        // A stale version makes the land-cover sampler return empty without
        // fetching anything, so this also pins that a canceled scan neither
        // downloads tiles nor invents a penalty from the empty result.
        let floor = model.noise_floor_dbm(37.5, -122.0, 915.0, Some(&cancel), 8);
        assert!((floor - BASELINE_NOISE_FLOOR_DBM).abs() < 1e-9);
        let mut selected = model;
        selected.receiver = ReferenceReceiver {
            sensitivity_dbm: -87.0,
            noise_equivalent_bandwidth_hz: 25_000.0,
            noise_figure_db: Some(3.0),
        };
        assert_eq!(
            selected.noise_floor_dbm(37.5, -122.0, 915.0, Some(&cancel), 8),
            -87.0
        );
    }

    #[test]
    fn atmospheric_site_noise_uses_actual_receiver_and_compatible_measurements() {
        let root = tempfile::tempdir().unwrap();
        let cancel = AtomicU64::new(7);
        let mut model = SiteNoiseModel::new(
            Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
                root.path().into(),
            ))),
            None,
            crate::engine::ambient_noise::AmbientNoiseConfig::default(),
            ReferenceReceiver::default(),
        );
        let baseline = -92.125;
        assert_eq!(
            model
                .receiver_noise_floor_dbm((40.0, 165.0), 25.0, baseline, Some(&cancel), 8)
                .to_bits(),
            baseline.to_bits()
        );
        model.config.atmospheric =
            Some(crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(1, 0));
        let first = model.receiver_noise_floor_dbm((40.0, 165.0), 25.0, baseline, Some(&cancel), 8);
        let second = model.receiver_noise_floor_dbm((0.0, 0.0), 25.0, baseline, Some(&cancel), 8);
        assert!(first.is_finite() && second.is_finite());
        assert!(
            (first - second).abs() > 1e-6,
            "Different receiving locations must not reuse candidate-origin atmospheric noise"
        );
        assert!(
            model
                .receiver_noise_floor_dbm((40.0, 165.0), 915.0, baseline, Some(&cancel), 8)
                .is_nan()
        );
        let mut radio = crate::graph::models::NodeProfile::default().resolve(None);
        radio.equipment_configuration_id = "reference-radio".into();
        radio.measured_noise_floors.push(serde_json::from_value(serde_json::json!({"center_frequency_hz":25000000.0,"noise_equivalent_bandwidth_hz":radio.noise_equivalent_bandwidth_hz,"equipment_configuration_id":"reference-radio","value_dbm":-73.0})).unwrap());
        model.receiver_radio = Some(radio);
        assert_eq!(
            model.receiver_noise_floor_dbm((40.0, 165.0), 25.0, baseline, Some(&cancel), 8),
            -73.0
        );
        assert_eq!(
            model.receiver_noise_floor_dbm((0.0, 0.0), 25.0, baseline, Some(&cancel), 8),
            -73.0
        );
    }

    #[test]
    fn scan_points_for_bounds_fills_all_quadrants_and_corners() {
        // A typical map viewport covering a non-square area
        let bounds = (-122.5, 47.3, -122.0, 47.7);
        let sf_res = 500.0;
        let points = scan_points_for_bounds(bounds, sf_res);
        assert!(!points.is_empty(), "Scan points must not be empty");

        let (min_lon, min_lat, max_lon, max_lat) = bounds;
        let mid_lat = (min_lat + max_lat) * 0.5;
        let mid_lon = (min_lon + max_lon) * 0.5;

        // All points must lie within the requested bounding box
        assert!(
            points.iter().all(|&(lat, lon)| lat >= min_lat
                && lat <= max_lat
                && lon >= min_lon
                && lon <= max_lon),
            "All generated scan points must be within bounds"
        );

        // Every quadrant must have points — a diagonal stripe bug would leave
        // the off-diagonal quadrants (NW and SE) completely empty.
        let sw_count = points
            .iter()
            .filter(|&&(lat, lon)| lat < mid_lat && lon < mid_lon)
            .count();
        let se_count = points
            .iter()
            .filter(|&&(lat, lon)| lat < mid_lat && lon > mid_lon)
            .count();
        let nw_count = points
            .iter()
            .filter(|&&(lat, lon)| lat > mid_lat && lon < mid_lon)
            .count();
        let ne_count = points
            .iter()
            .filter(|&&(lat, lon)| lat > mid_lat && lon > mid_lon)
            .count();

        assert!(
            sw_count > 10,
            "SW quadrant must have points, got {sw_count}"
        );
        assert!(
            se_count > 10,
            "SE quadrant must have points, got {se_count}"
        );
        assert!(
            nw_count > 10,
            "NW quadrant must have points, got {nw_count}"
        );
        assert!(
            ne_count > 10,
            "NE quadrant must have points, got {ne_count}"
        );

        // The distance from each corner of the bounding box to the nearest
        // generated candidate must be on the order of the grid spacing (not kilometers away).
        let corners = [
            (min_lat, min_lon),
            (min_lat, max_lon),
            (max_lat, min_lon),
            (max_lat, max_lon),
        ];
        for &(c_lat, c_lon) in &corners {
            let min_dist_m = points
                .iter()
                .map(|&(lat, lon)| {
                    crate::engine::terrain::haversine_distance_m(c_lat, c_lon, lat, lon)
                })
                .fold(f64::INFINITY, f64::min);
            assert!(
                min_dist_m <= sf_res * 2.5,
                "Corner ({c_lat}, {c_lon}) was {min_dist_m:.1}m from nearest point (expected <= {}m)",
                sf_res * 2.5
            );
        }
    }

    /// Candidate centers must be exact global-lattice cell centers, so the global binning used by
    /// coverage filtering and cluster suppression maps each one back to itself — at any latitude.
    #[test]
    fn scan_points_round_trip_through_the_global_lattice() {
        for &(bounds, res) in &[
            ((-122.5, 47.3, -122.0, 47.7), 500.0),
            ((-122.35, 47.55, -122.30, 47.58), 50.0),
            ((10.0, -33.9, 10.2, -33.7), 200.0),
            ((-0.05, -0.05, 0.05, 0.05), 100.0),
        ] {
            let points = scan_points_for_bounds(bounds, res);
            assert!(!points.is_empty());
            for &(lat, lon) in &points {
                let (q, r) = latlon_to_hex_global(lat, lon, res);
                assert_eq!(hex_to_latlon_global(q, r, res), (lat, lon));
            }
            // Deterministic: same inputs, same ordered output.
            assert_eq!(points, scan_points_for_bounds(bounds, res));
        }
    }

    #[test]
    fn subdivided_children_land_on_the_global_child_lattice() {
        let parent_res = 90.0;
        let child_res = parent_res * SUBDIVISION_RESOLUTION_RATIO;
        let (q, r) = latlon_to_hex_global(47.6, -122.3, parent_res);
        let (lat, lon) = hex_to_latlon_global(q, r, parent_res);
        let children = subdivide_hex(lat, lon, parent_res);
        assert_eq!(children.len(), 7);
        for &(clat, clon) in &children {
            let (cq, cr) = latlon_to_hex_global(clat, clon, child_res);
            assert_eq!(hex_to_latlon_global(cq, cr, child_res), (clat, clon));
        }
        assert!(
            children.contains(&(lat, lon)) || {
                let (cq, cr) = latlon_to_hex_global(lat, lon, child_res);
                children.contains(&hex_to_latlon_global(cq, cr, child_res))
            }
        );
    }

    #[test]
    fn scan_points_for_bounds_handles_degenerate_or_invalid_inputs() {
        assert!(scan_points_for_bounds((-122.0, 47.0, -122.0, 47.0), 100.0).is_empty());
        assert!(scan_points_for_bounds((-122.0, 47.0, -122.5, 47.5), 0.0).is_empty());
        assert!(scan_points_for_bounds((-122.0, 47.0, -122.5, 47.5), -50.0).is_empty());
        assert!(scan_points_for_bounds((f64::NAN, 47.0, -122.0, 47.5), 100.0).is_empty());
    }
}
