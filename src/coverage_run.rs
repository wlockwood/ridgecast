//! Generating a coverage map for one or more transmitters.
//!
//! A coverage run asks, for every cell on a grid around each node, what fade
//! margin a receiver there would see. It is the most expensive operation in
//! RidgeCast: each cell needs a terrain profile, each node needs its own grid,
//! and each node needs its terrain and optional surface inputs prepared.
//!
//! It lives at the crate root rather than in `app` because nothing about it is
//! interactive. The desktop application and a headless caller need identical
//! answers, and a second implementation would be a second set of numbers.
//!
//! # Shape of a run
//!
//! 1. Check the disk cache; a node whose grid is already held is skipped.
//! 2. Estimate the decoded terrain the remaining nodes need, and stop if it would
//!    exceed the cache budget (see [`CoverageRun::on_budget_exceeded`]).
//! 3. Plan the full terrain, land-cover and LiDAR footprints and queue missing
//!    inputs on download workers, separate from calculation workers.
//! 4. Evaluate whichever nodes have their inputs ready while downloads continue,
//!    then merge those onto the output grid in the original node order.
//!
//! Results stream back as [`CoverageUpdate`] batches so a caller can show partial
//! coverage while the rest computes. [`Wake`] is nudged whenever there is
//! something new to look at.
//!
//! # Versioning
//!
//! A run carries a `version` and a shared cancel flag. Starting a newer run bumps
//! the flag, and this run abandons its remaining work at the next check.
//! Superseded preparation stops acquiring inputs; completed cache entries remain
//! available to subsequent runs.

use crate::calc_phases::{CalcPhase, PhaseUpdate};
use crate::engine::ambient_noise::AmbientNoiseConfig;
use crate::engine::coverage_cache::CoverageCache;
use crate::engine::gpu::GpuEngine;
use crate::engine::landcover::{LandCoverConfig, LandCoverManager};
use crate::engine::link_budget::{free_space_budget_db, free_space_snr_db};
use crate::engine::parallel::CoverageGeneration;
use crate::engine::propagation::PropagationSettings;
use crate::engine::terrain::{CoverageCacheEstimate, TerrainManager};
use crate::graph::models::{NodeId, ResolvedNodeProfile};
use crate::jobs::Wake;
use crate::jobs::{
    BestUnitAdjacency, BestUnitCoverage, CoverageAlgorithm, CoverageMergeMode, CoverageMode,
    CoverageNodeMargin, CoverageNodeSummary, CoverageUpdate, HexCell,
};
use std::collections::HashSet;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};

/// One radial-sweep ray: `(ray index, elevations in m, land-cover classes, clutter heights in m,
/// terrain_missing)`. The vectors are cut short at the first missing terrain sample, and
/// `terrain_missing` records that the cut happened.
pub type CoverageRayProfile = (usize, Vec<f64>, Vec<u8>, Vec<f64>, bool);

/// A merged-grid coordinate with an optional value from an identical node grid.
type CoverageFoldCell = (i32, i32, f64, f64, Option<f32>);

/// Merged result grid: hex `(q, r)` to `(best fade margin in dB, owning node)`.
pub type CoverageGrid = std::collections::HashMap<(i32, i32), (f64, crate::graph::models::NodeId)>;

/// Picks which node owns a cell: the higher fade margin, with an exact tie going to the node
/// earlier in the selection so the result does not depend on which node finished first.
fn preferred_coverage_owner(
    current: (f64, NodeId),
    candidate: (f64, NodeId),
    node_positions: &std::collections::HashMap<NodeId, usize>,
) -> (f64, NodeId) {
    let candidate_first = node_positions
        .get(&candidate.1)
        .copied()
        .unwrap_or(usize::MAX)
        < node_positions
            .get(&current.1)
            .copied()
            .unwrap_or(usize::MAX);
    if candidate.0 > current.0 || (candidate.0 == current.0 && candidate_first) {
        candidate
    } else {
        current
    }
}

/// Point `range_m` from `origin` along a math-convention angle (0 = east, counter-clockwise),
/// with longitude kept within 180 degrees of the origin's so antimeridian rays stay continuous.
fn coverage_radial_point(origin: (f64, f64), angle_deg: f64, range_m: f64) -> (f64, f64) {
    let (lat, lon) = crate::engine::terrain::geodesic_destination(
        origin.0,
        origin.1,
        (90.0 - angle_deg).to_radians(),
        range_m,
    );
    (
        lat,
        origin.1 + (lon - origin.1 + 180.0).rem_euclid(360.0) - 180.0,
    )
}

/// Point `fraction` (0 to 1) of the way between two endpoints, interpolated linearly in
/// lat/lon along the shorter longitude difference so it works across the antimeridian.
fn coverage_profile_point(endpoints: [(f64, f64); 2], fraction: f64) -> (f64, f64) {
    let [(lat1, lon1), (lat2, lon2)] = endpoints;
    let longitude_delta = (lon2 - lon1 + 180.0).rem_euclid(360.0) - 180.0;
    (
        lat1 + (lat2 - lat1) * fraction,
        (lon1 + longitude_delta * fraction + 180.0).rem_euclid(360.0) - 180.0,
    )
}

/// Extra land-cover radius, in meters, to prefetch so ambient-noise histograms near the edge
/// of coverage have data. Zero for coverage referenced to rated sensitivity.
fn coverage_land_cover_padding(noise: &AmbientNoiseConfig, use_effective_noise: bool) -> f64 {
    if use_effective_noise {
        // Histograms inspect a bounding rectangle around each receiver.
        // Its corners reach sqrt(2) times the configured circular radius.
        noise.context_radius_m.max(noise.local_radius_m) * std::f64::consts::SQRT_2
    } else {
        0.0
    }
}

/// Sentinel fade margin (`f32::MAX`) for a cell whose terrain was unavailable, not a real
/// signal level. Kept out of persistent coverage caches so missing terrain is retried later.
/// The name is retained for callers of the original offline-only API.
pub const COVERAGE_UNAVAILABLE_OFFLINE: f32 = f32::MAX;

/// Elevation samples along a path. Previews may fetch missing terrain on the spot; full runs
/// read only what the preparation queue already cached, so calculation workers never block on
/// the network. Returns an empty `Vec` if the run was cancelled mid-way.
fn sample_coverage_terrain(
    terrain: &TerrainManager,
    endpoints: [(f64, f64); 2],
    points: usize,
    generation: &CoverageGeneration<'_>,
    is_preview: bool,
) -> Vec<crate::engine::terrain::ElevationSample> {
    let [(lat1, lon1), (lat2, lon2)] = endpoints;
    if is_preview {
        return terrain.generate_profile_samples(
            lat1,
            lon1,
            lat2,
            lon2,
            points,
            Some(generation.current),
            generation.version,
        );
    }
    // All acquisitions belong to the preparation queue. Missing/failed data
    // remains unavailable; calculation workers never wait on a new download.
    let mut terrain = terrain.cached_worker_sampler();
    let mut samples = Vec::with_capacity(points);
    for index in 0..points {
        if index % 10 == 0 && !generation.is_current() {
            return Vec::new();
        }
        let fraction = index as f64 / points.saturating_sub(1).max(1) as f64;
        let (lat, lon) = coverage_profile_point(endpoints, fraction);
        samples.push(terrain.sample(lat, lon));
    }
    samples
}

/// Which radio and coordinate the receiver-side noise floor is evaluated at: the test node at
/// each cell for Tx coverage, the fixed node itself for Rx coverage.
fn coverage_receiver_location<'a>(
    mode: CoverageMode,
    node: &'a ResolvedNodeProfile,
    test_node: &'a ResolvedNodeProfile,
    point: (f64, f64),
) -> crate::engine::ambient_noise::ReceiverNoiseLocation<'a> {
    match mode {
        CoverageMode::TxCoverage => crate::engine::ambient_noise::ReceiverNoiseLocation {
            radio: test_node,
            coordinate: point,
        },
        CoverageMode::RxCoverage => crate::engine::ambient_noise::ReceiverNoiseLocation {
            radio: node,
            coordinate: (node.lat, node.lon),
        },
        CoverageMode::TwoWayCoverage => unreachable!("two-way runner evaluates each direction"),
    }
}

/// Receiver reference level in dBm. Ordinary coverage uses rated sensitivity
/// unless atmospheric noise is enabled. Packet Delivery uses the modeled floor.
fn coverage_receiver_reference<'a>(
    location: crate::engine::ambient_noise::ReceiverNoiseLocation<'a>,
    use_effective_noise: bool,
    evaluate: impl FnOnce(crate::engine::ambient_noise::ReceiverNoiseLocation<'a>) -> f64,
) -> f64 {
    if use_effective_noise {
        evaluate(location)
    } else {
        // This opt-in must not recalibrate existing coverage or trigger new I/O.
        location.radio.rx_sensitivity_dbm
    }
}

/// Elevations for a vertex-grid profile, or `None` if any sample is a fallback (terrain
/// missing), since a hole anywhere on the path makes the whole result untrustworthy.
pub fn coverage_profile_from_samples(
    samples: Vec<crate::engine::terrain::ElevationSample>,
) -> Option<Vec<f64>> {
    if samples
        .iter()
        .any(|sample| sample.source == crate::engine::terrain::ElevationSource::Fallback)
    {
        None
    } else {
        Some(
            samples
                .into_iter()
                .map(|sample| sample.elevation_m)
                .collect(),
        )
    }
}

/// Elevations for a radial ray up to its first fallback sample, plus whether the ray was cut.
pub fn coverage_ray_from_samples(
    samples: Vec<crate::engine::terrain::ElevationSample>,
) -> (Vec<f64>, bool) {
    // Later valid samples cannot repair a missing point along the path, but
    // the surveyed prefix still supports coverage closer to the transmitter.
    let valid_len = samples
        .iter()
        .position(|sample| sample.source == crate::engine::terrain::ElevationSource::Fallback)
        .unwrap_or(samples.len());
    let missing = valid_len < samples.len();
    (
        samples
            .into_iter()
            .take(valid_len)
            .map(|sample| sample.elevation_m)
            .collect(),
        missing,
    )
}

/// Per-cell margins of every node that reaches the cell, kept for Best Unit style merges.
pub type BestUnitMargins = std::collections::HashMap<(i32, i32), PendingCoverageMargins>;

pub type Rgba = (u8, u8, u8, u8);

/// Qualitative colors used to distinguish Best Unit and Unique Coverage owners.
///
/// Use vivid warm and purple hues to keep coverage distinct from basemap water and vegetation.
/// The first few entries span the widest range of hues for maps with only a few owners.
pub const BEST_UNIT_PALETTE: [Rgba; 12] = [
    (255, 208, 0, 255),  // golden yellow
    (150, 36, 239, 255), // violet
    (229, 31, 53, 255),  // scarlet
    (255, 64, 191, 255), // hot pink
    (255, 129, 0, 255),  // orange
    (237, 0, 255, 255),  // fuchsia
    (255, 114, 92, 255), // coral
    (198, 64, 0, 255),   // burnt orange
    (255, 236, 36, 255), // lemon yellow
    (206, 0, 95, 255),   // raspberry
    (207, 98, 255, 255), // orchid
    (255, 182, 64, 255), // amber
];

/// Coverage keeps full per-node margins for analysis and hover details. Keep
/// their total bounded as well as the number of cells: otherwise a dense
/// Best Unit run grows with `cells × selected_nodes` and can exhaust memory.
pub const MAX_RETAINED_COVERAGE_MARGINS: f64 = 4_000_000.0;

/// How many cells are published per batch. Larger batches amortize channel overhead
/// across high-resolution runs without letting UI frames accumulate unboundedly.
const COVERAGE_RESULT_CHUNK_SIZE: usize = 4_000;

/// Maximum cached nodes validated and folded per parallel Rayon batch.
const CACHED_NODE_BATCH_SIZE: usize = 32;

/// Minimum interval between progress-only updates emitted while folding cached nodes.
const CACHED_PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(33);

/// Sorted column-indexed node coverage grid matching `valid_hexes` cell order so coarsened
/// lookups (`!direct_grid`) avoid building a 120k-entry `HashMap` per node.
struct NodeHexGrid {
    cells: Vec<(i32, i32, f64, f64)>,
    q_min: i32,
    col_ranges: Vec<(usize, usize)>,
}

impl NodeHexGrid {
    fn build_full(
        lat: f64,
        lon: f64,
        range_m: f64,
        node_res_m: f64,
        is_current: impl Fn() -> bool,
    ) -> Option<Self> {
        let (q_center, r_center) =
            crate::engine::site_finder::latlon_to_hex_global(lat, lon, node_res_m);
        let hex_w = 3.0f64.sqrt() * node_res_m;
        let hex_h = 2.0 * node_res_m;
        // Axial-coordinate window that encloses the range disc; the exact distance test
        // below trims it.
        let max_r = (range_m / (hex_h * 0.75)).ceil() as i32;
        let max_q = (range_m / hex_w).ceil() as i32 + (max_r as f64 / 2.0).ceil() as i32;
        let q_min = q_center - max_q;
        let cols = (2 * max_q + 1).max(0) as usize;
        let mut cells = Vec::new();
        let mut col_ranges = Vec::with_capacity(cols);
        for q in -max_q..=max_q {
            if !is_current() {
                return None;
            }
            let start = cells.len();
            let q_abs = q_center + q;
            for r in -max_r..=max_r {
                let r_abs = r_center + r;
                let (cell_lat, cell_lon) =
                    crate::engine::site_finder::hex_to_latlon_global(q_abs, r_abs, node_res_m);
                let dist =
                    crate::engine::terrain::haversine_distance_m(lat, lon, cell_lat, cell_lon);
                if dist <= range_m {
                    cells.push((q_abs, r_abs, cell_lat, cell_lon));
                }
            }
            col_ranges.push((start, cells.len()));
        }
        Some(Self {
            cells,
            q_min,
            col_ranges,
        })
    }

    fn index_of(&self, q: i32, r: i32) -> Option<usize> {
        let col = usize::try_from(q.checked_sub(self.q_min)?).ok()?;
        let &(start, end) = self.col_ranges.get(col)?;
        if start == end {
            return None;
        }
        let first_r = self.cells[start].1;
        let last_r = self.cells[end - 1].1;
        if r < first_r || r > last_r {
            return None;
        }
        if let Some(span) = last_r
            .checked_sub(first_r)
            .and_then(|d| usize::try_from(d).ok())
            && span + 1 == end - start
        {
            return Some(start + (r - first_r) as usize);
        }
        self.cells[start..end]
            .binary_search_by_key(&r, |cell| cell.1)
            .ok()
            .map(|offset| start + offset)
    }
}

struct FoldedNode {
    position: usize,
    free_space_hexes: Vec<(i32, i32)>,
    unavailable_candidates: Vec<(i32, i32)>,
    reachable: Vec<((i32, i32), f32)>,
    secondary_snrs: Option<Vec<f32>>,
}

struct FoldGridParams<'a> {
    test_node: &'a ResolvedNodeProfile,
    mode: CoverageMode,
    freq_mhz: f64,
    global_range_m: f64,
    hex_res_m: f64,
    snr_marginal: f64,
    snr_threshold: f64,
    is_study: bool,
    atmospheric_noise: bool,
    noise_at:
        &'a (dyn Fn(crate::engine::ambient_noise::ReceiverNoiseLocation<'_>) -> Option<f64> + Sync),
    is_current: &'a (dyn Fn() -> bool + Sync),
}

fn fold_node_grid(
    position: usize,
    node: &ResolvedNodeProfile,
    node_res_m: f64,
    node_grid: &NodeHexGrid,
    snrs: &[f32],
    secondary_snrs: Option<Vec<f32>>,
    params: &FoldGridParams<'_>,
) -> Option<FoldedNode> {
    let range_m = node.coverage_range_m.unwrap_or(params.global_range_m);
    let direct_grid = (node_res_m - params.hex_res_m).abs() <= f64::EPSILON;
    let (fs_src, fs_dst) = match params.mode {
        CoverageMode::TxCoverage => (node, params.test_node),
        CoverageMode::RxCoverage => (params.test_node, node),
        CoverageMode::TwoWayCoverage => unreachable!("handled by two-way runner"),
    };
    let free_space_budget = free_space_budget_db(fs_src, fs_dst, params.freq_mhz);
    let fold_noise_at = |point| {
        (params.noise_at)(coverage_receiver_location(
            params.mode,
            node,
            params.test_node,
            point,
        ))
    };
    let fixed_noise = (params.atmospheric_noise && params.mode == CoverageMode::RxCoverage)
        .then(|| fold_noise_at((node.lat, node.lon)));

    let mut free_space_hexes = Vec::new();
    let mut unavailable_candidates = Vec::new();
    let mut reachable = Vec::new();

    if direct_grid {
        for (idx, (&(q, r, lat, lon), &snr)) in node_grid.cells.iter().zip(snrs).enumerate() {
            if idx.is_multiple_of(256) && !(params.is_current)() {
                return None;
            }
            let dist_m = crate::engine::terrain::haversine_distance_m(node.lat, node.lon, lat, lon);
            if dist_m > range_m {
                continue;
            }
            let pattern_db = node.pattern_offset_db(crate::graph::models::bearing_deg(
                node.lat, node.lon, lat, lon,
            ));
            let mut free_space_snr = free_space_snr_db(free_space_budget, dist_m, pattern_db);
            if params.atmospheric_noise
                && let Some(reference) = fixed_noise.unwrap_or_else(|| fold_noise_at((lat, lon)))
            {
                free_space_snr += fs_dst.rx_sensitivity_dbm - reference;
            }
            if free_space_snr > params.snr_marginal
                || (params.is_study && free_space_snr >= params.snr_threshold)
            {
                free_space_hexes.push((q, r));
            }
            if snr == COVERAGE_UNAVAILABLE_OFFLINE {
                unavailable_candidates.push((q, r));
            } else if snr as f64 >= params.snr_threshold {
                reachable.push(((q, r), snr));
            }
        }
    } else {
        let (merged_q_center, merged_r_center) =
            crate::engine::site_finder::latlon_to_hex_global(node.lat, node.lon, params.hex_res_m);
        let merged_max_r = (range_m / (2.0 * params.hex_res_m * 0.75)).ceil() as i32;
        let merged_max_q = (range_m / (3.0f64.sqrt() * params.hex_res_m)).ceil() as i32
            + (merged_max_r as f64 / 2.0).ceil() as i32;
        for dq in -merged_max_q..=merged_max_q {
            if !(params.is_current)() {
                return None;
            }
            for dr in -merged_max_r..=merged_max_r {
                let (q, r) = (merged_q_center + dq, merged_r_center + dr);
                let (lat, lon) =
                    crate::engine::site_finder::hex_to_latlon_global(q, r, params.hex_res_m);
                let dist_m =
                    crate::engine::terrain::haversine_distance_m(node.lat, node.lon, lat, lon);
                if dist_m > range_m {
                    continue;
                }
                let pattern_db = node.pattern_offset_db(crate::graph::models::bearing_deg(
                    node.lat, node.lon, lat, lon,
                ));
                let mut free_space_snr = free_space_snr_db(free_space_budget, dist_m, pattern_db);
                if params.atmospheric_noise
                    && let Some(reference) =
                        fixed_noise.unwrap_or_else(|| fold_noise_at((lat, lon)))
                {
                    free_space_snr += fs_dst.rx_sensitivity_dbm - reference;
                }
                if free_space_snr > params.snr_marginal
                    || (params.is_study && free_space_snr >= params.snr_threshold)
                {
                    free_space_hexes.push((q, r));
                }
                let (nq, nr) =
                    crate::engine::site_finder::latlon_to_hex_global(lat, lon, node_res_m);
                let Some(idx) = node_grid.index_of(nq, nr) else {
                    continue;
                };
                let snr = snrs[idx];
                if snr == COVERAGE_UNAVAILABLE_OFFLINE {
                    unavailable_candidates.push((q, r));
                } else if snr as f64 >= params.snr_threshold {
                    reachable.push(((q, r), snr));
                }
            }
        }
    }

    Some(FoldedNode {
        position,
        free_space_hexes,
        unavailable_candidates,
        reachable,
        secondary_snrs,
    })
}

/// Upper bound on rays in the radial sweep, so a fine angular resolution over a
/// long range cannot become unbounded work.
const MAX_RADIAL_RAYS: usize = 720;

/// Area of a pointy-topped hexagon whose center-to-corner radius is 1.
pub const HEX_AREA_PER_RADIUS_SQUARED: f64 = 2.598_076;

/// How many cells one node's own coverage grid may hold. Chosen so a node at a
/// typical range lands on the same resolution the old whole-run bound gave a
/// single-node run, which is the case the cell size was tuned on.
pub const MAX_HEXES_PER_NODE: f64 = 120_000.0;

/// The cell size of one node's own coverage grid.
///
/// **This must stay a pure function of that one node's inputs.** It is part of
/// the coverage cache key, by way of `CoverageCacheInputs::res_m`, so anything
/// else it consulted would make a node's cached grid depend on the company it
/// keeps. That is not hypothetical: this used to be derived from the bounding
/// box and the node count of the whole run, so selecting or deselecting *any*
/// node moved the cell size of *every* node, every cached grid missed, and a
/// run that should have been instant recalculated nodes whose coverage was
/// already on the screen. The run-level memory bound that needs to know about
/// the rest of the selection lives in `merged_grid_resolution_m` instead, and
/// is applied to the merged map rather than to what each node computes.
///
/// The bound here is per node and geometric: a node's disc of radius `range_m`
/// must not need more than [`MAX_HEXES_PER_NODE`] cells. Below that the user's
/// requested resolution is honoured exactly.
pub fn node_grid_resolution_m(
    range_m: f64,
    requested_res_m: f64,
) -> crate::engine::coverage_cache::NodeGridResolution {
    let disc_area = std::f64::consts::PI * range_m * range_m;
    let min_cell_area = disc_area / MAX_HEXES_PER_NODE;
    let floor = (min_cell_area / HEX_AREA_PER_RADIUS_SQUARED).sqrt();
    crate::engine::coverage_cache::NodeGridResolution::from_node_grid(
        requested_res_m.max(10.0).max(floor),
    )
}

/// The cell size of the grid a run merges its nodes onto and draws.
///
/// This is where a bound that has to know about the whole selection belongs.
/// `bb_area` is the run's combined footprint and `max_hexes` already folds in
/// its node count, so this moves whenever the selection does — which is fine,
/// because nothing is cached against it. It is never finer than the node grids
/// feeding it (`coarsest_node_res_m`): a merged cell takes its value from the
/// node cell its center falls in, and a merged grid finer than the node grid
/// would leave merged cells with no node cell to sample.
pub fn merged_grid_resolution_m(
    bb_area: f64,
    requested_res_m: f64,
    coarsest_node_res_m: f64,
    max_hexes: f64,
) -> f64 {
    let min_cell_area = bb_area / max_hexes.max(1.0);
    let floor = (min_cell_area / HEX_AREA_PER_RADIUS_SQUARED).sqrt();
    requested_res_m
        .max(10.0)
        .max(floor)
        .max(coarsest_node_res_m)
}

/// Avoid allocating a `Vec` (and its capacity) for the common single-owner
/// cell. The vector is created only when a second node reaches that cell.
pub enum PendingCoverageMargins {
    One(CoverageNodeMargin),
    Many(Vec<CoverageNodeMargin>),
}

impl PendingCoverageMargins {
    pub fn push(&mut self, margin: CoverageNodeMargin) {
        match self {
            Self::One(first) => {
                *self = Self::Many(vec![*first, margin]);
            }
            Self::Many(margins) => margins.push(margin),
        }
    }

    pub fn into_vec(self) -> Vec<CoverageNodeMargin> {
        match self {
            Self::One(margin) => vec![margin],
            Self::Many(margins) => margins,
        }
    }

    #[cfg(test)]
    fn as_slice(&self) -> &[CoverageNodeMargin] {
        match self {
            Self::One(margin) => std::slice::from_ref(margin),
            Self::Many(margins) => margins,
        }
    }
}

/// How a run treats the coverage cache and the decoded-terrain budget check.
///
/// `Normal` reads the cache and stops for confirmation if the misses would exceed the budget.
/// `BudgetConfirmed` reads the cache but skips the budget check. `Recompute` ignores cached
/// grids (it also skips the budget check, which only applies to `Normal`).
#[derive(Clone, Copy, PartialEq)]
pub enum CoverageRunPolicy {
    Normal,
    Recompute,
    BudgetConfirmed,
}

/// Three of a hex's six neighbors, so visiting each cell counts every shared edge exactly once.
pub const FORWARD_HEX_NEIGHBORS: [(i32, i32); 3] = [(1, 0), (0, 1), (1, -1)];

/// Whether preflight can bypass preparation. With node-blob LiDAR on, a
/// revision-zero hit must first give preparation a chance to obtain a measured
/// surface. The solver can reuse that hit if the prepared revision is still zero.
pub fn coverage_cache_entry_is_usable(
    entry_exists: bool,
    measured_node_surface_enabled: bool,
    surface_revision: u64,
) -> bool {
    entry_exists && (!measured_node_surface_enabled || surface_revision != 0)
}

/// Preflight cache admission for measured-surface coverage: reuses cached grids
/// immediately when a measured surface matches, when no blob surface is needed,
/// when online discovery already confirmed `NoAcquisitionCoverage` in this
/// session, or while `Work Offline` is enabled.
pub(crate) fn coverage_preflight_entry_is_usable(
    entry_exists: bool,
    measured_node_surface_enabled: bool,
    surface_status: crate::engine::itm_dsm::CachedNodeSurfaceStatus,
    downloads_offline: bool,
) -> bool {
    if !entry_exists {
        return false;
    }
    if !measured_node_surface_enabled || downloads_offline {
        return true;
    }
    matches!(
        surface_status,
        crate::engine::itm_dsm::CachedNodeSurfaceStatus::NoSurfaceNeeded
            | crate::engine::itm_dsm::CachedNodeSurfaceStatus::ConfirmedUncovered
            | crate::engine::itm_dsm::CachedNodeSurfaceStatus::Measured(_)
    )
}

/// Records that `node_id` reaches `hex` with `fade_margin_db`: appends to the retained
/// per-node margins (when tracked) and keeps the strongest margin as the cell's owner in `grid`.
pub fn record_reachable_node(
    grid: &mut CoverageGrid,
    margins: &mut Option<BestUnitMargins>,
    hex: (i32, i32),
    node_index: u32,
    node_id: crate::graph::models::NodeId,
    fade_margin_db: f64,
) {
    if let Some(margins) = margins {
        let margin = CoverageNodeMargin {
            node_index,
            fade_margin_db: fade_margin_db as f32,
        };
        match margins.entry(hex) {
            std::collections::hash_map::Entry::Occupied(mut entry) => entry.get_mut().push(margin),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(PendingCoverageMargins::One(margin));
            }
        }
    }

    let entry = grid.entry(hex).or_insert_with(|| (fade_margin_db, node_id));
    if fade_margin_db > entry.0 {
        *entry = (fade_margin_db, node_id);
    }
}

/// Colors Best Unit owners with the built-in palette. Live coverage uses the user's palette;
/// this fixed-palette entry point keeps the coloring tests independent of app state.
#[cfg(test)]
pub fn assign_best_unit_colors(
    node_ids: impl IntoIterator<Item = crate::graph::models::NodeId>,
    grid: &CoverageGrid,
) -> std::collections::HashMap<crate::graph::models::NodeId, Rgba> {
    assign_best_unit_colors_from_palette(node_ids, grid, &BEST_UNIT_PALETTE)
}

/// Colors owners straight from a coverage grid. Live coverage measures the boundary graph once
/// and keeps it; this shorthand exists for tests that start from a grid.
pub fn assign_best_unit_colors_from_palette(
    node_ids: impl IntoIterator<Item = crate::graph::models::NodeId>,
    grid: &CoverageGrid,
    palette: &[Rgba],
) -> std::collections::HashMap<crate::graph::models::NodeId, Rgba> {
    assign_best_unit_colors_from_adjacency(node_ids, &best_unit_adjacency(grid), palette)
}

/// Measures how much visible boundary each pair of Best Unit owners shares.
///
/// `adjacency[a][b]` is the number of hex edges owners `a` and `b` share.
pub fn best_unit_adjacency(grid: &CoverageGrid) -> BestUnitAdjacency {
    let mut adjacency: BestUnitAdjacency = std::collections::HashMap::new();
    for (&(q, r), (_, owner)) in grid {
        for (dq, dr) in FORWARD_HEX_NEIGHBORS {
            let Some((_, neighbor)) = grid.get(&(q + dq, r + dr)) else {
                continue;
            };
            if owner == neighbor {
                continue;
            }
            *adjacency
                .entry(*owner)
                .or_default()
                .entry(*neighbor)
                .or_default() += 1;
            *adjacency
                .entry(*neighbor)
                .or_default()
                .entry(*owner)
                .or_default() += 1;
        }
    }
    adjacency
}

/// Colors Best Unit owners using their visible shared-boundary lengths as conflict weights.
///
/// This is a deterministic weighted DSATUR pass followed by local improvement. Exact minimum
/// graph coloring is exponential; this heuristic prioritizes the owners with the most constrained
/// boundaries and, when every choice has a conflict, sacrifices the shortest shared boundaries.
///
/// Taking the measured boundary graph rather than the coverage grid lets a palette edit re-color
/// finished coverage without recalculating propagation.
pub fn assign_best_unit_colors_from_adjacency(
    node_ids: impl IntoIterator<Item = crate::graph::models::NodeId>,
    adjacency: &BestUnitAdjacency,
    palette: &[Rgba],
) -> std::collections::HashMap<crate::graph::models::NodeId, Rgba> {
    debug_assert!(!palette.is_empty());
    if palette.is_empty() {
        return std::collections::HashMap::new();
    }

    let mut ids: Vec<crate::graph::models::NodeId> = node_ids.into_iter().collect();
    ids.sort();
    ids.dedup();

    let mut assignments: std::collections::HashMap<crate::graph::models::NodeId, usize> =
        std::collections::HashMap::new();
    let mut usage = vec![0usize; palette.len()];

    while assignments.len() < ids.len() {
        // DSATUR chooses the owner touching the greatest number of colors already assigned.
        // Weighted and unweighted degree break ties before the stable node ID.
        let next = *ids
            .iter()
            .filter(|id| !assignments.contains_key(*id))
            .max_by(|a, b| {
                let rank = |id: &crate::graph::models::NodeId| {
                    let neighbors = adjacency.get(id);
                    let saturation = neighbors
                        .into_iter()
                        .flat_map(|entries| entries.keys())
                        .filter_map(|neighbor| assignments.get(neighbor))
                        .copied()
                        .collect::<std::collections::HashSet<_>>()
                        .len();
                    let weighted_degree = neighbors
                        .map(|entries| entries.values().sum())
                        .unwrap_or(0usize);
                    let degree = neighbors.map(|entries| entries.len()).unwrap_or(0);
                    (saturation, weighted_degree, degree)
                };
                rank(a).cmp(&rank(b)).then_with(|| b.cmp(a))
            })
            .expect("an uncolored ID exists while the loop is incomplete");

        let neighbors = adjacency.get(&next);
        let color = (0..palette.len())
            .min_by_key(|&candidate| {
                let conflict_weight = neighbors
                    .into_iter()
                    .flat_map(|entries| entries.iter())
                    .filter_map(|(neighbor, weight)| {
                        (assignments.get(neighbor) == Some(&candidate)).then_some(*weight)
                    })
                    .sum::<usize>();
                (conflict_weight, usage[candidate], candidate)
            })
            .expect("the palette is non-empty");
        assignments.insert(next, color);
        usage[color] += 1;
    }

    // Improve any unavoidable conflicts. Only strictly lower boundary cost is accepted, so this
    // converges and cannot oscillate between equally good assignments.
    loop {
        let mut changed = false;
        for id in &ids {
            let current = assignments[id];
            let conflict_cost = |candidate: usize| {
                adjacency
                    .get(id)
                    .into_iter()
                    .flat_map(|entries| entries.iter())
                    .filter_map(|(neighbor, weight)| {
                        (assignments.get(neighbor) == Some(&candidate)).then_some(*weight)
                    })
                    .sum::<usize>()
            };
            let current_cost = conflict_cost(current);
            let best = (0..palette.len())
                .min_by_key(|&candidate| (conflict_cost(candidate), candidate))
                .expect("the palette is non-empty");
            if conflict_cost(best) < current_cost {
                assignments.insert(*id, best);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    assignments
        .into_iter()
        .map(|(id, color)| (id, palette[color]))
        .collect()
}

/// Called when a run would need more decoded terrain than the cache budget
/// allows, instead of silently thrashing the cache or exhausting memory.
///
/// The run stops without computing anything. A caller that wants to proceed
/// anyway re-submits with [`CoverageRunPolicy::BudgetConfirmed`].
pub type BudgetCallback = Box<dyn FnOnce(&CoverageCacheEstimate, &[ResolvedNodeProfile]) + Send>;
/// Called after available coverage is published, when a disabled terrain dataset could fill
/// remaining gaps. Only reports; it never enables a source itself.
pub type MissingTerrainCallback =
    Box<dyn FnOnce(crate::coverage_terrain::CoverageTerrainNotice, &[ResolvedNodeProfile]) + Send>;

/// One coverage run, owning everything it needs.
///
/// Every field is owned or an `Arc`, so a run borrows nothing from its caller and
/// can be handed to a thread wholesale.
pub struct CoverageRun {
    /// Both directions retain the same immutable context for each ready node.
    pub shared_surface_context: Arc<crate::coverage_queue::SharedSurfaceContexts>,
    /// Resolved transmitters, already filtered to the selection to compute.
    pub nodes: Vec<ResolvedNodeProfile>,
    /// A preview is re-fired while panning, is clamped to `visible_bounds`, and
    /// skips the cache, the phase reporting and the LiDAR plan entirely.
    pub is_preview: bool,
    /// For Unique Coverage: which nodes the question is about.
    pub target_nodes: Option<HashSet<NodeId>>,
    pub policy: CoverageRunPolicy,
    /// The receiver assumed in every cell. Coverage is a statement about a
    /// particular radio standing there, not about the ground alone.
    pub test_node: ResolvedNodeProfile,
    pub mode: CoverageMode,
    pub merge_mode: CoverageMergeMode,
    pub algorithm: CoverageAlgorithm,
    pub frequency_mhz: f64,
    pub snr_threshold: f64,
    pub best_unit_threshold: f64,
    /// Band cut points: good, fair and marginal fade margin in dB.
    pub snr_good: f64,
    pub snr_fair: f64,
    pub snr_marginal: f64,
    pub smooth_coverage_colors: bool,
    pub hex_resolution_m: f64,
    pub range_m: f64,
    pub angular_resolution_deg: f64,
    /// Clamps a preview to what is on screen; ignored for a full run.
    pub visible_bounds: Option<(f64, f64, f64, f64)>,
    pub best_unit_palette: Vec<Rgba>,
    pub land_cover_config: LandCoverConfig,
    pub propagation: PropagationSettings,
    pub ambient_noise: AmbientNoiseConfig,
    pub terrain: Arc<TerrainManager>,
    pub land_cover: Arc<LandCoverManager>,
    pub cache: Arc<Mutex<CoverageCache>>,
    pub gpu: Option<Arc<GpuEngine>>,
    /// Only the ITM shader exists, so other models stay on the CPU path rather
    /// than silently mixing approximations.
    pub use_gpu_acceleration: bool,
    /// Filled with a description of the LiDAR the run needs.
    pub lidar_storage: Arc<Mutex<Option<String>>>,
    /// Shared generation counter. The run stops once this no longer matches
    /// `version`.
    pub cancel_flag: Arc<AtomicU64>,
    pub version: u64,
    /// Whether a height study is driving this run. A study compares two heights,
    /// so it counts a cell as reached at the run's own threshold rather than at
    /// the marginal floor, and it skips the per-node progress badges.
    pub is_height_study: bool,
    /// Receives the decoded-terrain estimate when a height study drives the run
    /// and reports it separately.
    pub study_budget: Option<std::sync::mpsc::Sender<CoverageCacheEstimate>>,
    /// See [`BudgetCallback`].
    pub on_budget_exceeded: Option<BudgetCallback>,
    /// Reports a disabled dataset that may fill remaining gaps, after the
    /// available coverage has been published. Never enables a source itself.
    pub on_missing_terrain: Option<MissingTerrainCallback>,
}

/// Directional grids produced together, then consumed by the existing RX merge path.
/// Only margins are retained: terrain and clutter profiles stay bounded to one node/chunk.
#[derive(Default)]
pub(crate) struct JointCoverageResults {
    state: Mutex<JointCoverageState>,
    changed: std::sync::Condvar,
}

#[derive(Default)]
struct JointCoverageState {
    pending: std::collections::VecDeque<(usize, Vec<f32>)>,
    bytes: usize,
    finished: bool,
    receiver_stopped: bool,
}

impl JointCoverageResults {
    fn publish(&self, position: usize, snrs: Vec<f32>, generation: &CoverageGeneration) {
        const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;
        let bytes = snrs.len() * std::mem::size_of::<f32>();
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        while generation.is_current()
            && !state.receiver_stopped
            && !state.pending.is_empty()
            && state.bytes.saturating_add(bytes) > MAX_PENDING_BYTES
        {
            state = self
                .changed
                .wait_timeout(state, std::time::Duration::from_millis(100))
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
        if generation.is_current() && !state.receiver_stopped {
            state.bytes += bytes;
            state.pending.push_back((position, snrs));
            self.changed.notify_all();
        }
    }

    fn next(&self, generation: &CoverageGeneration) -> Option<(usize, Vec<f32>)> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            if !generation.is_current() {
                return None;
            }
            if let Some((position, snrs)) = state.pending.pop_front() {
                state.bytes -= snrs.len() * std::mem::size_of::<f32>();
                self.changed.notify_all();
                return Some((position, snrs));
            }
            if state.finished {
                return None;
            }
            state = self
                .changed
                .wait_timeout(state, std::time::Duration::from_millis(100))
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
    }
}

struct JointCoverageEndpoint(JointCoveragePass);

impl Drop for JointCoverageEndpoint {
    fn drop(&mut self) {
        let mut state = self
            .0
            .results
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.0.produce {
            state.finished = true;
        } else {
            state.receiver_stopped = true;
        }
        self.0.results.changed.notify_all();
    }
}

#[derive(Clone)]
pub(crate) struct JointCoveragePass {
    pub results: Arc<JointCoverageResults>,
    pub produce: bool,
}

type ReceiverNoiseKey = (usize, u64, u64, usize);

/// Shared across node grids and free-space folding. OnceLock avoids duplicate histograms
/// when parallel cells ask for the same receiver concurrently.
struct CoverageReceiverNoise {
    values:
        Mutex<std::collections::HashMap<ReceiverNoiseKey, Arc<std::sync::OnceLock<Option<f64>>>>>,
    max_entries: usize,
}

impl Default for CoverageReceiverNoise {
    fn default() -> Self {
        Self {
            values: Mutex::default(),
            max_entries: 2 * MAX_HEXES_PER_NODE as usize,
        }
    }
}

impl CoverageReceiverNoise {
    fn prepare_for_node(&self, expected_entries: usize) {
        let mut values = self
            .values
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if values.len().saturating_add(expected_entries) > self.max_entries {
            values.clear();
        }
    }

    fn get_or_evaluate(
        &self,
        location: crate::engine::ambient_noise::ReceiverNoiseLocation<'_>,
        revision: usize,
        evaluate: impl FnOnce() -> Option<f64>,
    ) -> Option<f64> {
        let key = (
            std::ptr::from_ref(location.radio) as usize,
            location.coordinate.0.to_bits(),
            location.coordinate.1.to_bits(),
            revision,
        );
        let value = {
            let mut values = self
                .values
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(value) = values.get(&key) {
                Some(value.clone())
            } else if values.len() < self.max_entries {
                Some(values.entry(key).or_default().clone())
            } else {
                None
            }
        };
        match value {
            Some(value) => *value.get_or_init(evaluate),
            None => evaluate(),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) enum CoverageBackend {
    #[default]
    Cpu,
    CpuFallback(&'static str),
    GpuPreview,
}

impl CoverageBackend {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::CpuFallback(reason) => reason,
            Self::GpuPreview => "GPU approximation",
        }
    }

    pub(crate) fn algorithm(self, configured: CoverageAlgorithm) -> CoverageAlgorithm {
        match self {
            Self::GpuPreview => CoverageAlgorithm::RadialSweep,
            Self::Cpu | Self::CpuFallback(_) => configured,
        }
    }
}

impl CoverageRun {
    pub(crate) fn backend(&self, uses_packet_noise: bool) -> CoverageBackend {
        if !self.is_preview || !self.use_gpu_acceleration {
            return CoverageBackend::Cpu;
        }
        let unsupported_radio = |node: &ResolvedNodeProfile| {
            node.has_elevation_response() || node.antenna_pattern.is_some()
        };
        let reason = if self.mode == CoverageMode::TwoWayCoverage {
            "CPU (Two-way preview)"
        } else if self.gpu.is_none() {
            "CPU (GPU unavailable)"
        } else if !self.propagation.supports_gpu() {
            "CPU (selected propagation model)"
        } else if uses_packet_noise || self.ambient_noise.atmospheric.is_some() {
            "CPU (receiver noise calculation)"
        } else if unsupported_radio(&self.test_node) || self.nodes.iter().any(unsupported_radio) {
            "CPU (antenna pattern)"
        } else {
            return CoverageBackend::GpuPreview;
        };
        CoverageBackend::CpuFallback(reason)
    }
    /// Computes the coverage, publishing batches on `tx` until it finishes.
    ///
    /// Blocks for the whole run, so callers put it on a thread of its own.
    /// Full runs execute in cached-downloads-only mode: new data is fetched by the preparation
    /// queue, never by calculation workers. Previews may fetch on demand.
    pub fn run(mut self, tx: SyncSender<CoverageUpdate>, wake: Wake) {
        // The palette supplies owner hues. Visibility and opacity belong to the cells
        // and their renderer. Use the same source alpha in every direction.
        for color in &mut self.best_unit_palette {
            color.3 = crate::coverage_bands::STANDARD_COVERAGE_ALPHA;
        }
        self.run_direction(tx, wake, None);
    }

    pub(crate) fn run_direction(
        self,
        tx: SyncSender<CoverageUpdate>,
        wake: Wake,
        joint: Option<JointCoveragePass>,
    ) {
        let _endpoint = joint.as_ref().cloned().map(JointCoverageEndpoint);
        if self.is_preview {
            self.run_inner(tx, wake, joint, None);
        } else {
            crate::engine::download_tracker::with_cached_downloads_only(|| {
                self.run_inner(tx, wake, joint, None)
            });
        }
    }

    pub(crate) fn run_packet_delivery(
        self,
        tx: SyncSender<CoverageUpdate>,
        population: &crate::engine::population::PopulationManager,
    ) {
        crate::engine::download_tracker::with_cached_downloads_only(|| {
            self.run_inner(tx, Wake::noop(), None, Some(population))
        });
    }

    /// The whole run on the calling thread. Returns early without a final update when the run
    /// is cancelled or superseded, or when it stops for the budget callback.
    fn run_inner(
        self,
        tx: SyncSender<CoverageUpdate>,
        wake: Wake,
        joint: Option<JointCoveragePass>,
        packet_population: Option<&crate::engine::population::PopulationManager>,
    ) {
        if self.mode == CoverageMode::TwoWayCoverage {
            crate::two_way_coverage::run(self, tx, wake);
            return;
        }
        let backend = self.backend(packet_population.is_some());
        let use_gpu_acceleration = matches!(backend, CoverageBackend::GpuPreview);
        // Destructured into the names the calculation uses so it reads as one
        // piece of arithmetic rather than a long chain of field accesses.
        let Self {
            shared_surface_context,
            nodes,
            is_preview,
            target_nodes,
            policy,
            test_node,
            mode,
            merge_mode,
            algorithm,
            frequency_mhz: freq_mhz,
            snr_threshold,
            best_unit_threshold,
            snr_good,
            snr_fair,
            snr_marginal,
            smooth_coverage_colors,
            hex_resolution_m: global_resolution_m,
            range_m: global_range_m,
            angular_resolution_deg: angular_res,
            visible_bounds,
            best_unit_palette,
            land_cover_config: lcc,
            propagation: propagation_settings,
            ambient_noise: ambient_noise_config,
            terrain: tm,
            land_cover: lcm,
            cache: cache_mgr,
            gpu: gpu_engine,
            use_gpu_acceleration: _,
            lidar_storage: coverage_lidar_storage,
            cancel_flag,
            version,
            is_height_study: is_study,
            study_budget,
            on_budget_exceeded,
            on_missing_terrain,
        } = self;
        let use_effective_noise =
            packet_population.is_some() || ambient_noise_config.atmospheric.is_some();
        let _settings_snapshot =
            crate::engine::propagation::enter_settings_snapshot(propagation_settings.clone());
        let algorithm = backend.algorithm(algorithm);

        let _download_trigger = crate::engine::download_tracker::set_download_trigger(
            crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
        );
        // Multi-node merge modes judge reachability against their own threshold.
        let snr_threshold = if merge_mode == CoverageMergeMode::BestUnit
            || merge_mode == CoverageMergeMode::Redundancy
            || merge_mode == CoverageMergeMode::UniqueCoverage
        {
            best_unit_threshold
        } else {
            snr_threshold
        };
        use rayon::prelude::*;
        use std::collections::HashMap;

        let produce_joint = joint.as_ref().is_some_and(|pass| pass.produce);
        let consume_joint = joint.as_ref().is_some_and(|pass| !pass.produce);

        let start_time = std::time::Instant::now();
        let timing_key = crate::coverage_eta::CoverageTimingKey {
            algorithm,
            model: propagation_settings.model.coverage_model(),
            clutter: lcc.enabled,
            measured_surface: propagation_settings.model
                == crate::engine::propagation::PropagationModel::ItmLongleyRice
                && propagation_settings.itm_dsm.land_cover_blobs,
        };
        let mut timing_units = 0.0;
        let mut solved_new_coverage = false;
        let mut nodes_solved = 0usize;
        // Previews re-run constantly while panning; only full runs are logged.
        let mut perf = (!is_preview).then(|| {
            let mut record = crate::perf_log::TaskRecord::start("coverage");
            record.set("nodes", nodes.len());
            record.set("mode", format!("{mode:?}"));
            record.set("merge", format!("{merge_mode:?}"));
            record.set("algorithm", format!("{algorithm:?}"));
            record.set("model", propagation_settings.model.coverage_model().label());
            record
        });
        let mut timing_elapsed = std::time::Duration::ZERO;
        let generation = CoverageGeneration {
            current: &cancel_flag,
            version,
        };

        if nodes.is_empty() {
            return;
        }

        // Where the run as a whole has got to. A preview never reports
        // steps — it is re-fired constantly while panning, and a dialog
        // flickering through six segments per pan is worse than silence.
        let report_phases = |updates: Vec<PhaseUpdate>| {
            if is_preview {
                return;
            }
            let _ = tx.send(CoverageUpdate {
                hexes: Vec::new(),
                grid_resolution_m: None,
                is_finished: false,
                solved_new_coverage: false,
                is_preview,
                version,
                processed_units: 0,
                total_units: nodes.len(),
                duration_ms: None,
                outcome: None,
                timing: None,
                best_unit_node_colors: None,
                best_unit_adjacency: None,
                free_space_centers: None,
                node_progress: None,
                finished_node: None,
                phases: updates,
            });
        };

        // Flat-earth meters per degree at the first node's latitude. Used only to size the
        // bounding box for the cell-count limit; cell placement uses the hex grid's own projection.
        let center_lat = nodes[0].lat;
        let lon_to_m = 111320.0 * center_lat.to_radians().cos();
        let lat_to_m = 111320.0;

        // Enforce max hexes to prevent OOM
        let mut min_lat = 90.0_f64;
        let mut max_lat = -90.0_f64;
        let mut min_lon = 180.0_f64;
        let mut max_lon = -180.0_f64;
        for n in &nodes {
            let range = n.coverage_range_m.unwrap_or(global_range_m);
            let lat_offset = range / lat_to_m;
            let lon_offset = range / (111320.0 * n.lat.to_radians().cos());
            min_lat = min_lat.min(n.lat - lat_offset);
            max_lat = max_lat.max(n.lat + lat_offset);
            min_lon = min_lon.min(n.lon - lon_offset);
            max_lon = max_lon.max(n.lon + lon_offset);
        }

        if is_preview && let Some((v_min_lon, v_min_lat, v_max_lon, v_max_lat)) = visible_bounds {
            min_lat = min_lat.max(v_min_lat);
            max_lat = max_lat.min(v_max_lat);
            min_lon = min_lon.max(v_min_lon);
            max_lon = max_lon.min(v_max_lon);
        }

        let bb_width_m = (max_lon - min_lon) * lon_to_m;
        let bb_height_m = (max_lat - min_lat) * lat_to_m;
        let bb_area = bb_width_m * bb_height_m;
        let base_max_hexes: f64 = if is_preview { 3000.0 } else { 150_000.0 };
        // Best Unit, Redundancy, and Unique Coverage retain one margin for
        // every node that reaches every cell. Bound that product, not just
        // the visible cells, so a large overlapping selection stays within
        // a predictable memory envelope.
        let max_hexes = if matches!(
            merge_mode,
            CoverageMergeMode::BestUnit
                | CoverageMergeMode::Redundancy
                | CoverageMergeMode::UniqueCoverage
        ) {
            base_max_hexes.min(MAX_RETAINED_COVERAGE_MARGINS / nodes.len().max(1) as f64)
        } else {
            base_max_hexes
        };
        let requested_res_m = global_resolution_m.max(10.0);

        // A node computes and caches on a grid of its own, sized from
        // nothing but its own range and the requested resolution, and the
        // run merges those onto a grid that may be coarser. Keeping the two
        // apart is what makes a cached node grid survive a change of
        // selection: see `node_grid_resolution_m`.
        //
        // A preview is the exception. It is re-fired on every pan, is
        // clamped to the visible bounds, and is meant to cost almost
        // nothing, so it computes straight onto the merged grid and never
        // touches the cache.
        let node_grid_res = |node: &ResolvedNodeProfile| {
            node_grid_resolution_m(
                node.coverage_range_m.unwrap_or(global_range_m),
                requested_res_m,
            )
        };
        let coarsest_node_res = if is_preview {
            0.0
        } else {
            nodes
                .iter()
                .map(|node| node_grid_res(node).meters())
                .fold(0.0, f64::max)
        };
        let mut hex_res_m =
            merged_grid_resolution_m(bb_area, requested_res_m, coarsest_node_res, max_hexes);
        let preview_grid = is_preview.then(|| {
            crate::app::coverage_preview::PreviewGrid::new(
                crate::engine::terrain::RasterBounds {
                    west: min_lon,
                    east: max_lon,
                    south: min_lat,
                    north: max_lat,
                },
                hex_res_m,
                max_hexes as usize,
            )
        });
        if let Some(grid) = &preview_grid {
            hex_res_m = grid.resolution_m;
        }
        let node_res_for = |node: &ResolvedNodeProfile| -> f64 {
            if is_preview {
                hex_res_m
            } else {
                node_grid_res(node).meters()
            }
        };

        let measured_node_surface_enabled = propagation_settings.model
            == crate::engine::propagation::PropagationModel::ItmLongleyRice
            && propagation_settings.itm_dsm.land_cover_blobs;
        let shared_surface_context = shared_surface_context.for_run(&nodes, &propagation_settings);
        let fingerprint_range_for = |node: &ResolvedNodeProfile| {
            node.coverage_range_m
                .unwrap_or(global_range_m)
                .max(propagation_settings.itm_dsm.blob_max_range_m)
                + propagation_settings.itm_dsm.surface_context_m
                + coverage_land_cover_padding(&ambient_noise_config, use_effective_noise)
        };
        let hash_with_fingerprint =
            |node: &ResolvedNodeProfile, surface_revision: u64, data_fingerprint, direction| {
                crate::engine::coverage_cache::CoverageCache::compute_hash(
                    &crate::engine::coverage_cache::CoverageCacheInputs {
                        node,
                        test_node: &test_node,
                        freq_mhz,
                        range_m: node.coverage_range_m.unwrap_or(global_range_m),
                        // The node's own grid, never the merged one. The type
                        // is what enforces that; see `NodeGridResolution`.
                        res_m: node_grid_res(node),
                        angular_res_deg: angular_res,
                        algo: algorithm,
                        mode: direction,
                        lcc: &lcc,
                        data_fingerprint,
                        surface_revision,
                        propagation_model: propagation_settings.model.coverage_model(),
                        p1812_time_percent: propagation_settings.p1812_time_percent,
                        itm_dsm: &propagation_settings.itm_dsm,
                        itm: &propagation_settings.itm,
                        p1812_complete: propagation_settings.p1812_complete.as_ref(),
                        ambient_noise: &ambient_noise_config,
                    },
                )
            };

        let directional_cache_hash_for =
            |node: &ResolvedNodeProfile, surface_revision: u64, direction| {
                // Packet coverage uses population-qualified effective noise.
                // Ordinary coverage cache keys don't capture that input.
                if packet_population.is_some() {
                    return None;
                }
                let fingerprint = crate::engine::coverage_cache::data_fingerprint(
                    &tm,
                    &lcm,
                    node,
                    fingerprint_range_for(node),
                    || cancel_flag.load(std::sync::atomic::Ordering::Relaxed) == version,
                )?;
                Some(hash_with_fingerprint(
                    node,
                    surface_revision,
                    fingerprint,
                    direction,
                ))
            };
        let cache_hash_for = |node: &ResolvedNodeProfile, surface_revision: u64| {
            directional_cache_hash_for(node, surface_revision, mode)
        };

        // Which nodes are already answered, decided before any LiDAR is
        // planned. Planning is expensive even when it downloads nothing —
        // it walks every dataset's EPT hierarchy off disk and stats one
        // file per tile — so a run that needs no surfaces must not pay for
        // it. A categorical-fallback entry must go through preparation when
        // measured surfaces are enabled, so it cannot prevent a LiDAR retry.
        //
        // Empty for a preview, which neither reads nor writes the cache:
        // its cell size follows the visible bounds, so every pan would
        // write an entry under a hash nothing ever asks for again.
        struct PreflightEntry {
            position: usize,
            preflight_fingerprint: Option<[u8; 32]>,
            primary_key: Option<[u8; 32]>,
            secondary_key: Option<[u8; 32]>,
            is_cached: bool,
            surface_fallback: bool,
        }

        if !is_preview
            && !consume_joint
            && measured_node_surface_enabled
            && policy == CoverageRunPolicy::Recompute
        {
            crate::engine::itm_dsm::clear_uncovered_surfaces();
        }

        let node_fingerprints = if packet_population.is_some() {
            vec![None; nodes.len()]
        } else if is_preview || consume_joint {
            Vec::new()
        } else {
            crate::engine::coverage_cache::data_fingerprints(
                &tm,
                &lcm,
                &nodes,
                fingerprint_range_for,
                || cancel_flag.load(std::sync::atomic::Ordering::Relaxed) == version,
            )
        };
        if !generation.is_current() {
            return;
        }
        let cache_reader = (packet_population.is_none()
            && !is_preview
            && !consume_joint
            && policy != CoverageRunPolicy::Recompute)
            .then(|| cache_mgr.lock().ok().map(|mgr| mgr.clone()))
            .flatten();
        if !is_preview && !consume_joint && measured_node_surface_enabled {
            crate::engine::itm_dsm::warm_cached_surface_index();
        }
        let downloads_offline = crate::engine::download_tracker::control_state()
            == crate::engine::download_tracker::DownloadControlState::Offline;
        let preflight_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cached_surface_status = |position, node: &ResolvedNodeProfile| {
            use crate::engine::itm_dsm::CachedNodeSurfaceStatus;
            let site = crate::engine::itm_dsm::Site::new(node);
            if let Some(existing) = shared_surface_context.get(position) {
                let revision = existing.node_revision(&site);
                if revision != 0 {
                    CachedNodeSurfaceStatus::Measured(revision)
                } else if !measured_node_surface_enabled || !existing.node_needs_surface(&site) {
                    CachedNodeSurfaceStatus::NoSurfaceNeeded
                } else {
                    crate::engine::itm_dsm::cached_node_surface_status(
                        &site,
                        &lcm,
                        &propagation_settings,
                        &preflight_cancel,
                    )
                }
            } else if measured_node_surface_enabled {
                crate::engine::itm_dsm::cached_node_surface_status(
                    &site,
                    &lcm,
                    &propagation_settings,
                    &preflight_cancel,
                )
            } else {
                CachedNodeSurfaceStatus::NoSurfaceNeeded
            }
        };
        let preflight: Vec<PreflightEntry> = if consume_joint || is_preview {
            Vec::new()
        } else {
            nodes
                .par_iter()
                .zip(node_fingerprints.par_iter())
                .enumerate()
                .map(|(position, (node, &fingerprint))| {
                    if !generation.is_current() {
                        preflight_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                        return PreflightEntry {
                            position,
                            preflight_fingerprint: fingerprint,
                            primary_key: None,
                            secondary_key: None,
                            is_cached: false,
                            surface_fallback: false,
                        };
                    }
                    if policy == CoverageRunPolicy::Recompute {
                        return PreflightEntry {
                            position,
                            preflight_fingerprint: fingerprint,
                            primary_key: None,
                            secondary_key: None,
                            is_cached: false,
                            surface_fallback: false,
                        };
                    }
                    let surface_status = cached_surface_status(position, node);
                    let surface_revision = surface_status.revision();
                    let primary_key = fingerprint
                        .map(|fp| hash_with_fingerprint(node, surface_revision, fp, mode));
                    let secondary_key = if produce_joint {
                        fingerprint.map(|fp| {
                            hash_with_fingerprint(
                                node,
                                surface_revision,
                                fp,
                                CoverageMode::RxCoverage,
                            )
                        })
                    } else {
                        None
                    };
                    let primary_cells =
                        primary_key.and_then(|key| cache_reader.as_ref()?.probe_cache_header(key));
                    let mut is_usable = coverage_preflight_entry_is_usable(
                        primary_cells.is_some(),
                        measured_node_surface_enabled,
                        surface_status,
                        downloads_offline,
                    );
                    if is_usable && produce_joint {
                        let secondary_cells = secondary_key
                            .and_then(|key| cache_reader.as_ref()?.probe_cache_header(key));
                        is_usable = primary_cells.zip(secondary_cells).is_some_and(
                            |(primary_len, secondary_len)| primary_len == secondary_len,
                        );
                    }
                    PreflightEntry {
                        position,
                        preflight_fingerprint: fingerprint,
                        primary_key,
                        secondary_key,
                        is_cached: is_usable,
                        surface_fallback: measured_node_surface_enabled
                            && surface_status.is_fallback_without_surface(),
                    }
                })
                .collect()
        };
        if !generation.is_current() {
            return;
        }

        let mut cached_entries = Vec::new();
        let mut miss_positions = Vec::new();
        for entry in preflight {
            if entry.is_cached {
                cached_entries.push(entry);
            } else {
                miss_positions.push(entry.position);
            }
        }

        // A disk hit needs no decoded terrain. Estimate only actual misses,
        // after preflight header validation, and return the warning to the UI.
        if !is_preview && policy == CoverageRunPolicy::Normal && !miss_positions.is_empty() {
            let discs: Vec<_> = miss_positions
                .iter()
                .map(|&position| {
                    let node = &nodes[position];
                    (
                        node.lat,
                        node.lon,
                        node.coverage_range_m.unwrap_or(global_range_m),
                    )
                })
                .collect();
            let estimate = tm.coverage_cache_estimate(&discs);
            if estimate.exceeds_budget() {
                if let Some(study_budget) = &study_budget {
                    let _ = study_budget.send(estimate);
                    wake.notify();
                }
                if let Some(report) = on_budget_exceeded {
                    report(&estimate, &nodes);
                    wake.notify();
                }
                return;
            }
        }

        // Do not badge coverage-cache hits as waiting. Emit queued states for
        // misses before folding cached hits or starting background preparation.
        if !is_preview {
            for &position in &miss_positions {
                let node = &nodes[position];
                let _ = tx.send(CoverageUpdate {
                    hexes: Vec::new(),
                    grid_resolution_m: None,
                    is_finished: false,
                    solved_new_coverage: false,
                    is_preview,
                    version,
                    processed_units: 0,
                    total_units: nodes.len(),
                    duration_ms: None,
                    outcome: None,
                    timing: None,
                    best_unit_node_colors: None,
                    best_unit_adjacency: None,
                    free_space_centers: None,
                    node_progress: Some((node.id, crate::node_work::NodeWorkStage::Queued, 0.0)),
                    finished_node: None,
                    phases: Vec::new(),
                });
            }
        }

        // The merged grid the run draws. Per-node grids use their own
        // resolution and are converted through `site_finder` directly.
        let latlon_to_hex = |lat: f64, lon: f64| -> (i32, i32) {
            crate::engine::site_finder::latlon_to_hex_global(lat, lon, hex_res_m)
        };

        let hex_to_latlon = |q: i32, r: i32| -> (f64, f64) {
            crate::engine::site_finder::hex_to_latlon_global(q, r, hex_res_m)
        };

        // Colour is calculated once on this worker and baked into each cell.
        // Population classification still uses the same discrete cut points.
        let color_scale = crate::coverage_bands::CoverageColorScale {
            good: snr_good,
            fair: snr_fair,
            marginal: snr_marginal,
            smooth: smooth_coverage_colors,
        };
        use crate::coverage_bands::STANDARD_COVERAGE_ALPHA;
        let snr_color_rgba = |snr_db: f64| color_scale.color_rgba(snr_db, STANDARD_COVERAGE_ALPHA);

        // Global grid map: (q, r) -> (max_snr, best_node_id)
        let mut global_grid: CoverageGrid = HashMap::new();
        let node_positions: HashMap<_, _> = nodes
            .iter()
            .enumerate()
            .map(|(position, node)| (node.id, position))
            .collect();
        let mut unavailable_cells = std::collections::HashSet::new();
        let mut unavailable_paths = 0;
        let mut surface_fallback_radios = 0;
        let mut best_unit_margins = (merge_mode == CoverageMergeMode::BestUnit
            || merge_mode == CoverageMergeMode::Redundancy
            || merge_mode == CoverageMergeMode::UniqueCoverage)
            .then(HashMap::new);

        // Cells the nodes would reach with nothing in the way. Deduplicated
        // across nodes so overlapping footprints do not count anyone twice,
        // exactly as `global_grid` does for the real result.
        let mut free_space_hexes: std::collections::HashSet<(i32, i32)> =
            std::collections::HashSet::new();

        let mut completed_nodes = 0usize;
        let receiver_noise = CoverageReceiverNoise::default();
        let evaluate_noise_at =
            |location: crate::engine::ambient_noise::ReceiverNoiseLocation<'_>| {
                crate::engine::ambient_noise::calculate_for_receiver(
                    location,
                    freq_mhz,
                    &lcm,
                    packet_population,
                    &ambient_noise_config,
                    Some(&cancel_flag),
                    version,
                )
                .complete_noise_floor_dbm()
            };
        let noise_at = |location: crate::engine::ambient_noise::ReceiverNoiseLocation<'_>| {
            receiver_noise.get_or_evaluate(location, lcm.data_revision(), || {
                evaluate_noise_at(location)
            })
        };

        let fold_params = FoldGridParams {
            test_node: &test_node,
            mode,
            freq_mhz,
            global_range_m,
            hex_res_m,
            snr_marginal,
            snr_threshold,
            is_study,
            atmospheric_noise: use_effective_noise,
            noise_at: &noise_at,
            is_current: &|| generation.is_current(),
        };

        let mut actual_cached_hits = 0usize;
        let mut failed_cache_positions = HashSet::new();
        if !cached_entries.is_empty()
            && let Some(cache_reader) = &cache_reader
        {
            let mut last_progress_report = std::time::Instant::now();
            let mut last_reported_completed = 0usize;
            for batch in cached_entries.chunks(CACHED_NODE_BATCH_SIZE) {
                if !generation.is_current() {
                    return;
                }
                if fold_params.atmospheric_noise {
                    let expected_per_node = if coarsest_node_res <= hex_res_m + f64::EPSILON {
                        MAX_HEXES_PER_NODE as usize
                    } else {
                        max_hexes as usize
                    };
                    receiver_noise.prepare_for_node(expected_per_node.saturating_add(1));
                }
                let batch_nodes: Vec<ResolvedNodeProfile> = batch
                    .iter()
                    .map(|entry| nodes[entry.position].clone())
                    .collect();
                let folded_batch = batch
                    .par_iter()
                    .map(|entry| -> Option<FoldedNode> {
                        if !generation.is_current() {
                            return None;
                        }
                        let node = &nodes[entry.position];
                        let node_res_m = node_res_for(node);
                        let range_m = node.coverage_range_m.unwrap_or(global_range_m);
                        let primary_key = entry.primary_key?;
                        let snrs = cache_reader.read_cache(primary_key)?;
                        let secondary_snrs = if produce_joint {
                            let sec_key = entry.secondary_key?;
                            let sec = cache_reader.read_cache(sec_key)?;
                            if sec.len() != snrs.len() {
                                return None;
                            }
                            Some(sec)
                        } else {
                            None
                        };
                        let node_grid = NodeHexGrid::build_full(
                            node.lat,
                            node.lon,
                            range_m,
                            node_res_m,
                            || generation.is_current(),
                        )?;
                        if snrs.len() != node_grid.cells.len() {
                            return None;
                        }
                        fold_node_grid(
                            entry.position,
                            node,
                            node_res_m,
                            &node_grid,
                            &snrs,
                            secondary_snrs,
                            &fold_params,
                        )
                    })
                    .collect::<Vec<_>>();
                // Recheck terrain and land cover after reading cached cells.
                // The LiDAR surface identity was selected during preflight, before
                // any misses in the same run can prepare overlapping surfaces.
                let live_fingerprints = crate::engine::coverage_cache::data_fingerprints(
                    &tm,
                    &lcm,
                    &batch_nodes,
                    fingerprint_range_for,
                    || generation.is_current(),
                );
                if !generation.is_current() {
                    return;
                }
                for ((entry, folded), live_fp) in
                    batch.iter().zip(folded_batch).zip(live_fingerprints)
                {
                    let fp_matches = entry.preflight_fingerprint.is_some()
                        && live_fp == entry.preflight_fingerprint;
                    if fp_matches && let Some(folded) = folded {
                        let node_id = nodes[folded.position].id;
                        let node_index = u32::try_from(folded.position).unwrap_or(u32::MAX);
                        for hex in folded.free_space_hexes {
                            free_space_hexes.insert(hex);
                        }
                        for hex in folded.unavailable_candidates {
                            if free_space_hexes.contains(&hex) {
                                unavailable_cells.insert(hex);
                                unavailable_paths += 1;
                            }
                        }
                        for (hex, snr) in folded.reachable {
                            if let Some(owner) = global_grid.get_mut(&hex) {
                                *owner = preferred_coverage_owner(
                                    *owner,
                                    (snr as f64, node_id),
                                    &node_positions,
                                );
                            }
                            record_reachable_node(
                                &mut global_grid,
                                &mut best_unit_margins,
                                hex,
                                node_index,
                                node_id,
                                snr as f64,
                            );
                        }
                        if let (Some(pass), Some(secondary)) = (&joint, folded.secondary_snrs) {
                            pass.results
                                .publish(folded.position, secondary, &generation);
                        }
                        if entry.surface_fallback {
                            surface_fallback_radios += 1;
                        }
                        completed_nodes += 1;
                        actual_cached_hits += 1;
                    } else {
                        failed_cache_positions.insert(entry.position);
                        miss_positions.push(entry.position);
                    }
                }
                if completed_nodes > last_reported_completed
                    && last_progress_report.elapsed() >= CACHED_PROGRESS_INTERVAL
                {
                    let _ = tx.send(CoverageUpdate {
                        hexes: Vec::new(),
                        grid_resolution_m: None,
                        is_finished: false,
                        solved_new_coverage: false,
                        is_preview,
                        version,
                        processed_units: completed_nodes,
                        total_units: nodes.len(),
                        duration_ms: None,
                        outcome: None,
                        timing: None,
                        best_unit_node_colors: None,
                        best_unit_adjacency: None,
                        free_space_centers: None,
                        node_progress: None,
                        finished_node: None,
                        phases: Vec::new(),
                    });
                    wake.notify();
                    last_reported_completed = completed_nodes;
                    last_progress_report = std::time::Instant::now();
                }
            }
            if completed_nodes > last_reported_completed {
                let _ = tx.send(CoverageUpdate {
                    hexes: Vec::new(),
                    grid_resolution_m: None,
                    is_finished: false,
                    solved_new_coverage: false,
                    is_preview,
                    version,
                    processed_units: completed_nodes,
                    total_units: nodes.len(),
                    duration_ms: None,
                    outcome: None,
                    timing: None,
                    best_unit_node_colors: None,
                    best_unit_adjacency: None,
                    free_space_centers: None,
                    node_progress: None,
                    finished_node: None,
                    phases: Vec::new(),
                });
                wake.notify();
            }
        }

        if !failed_cache_positions.is_empty() {
            miss_positions.sort_unstable();
            if !is_preview && policy == CoverageRunPolicy::Normal {
                let discs: Vec<_> = miss_positions
                    .iter()
                    .map(|&position| {
                        let node = &nodes[position];
                        (
                            node.lat,
                            node.lon,
                            node.coverage_range_m.unwrap_or(global_range_m),
                        )
                    })
                    .collect();
                let estimate = tm.coverage_cache_estimate(&discs);
                if estimate.exceeds_budget() {
                    if let Some(study_budget) = &study_budget {
                        let _ = study_budget.send(estimate);
                        wake.notify();
                    }
                    if let Some(report) = on_budget_exceeded {
                        report(&estimate, &nodes);
                        wake.notify();
                    }
                    return;
                }
            }
            if !is_preview {
                for &position in &miss_positions {
                    if failed_cache_positions.contains(&position) {
                        let node = &nodes[position];
                        let _ = tx.send(CoverageUpdate {
                            hexes: Vec::new(),
                            grid_resolution_m: None,
                            is_finished: false,
                            solved_new_coverage: false,
                            is_preview,
                            version,
                            processed_units: completed_nodes,
                            total_units: nodes.len(),
                            duration_ms: None,
                            outcome: None,
                            timing: None,
                            best_unit_node_colors: None,
                            best_unit_adjacency: None,
                            free_space_centers: None,
                            node_progress: Some((
                                node.id,
                                crate::node_work::NodeWorkStage::Queued,
                                0.0,
                            )),
                            finished_node: None,
                            phases: Vec::new(),
                        });
                    }
                }
            }
        }

        if let Some(perf) = &mut perf {
            perf.set("nodes_from_cache", actual_cached_hits);
        }

        let all_cached = !is_preview && !consume_joint && miss_positions.is_empty();
        if all_cached {
            report_phases(vec![
                PhaseUpdate::skipped(CalcPhase::FetchingTerrain),
                PhaseUpdate::skipped(CalcPhase::PlanningSurfaces),
                PhaseUpdate::skipped(CalcPhase::FetchingLidar),
                PhaseUpdate::skipped(CalcPhase::BuildingSurfaces),
                PhaseUpdate::skipped(CalcPhase::SamplingTerrain),
                PhaseUpdate::skipped(CalcPhase::SolvingCoverage),
            ]);
        }

        let miss_nodes: Vec<ResolvedNodeProfile> = if !is_preview && !consume_joint {
            miss_positions
                .iter()
                .map(|&position| nodes[position].clone())
                .collect()
        } else {
            Vec::new()
        };

        // Downloads cover each missing node's known footprint and run
        // independently of the CPU pool. Cache hits have already folded.
        let preparation =
            (!is_preview && !consume_joint && !miss_positions.is_empty()).then(|| {
                if !measured_node_surface_enabled {
                    report_phases(vec![PhaseUpdate::skipped(CalcPhase::BuildingSurfaces)]);
                }
                crate::coverage_queue::CoveragePreparation::start(
                    crate::coverage_queue::PreparationInputs {
                        nodes: miss_nodes,
                        cached: vec![false; miss_positions.len()],
                        range_m: global_range_m,
                        land_cover_needed: lcc.enabled
                            || measured_node_surface_enabled
                            || use_effective_noise,
                        land_cover_padding_m: coverage_land_cover_padding(
                            &ambient_noise_config,
                            use_effective_noise,
                        ),
                        measured_surface: measured_node_surface_enabled,
                        shared_surfaces: Arc::new(Default::default()),
                        propagation: propagation_settings.clone(),
                        terrain: tm.clone(),
                        land_cover: lcm.clone(),
                        lidar_storage: coverage_lidar_storage.clone(),
                        cancel_flag: cancel_flag.clone(),
                        version,
                    },
                    tx.clone(),
                    wake.clone(),
                )
            });

        // Completion belongs to the missing node's identity, not its position
        // in the work queue. A ready node can overtake one that is downloading.
        let miss_total = miss_positions.len();
        let node_steps = std::cell::RefCell::new(vec![0usize; miss_total]);
        let node_step_counts =
            |miss_slot: usize, stage: crate::node_work::NodeWorkStage| -> Vec<PhaseUpdate> {
                use crate::node_work::NodeWorkStage;
                let total = miss_total;
                if total == 0 {
                    return Vec::new();
                }
                // How many steps this node itself is through. A node still
                // queued is through none of them.
                let cleared = match stage {
                    NodeWorkStage::Queued
                    | NodeWorkStage::CheckingLocalData
                    | NodeWorkStage::WaitingForData => 0,
                    NodeWorkStage::FetchingLidar => 0,
                    NodeWorkStage::Surface => 0,
                    NodeWorkStage::Fetching | NodeWorkStage::PreparingProfiles => 1,
                    NodeWorkStage::Solving => 2,
                };
                let mut steps = node_steps.borrow_mut();
                steps[miss_slot] = steps[miss_slot].max(cleared);
                [
                    CalcPhase::BuildingSurfaces,
                    CalcPhase::SamplingTerrain,
                    CalcPhase::SolvingCoverage,
                ]
                .into_iter()
                .enumerate()
                .take(cleared + 1)
                .filter(|&(step, _)| step != 0 || measured_node_surface_enabled)
                .map(|(step, phase)| {
                    PhaseUpdate::counted(
                        phase,
                        steps.iter().filter(|&&done| done > step).count(),
                        total,
                    )
                })
                .collect()
            };

        let report_stage = |node_id: crate::graph::models::NodeId,
                            miss_slot: usize,
                            stage: crate::node_work::NodeWorkStage,
                            fraction: f32| {
            let _ = tx.send(CoverageUpdate {
                hexes: Vec::new(),
                grid_resolution_m: None,
                is_finished: false,
                solved_new_coverage: false,
                is_preview,
                version,
                processed_units: 0,
                total_units: nodes.len(),
                duration_ms: None,
                outcome: None,
                timing: None,
                best_unit_node_colors: None,
                best_unit_adjacency: None,
                free_space_centers: None,
                node_progress: Some((node_id, stage, fraction)),
                finished_node: None,
                phases: if is_preview || consume_joint {
                    Vec::new()
                } else {
                    node_step_counts(miss_slot, stage)
                },
            });
        };

        let mut preview_positions = if is_preview { 0..nodes.len() } else { 0..0 };
        loop {
            let mut handed_off_snrs = None;
            let ready = if consume_joint {
                joint
                    .as_ref()
                    .and_then(|pass| pass.results.next(&generation))
                    .map(|(position, snrs)| {
                        handed_off_snrs = Some(snrs);
                        (None, position, shared_surface_context.get(position))
                    })
            } else {
                match &preparation {
                    Some(preparation) => preparation.next_ready().map(|ready| {
                        (
                            Some(ready.position),
                            miss_positions[ready.position],
                            Some(ready.context),
                        )
                    }),
                    None => preview_positions
                        .next()
                        .map(|position| (None, position, None)),
                }
            };
            let Some((miss_slot, node_position, surface_context)) = ready else {
                break;
            };
            let n = &nodes[node_position];
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                return;
            }
            let _download_context = crate::engine::download_tracker::set_download_context(
                crate::engine::download_tracker::DownloadContext::node_coverage(n),
            );
            let node_index = u32::try_from(node_position).unwrap_or(u32::MAX);

            // Everything from here to the cache write below works on this
            // node's own grid, whose size depends on this node alone.
            let node_res_m = node_res_for(n);
            let range_m = n.coverage_range_m.unwrap_or(global_range_m);

            let mut cached_snrs = None;
            let current_surface = if is_preview {
                0
            } else {
                surface_context
                    .as_ref()
                    .map(|context| context.node_revision(&crate::engine::itm_dsm::Site::new(n)))
                    .unwrap_or(0)
            };
            if !is_preview
                && !consume_joint
                && measured_node_surface_enabled
                && current_surface == 0
                && surface_context
                    .as_ref()
                    .is_none_or(|ctx| ctx.node_needs_surface(&crate::engine::itm_dsm::Site::new(n)))
            {
                surface_fallback_radios += 1;
            }
            if !is_preview
                && !consume_joint
                && policy != CoverageRunPolicy::Recompute
                && !failed_cache_positions.contains(&node_position)
                && let Some(hash) = cache_hash_for(n, current_surface)
                && let Some(cache_reader) = &cache_reader
            {
                cached_snrs = cache_reader.read_cache_if_current(hash, || {
                    cache_hash_for(n, current_surface) == Some(hash)
                });
            }

            let mut preview_cells = Vec::new();
            let node_grid = if let Some(grid) = &preview_grid {
                // Sampling and assembly share this bounded visible grid.
                for &(q, r, lat, lon) in &grid.cells {
                    if !generation.is_current() {
                        return;
                    }
                    if crate::engine::terrain::haversine_distance_m(n.lat, n.lon, lat, lon)
                        <= range_m
                    {
                        preview_cells.push((q, r, lat, lon));
                    }
                }
                if preview_cells.is_empty() {
                    continue;
                }
                None
            } else {
                let Some(grid) = NodeHexGrid::build_full(n.lat, n.lon, range_m, node_res_m, || {
                    generation.is_current()
                }) else {
                    return;
                };
                Some(grid)
            };
            let valid_hexes: &[(i32, i32, f64, f64)] = match &node_grid {
                Some(grid) => &grid.cells,
                None => &preview_cells,
            };

            let mut node_timing = None;
            // Keep overlap reuse when it fits, and make room for this node before any
            // profiles run so its solved hexes survive through free-space folding.
            let expected_noise_entries = if (node_res_m - hex_res_m).abs() <= f64::EPSILON {
                valid_hexes.len()
            } else {
                max_hexes as usize
            };
            receiver_noise.prepare_for_node(expected_noise_entries.saturating_add(1));
            if consume_joint {
                cached_snrs = handed_off_snrs;
                if cached_snrs
                    .as_ref()
                    .is_none_or(|values| values.len() != valid_hexes.len())
                {
                    return;
                }
            }
            let mut cached_secondary = None;
            if produce_joint
                && cached_snrs
                    .as_ref()
                    .is_some_and(|values| values.len() == valid_hexes.len())
            {
                cached_secondary =
                    directional_cache_hash_for(n, current_surface, CoverageMode::RxCoverage)
                        .and_then(|hash| {
                            cache_reader.as_ref()?.read_cache_if_current(hash, || {
                                directional_cache_hash_for(
                                    n,
                                    current_surface,
                                    CoverageMode::RxCoverage,
                                ) == Some(hash)
                            })
                        });
                if cached_secondary
                    .as_ref()
                    .is_none_or(|values| values.len() != valid_hexes.len())
                {
                    cached_snrs = None;
                }
            }
            let snrs = if let Some(snrs) =
                cached_snrs.filter(|snrs| snrs.len() == valid_hexes.len())
            {
                if !consume_joint {
                    actual_cached_hits += 1;
                    if let Some(perf) = &mut perf {
                        perf.set("nodes_from_cache", actual_cached_hits);
                    }
                }
                if let (Some(pass), Some(secondary)) = (&joint, cached_secondary) {
                    pass.results.publish(node_position, secondary, &generation);
                }
                snrs
            } else {
                let mut attempt = 0;
                let miss_slot_index = miss_slot.unwrap_or(0);
                loop {
                    if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                        return;
                    }
                    let mut computed_snrs = vec![f32::NEG_INFINITY; valid_hexes.len()];
                    let mut secondary_snrs =
                        produce_joint.then(|| vec![f32::NEG_INFINITY; valid_hexes.len()]);
                    // One bounded blob is shared by every ray/profile emitted
                    // from this node. No PDAL or catalog work occurs inside the
                    // parallel loops below.
                    report_stage(
                        n.id,
                        miss_slot_index,
                        crate::node_work::NodeWorkStage::Surface,
                        0.0,
                    );
                    let site = crate::engine::itm_dsm::Site::new(n);
                    let node_dsm_overlays = surface_context
                        .as_ref()
                        .map(|context| context.overlays_for_node(&site))
                        .unwrap_or_default();
                    let initial_surface_revision = if is_preview {
                        0
                    } else {
                        surface_context
                            .as_ref()
                            .map(|context| context.node_revision(&site))
                            .unwrap_or(0)
                    };
                    let initial_hash = if is_preview {
                        None
                    } else {
                        cache_hash_for(n, initial_surface_revision)
                    };
                    let initial_secondary_hash = if produce_joint && !is_preview {
                        directional_cache_hash_for(
                            n,
                            initial_surface_revision,
                            CoverageMode::RxCoverage,
                        )
                    } else {
                        None
                    };
                    let (src, dst) = match mode {
                        CoverageMode::TxCoverage => (n, &test_node),
                        CoverageMode::RxCoverage => (&test_node, n),
                        CoverageMode::TwoWayCoverage => unreachable!("handled by two-way runner"),
                    };
                    // Every profile runs from the node outward to the sampled
                    // point, whichever direction the link is evaluated in. The
                    // terminals are kept as profiles rather than bare heights
                    // because a surface-referenced antenna cannot be reduced to
                    // one number until the clutter at its end is known.
                    let (near, far) = match mode {
                        CoverageMode::TxCoverage => (src, dst),
                        CoverageMode::RxCoverage => (dst, src),
                        CoverageMode::TwoWayCoverage => unreachable!("handled by two-way runner"),
                    };
                    let eirp = src.eirp();
                    let rx_sens = dst.rx_sensitivity_dbm;
                    let ant_gain = dst.antenna_gain_dbi;
                    let sys_loss = dst.system_loss_db;
                    let center_lat = n.lat;
                    let center_lon = n.lon;
                    let evaluate_receiver =
                        |location: crate::engine::ambient_noise::ReceiverNoiseLocation<'_>| {
                            let evaluate = || {
                                // Radial rings and finer native grids are not output hexes.
                                // Retain the output-grid values reused during folding instead.
                                if (algorithm == CoverageAlgorithm::RadialSweep
                                    || (node_res_m - hex_res_m).abs() > f64::EPSILON)
                                    && std::ptr::eq(location.radio, &test_node)
                                {
                                    evaluate_noise_at(location)
                                } else {
                                    noise_at(location)
                                }
                            };
                            if is_preview {
                                evaluate()
                            } else {
                                crate::engine::download_tracker::with_cached_downloads_only(
                                    evaluate,
                                )
                            }
                            .unwrap_or(f64::NAN)
                        };
                    let fixed_receiver_reference =
                        (use_effective_noise && mode == CoverageMode::RxCoverage).then(|| {
                            evaluate_receiver(coverage_receiver_location(
                                mode,
                                n,
                                &test_node,
                                (center_lat, center_lon),
                            ))
                        });
                    let receiver_reference_at = |lat, lon| {
                        fixed_receiver_reference.unwrap_or_else(|| {
                            coverage_receiver_reference(
                                coverage_receiver_location(mode, n, &test_node, (lat, lon)),
                                use_effective_noise,
                                evaluate_receiver,
                            )
                        })
                    };
                    let secondary_reference = produce_joint.then(|| {
                        coverage_receiver_reference(
                            coverage_receiver_location(
                                CoverageMode::RxCoverage,
                                n,
                                &test_node,
                                (center_lat, center_lon),
                            ),
                            use_effective_noise,
                            evaluate_receiver,
                        )
                    });
                    let terrain_revision = tm.terrain_data_version();
                    let terrain_downloads =
                        crate::engine::terrain::fetcher::download_attempt_generation();
                    let clutter_revision = lcm.data_revision();
                    let clutter_downloads = lcm
                        .download_attempts
                        .load(std::sync::atomic::Ordering::Relaxed);
                    let solve_started = std::time::Instant::now();
                    let download_policy = preparation.as_ref().map_or_else(
                        crate::engine::download_tracker::current_download_policy,
                        |queue| {
                            crate::engine::download_tracker::with_download_generation(
                                queue.download_generation(),
                                crate::engine::download_tracker::current_download_policy,
                            )
                        },
                    );

                    // Land-cover classes and the composed clutter heights along one
                    // profile from `from` to `to`, shared by both solvers. An empty
                    // profile reads nothing.
                    let class_and_clutter = |from: (f64, f64), to: (f64, f64), len: usize| {
                        let mut classes = vec![0; len];
                        let mut clutter = vec![0.0; len];
                        if lcc.enabled && len > 0 {
                            let read_classes = || {
                                if is_preview {
                                    lcm.generate_class_profile(
                                        from.0,
                                        from.1,
                                        to.0,
                                        to.1,
                                        len,
                                        Some(&cancel_flag),
                                        version,
                                    )
                                } else {
                                    lcm.generate_class_profile_cached_worker(
                                        from.0,
                                        from.1,
                                        to.0,
                                        to.1,
                                        len,
                                        Some(&cancel_flag),
                                        version,
                                    )
                                }
                            };
                            classes = match &preparation {
                                Some(queue) => {
                                    crate::engine::download_tracker::with_download_generation(
                                        queue.download_generation(),
                                        read_classes,
                                    )
                                }
                                None => read_classes(),
                            };
                            clutter = classes.iter().map(|&c| lcc.clutter_height(c)).collect();
                        }
                        clutter = crate::engine::itm_dsm::compose_clutter_profile_with_policy(
                            &clutter,
                            &classes,
                            from,
                            to,
                            &node_dsm_overlays,
                            propagation_settings.itm_dsm.ground_policy,
                        );
                        (classes, clutter)
                    };

                    // Path loss over one profile from the node outward, shared by both CPU
                    // solvers: the configured model once the path has three or more samples,
                    // free space before that. Each solver passes its own sample spacing and
                    // endpoints, so its arithmetic is unchanged.
                    let terrain_path_loss =
                        |profile: &[f64],
                         clutter: &[f64],
                         classes: &[u8],
                         step_m: f64,
                         dist_m: f64,
                         endpoints: [(f64, f64); 2],
                         direction: CoverageMode| {
                            if profile.len() > 2 {
                                let tx_clut = clutter.first().copied().unwrap_or(0.0);
                                let rx_clut = clutter.last().copied().unwrap_or(0.0);
                                crate::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
                                &propagation_settings,
                                freq_mhz,
                                near.height_agl_over(tx_clut),
                                far.height_agl_over(rx_clut),
                                step_m,
                                profile,
                                crate::engine::propagation::TerminalContext {
                                    receiver_at_start: direction == CoverageMode::RxCoverage,
                                    endpoints: Some(endpoints),
                                    clutter_profile: if propagation_settings.model == crate::engine::propagation::PropagationModel::ItuRP1812Complete && lcc.enabled && classes.contains(&0) { None } else { Some(clutter) },
                                    tx_height_agl_m: near.height_agl_over(tx_clut),
                                    rx_height_agl_m: far.height_agl_over(rx_clut),
                                    tx_clutter_m: tx_clut,
                                    rx_clutter_m: rx_clut,
                                },
                            )
                            .path_loss_db
                            } else {
                                20.0 * (dist_m.max(1.0) / 1000.0).log10()
                                    + 20.0 * freq_mhz.log10()
                                    + 32.44
                            }
                        };
                    // The terminal-aware dispatcher reads receiver_at_start only for Complete
                    // P.1812. Other models receive identical node-outward heights and slices in
                    // both directional runs, so their existing directional losses are equal.
                    let direction_changes_path_loss = propagation_settings.model
                        == crate::engine::propagation::PropagationModel::ItuRP1812Complete;

                    // Extra loss from the legacy clutter penalty over samples `0..=end`, added on
                    // top of `path_loss`; 0 when land cover or that penalty is off, or the
                    // profile does not reach `end`. Shared by all three solvers (vertex grid, GPU
                    // and CPU radial).
                    let legacy_clutter_penalty =
                        |path_loss: f64,
                         profile: &[f64],
                         clutter: &[f64],
                         classes: &[u8],
                         end: usize,
                         step_m: f64,
                         canopy: Option<&[f64]>| {
                            if !(lcc.enabled && propagation_settings.uses_legacy_clutter_penalty())
                            {
                                return 0.0;
                            }
                            let (Some(profile), Some(clutter), Some(classes)) = (
                                profile.get(..=end),
                                clutter.get(..=end),
                                classes.get(..=end),
                            ) else {
                                return 0.0;
                            };
                            if let Some(canopy) = canopy {
                                crate::engine::itm_dsm::clutter_excess_db_with_canopy(
                                    &propagation_settings,
                                    path_loss,
                                    profile,
                                    clutter,
                                    &canopy[..=end],
                                    classes,
                                    crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
                                    near.height_agl_over(clutter[0]),
                                    far.height_agl_over(clutter[end]),
                                    step_m,
                                    freq_mhz,
                                    &lcc,
                                )
                            } else {
                                // Preserve the wrapper's lazy canopy allocation for isolated
                                // vertex profiles; radial prefixes supply one reusable canopy.
                                crate::engine::itm_dsm::clutter_excess_db_with_settings(
                                    &propagation_settings,
                                    path_loss,
                                    profile,
                                    clutter,
                                    classes,
                                    crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
                                    near.height_agl_over(clutter[0]),
                                    far.height_agl_over(clutter[end]),
                                    step_m,
                                    freq_mhz,
                                    &lcc,
                                )
                            }
                        };

                    if algorithm == CoverageAlgorithm::VertexGrid {
                        // Roughly 20 chunks (one for a preview) bound the profile data held at
                        // once and give the badge a meaningful fraction to report.
                        let chunk_size = if is_preview {
                            valid_hexes.len().max(1)
                        } else {
                            (valid_hexes.len() / 20).max(1)
                        };
                        let mut offset = 0;
                        for chunk in valid_hexes.chunks(chunk_size) {
                            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                                return;
                            }

                            report_stage(
                                n.id,
                                miss_slot_index,
                                crate::node_work::NodeWorkStage::PreparingProfiles,
                                offset as f32 / valid_hexes.len().max(1) as f32,
                            );

                            let profiles_data: Vec<_> = chunk.par_iter().enumerate().filter_map(|(idx, &(_q, _r, lat, lon))| {
                            crate::engine::download_tracker::with_download_policy(download_policy, || {
                            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                                return None;
                            }
                            let dist_m = crate::engine::terrain::haversine_distance_m(center_lat, center_lon, lat, lon);
                            if dist_m > range_m { return None; }
                            let pattern_db = n.pattern_offset_db(
                                crate::graph::models::bearing_deg(center_lat, center_lon, lat, lon)
                            );
                            // Cell on top of the node: no path to solve. Report a strong
                            // placeholder profile unless the ground there is unknown.
                            if dist_m < 1.0 {
                                if (if is_preview { tm.get_elevation_sample_blocking(center_lat, center_lon) }
                                    else { tm.get_elevation_sample_cached_worker(center_lat, center_lon) }).source
                                        == crate::engine::terrain::ElevationSource::Fallback
                                {
                                    return Some((idx, dist_m, Vec::new(), Vec::new(), Vec::new(), pattern_db));
                                }
                                return Some((
                                    idx,
                                    dist_m,
                                    vec![100.0],
                                    vec![0],
                                    vec![0.0],
                                    pattern_db,
                                ));
                            }
                            // About one sample per 30 m, clamped to 10..=200 to bound the work.
                            let num_pts = ((dist_m / 30.0).ceil() as usize).clamp(10, 200);
                            let samples = crate::engine::download_tracker::with_download_trigger(
                                crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
                                || sample_coverage_terrain(&tm, [(center_lat, center_lon), (lat, lon)], num_pts, &generation, is_preview),
                            );
                            let Some(profile) = coverage_profile_from_samples(samples) else {
                                return Some((idx, dist_m, Vec::new(), Vec::new(), Vec::new(), pattern_db));
                            };
                            if profile.is_empty() { return None; }
                            let (classes, clutter) =
                                class_and_clutter((center_lat, center_lon), (lat, lon), profile.len());
                            let elevation = crate::graph::models::ray_elevation_deg(
                                profile[0] + near.height_agl_over(clutter.first().copied().unwrap_or(0.0)),
                                profile[profile.len()-1] + far.height_agl_over(clutter.last().copied().unwrap_or(0.0)), dist_m);
                            let pattern_db = near.pattern_offset_for_ray_db(crate::graph::models::bearing_deg(center_lat, center_lon, lat, lon), elevation)
                                + far.pattern_offset_for_ray_db(crate::graph::models::bearing_deg(lat, lon, center_lat, center_lon), -elevation);
                            Some((idx, dist_m, profile, classes, clutter, pattern_db))
                        })
                    }).collect();

                            for data in &profiles_data {
                                if data.2.is_empty() {
                                    computed_snrs[offset + data.0] = COVERAGE_UNAVAILABLE_OFFLINE;
                                    if let Some(secondary) = &mut secondary_snrs {
                                        secondary[offset + data.0] = COVERAGE_UNAVAILABLE_OFFLINE;
                                    }
                                }
                            }

                            report_stage(
                                n.id,
                                miss_slot_index,
                                crate::node_work::NodeWorkStage::Solving,
                                offset as f32 / valid_hexes.len().max(1) as f32,
                            );

                            let evaluated: Vec<_> = profiles_data
                                .into_par_iter()
                                .filter(|data| !data.2.is_empty())
                                .map(|data| {
                                    let profile = &data.2;
                                    let classes = &data.3;
                                    let clutter = &data.4;

                                    // Spacing is only defined for two or more samples; the
                                    // one-sample placeholder never reaches the model.
                                    let step_m = data.1 / (profile.len().max(2) - 1) as f64;
                                    let mut path_loss = terrain_path_loss(
                                        profile,
                                        clutter,
                                        classes,
                                        step_m,
                                        data.1,
                                        [
                                            (center_lat, center_lon),
                                            (chunk[data.0].2, chunk[data.0].3),
                                        ],
                                        mode,
                                    );
                                    path_loss += legacy_clutter_penalty(
                                        path_loss,
                                        profile,
                                        clutter,
                                        classes,
                                        profile.len() - 1,
                                        step_m,
                                        None,
                                    );
                                    let rsl = eirp - path_loss + ant_gain - sys_loss + data.5;
                                    let snr = rsl
                                        - receiver_reference_at(chunk[data.0].2, chunk[data.0].3);
                                    let secondary = secondary_reference.map(|reference| {
                                        let loss = if direction_changes_path_loss {
                                            let mut loss = terrain_path_loss(
                                                profile,
                                                clutter,
                                                classes,
                                                step_m,
                                                data.1,
                                                [
                                                    (center_lat, center_lon),
                                                    (chunk[data.0].2, chunk[data.0].3),
                                                ],
                                                CoverageMode::RxCoverage,
                                            );
                                            loss += legacy_clutter_penalty(
                                                loss,
                                                profile,
                                                clutter,
                                                classes,
                                                profile.len() - 1,
                                                step_m,
                                                None,
                                            );
                                            loss
                                        } else {
                                            path_loss
                                        };
                                        test_node.eirp() - loss + n.antenna_gain_dbi
                                            - n.system_loss_db
                                            + data.5
                                            - reference
                                    });
                                    (data.0, snr, secondary)
                                })
                                .collect();

                            for (k, snr, secondary) in evaluated {
                                computed_snrs[offset + k] = if snr.is_nan() {
                                    COVERAGE_UNAVAILABLE_OFFLINE
                                } else {
                                    snr as f32
                                };
                                if let (Some(values), Some(snr)) = (&mut secondary_snrs, secondary)
                                {
                                    values[offset + k] = if snr.is_nan() {
                                        COVERAGE_UNAVAILABLE_OFFLINE
                                    } else {
                                        snr as f32
                                    };
                                }
                            }
                            offset += chunk.len();
                            report_stage(
                                n.id,
                                miss_slot_index,
                                crate::node_work::NodeWorkStage::Solving,
                                offset as f32 / valid_hexes.len().max(1) as f32,
                            );
                        }
                    } else {
                        // Radial Sweep
                        let requested_rays = (360.0 / angular_res.max(0.1)).round() as usize;
                        // A radial value finer than half a rendered hex cannot
                        // improve the interpolated map. The hard cap also
                        // bounds the prefix-profile solves (quadratic in the
                        // number of terrain samples) when old files request
                        // very small angular steps.
                        let useful_rays = ((std::f64::consts::TAU * range_m)
                            / (node_res_m.max(10.0) * 0.5))
                            .ceil() as usize;
                        let num_rays = requested_rays.min(useful_rays.max(1)).min(MAX_RADIAL_RAYS);
                        let num_pts = ((range_m / 30.0).ceil() as usize).clamp(10, 200);
                        let mut ray_data: Vec<Vec<f64>> = vec![Vec::new(); num_rays];
                        let mut secondary_ray_data =
                            produce_joint.then(|| vec![Vec::new(); num_rays]);

                        // The whole sweep's terrain is gathered in one pass, so
                        // the badge names that rather than reporting a solve
                        // that has not started.
                        report_stage(
                            n.id,
                            miss_slot_index,
                            crate::node_work::NodeWorkStage::PreparingProfiles,
                            0.0,
                        );
                        let profiles: Vec<CoverageRayProfile> = (0..num_rays).into_par_iter().map(|ray_idx| {
                            crate::engine::download_tracker::with_download_policy(download_policy, || {
                        let angle = (ray_idx as f64 / num_rays as f64) * 360.0;
                        let (mut lat, mut lon) = coverage_radial_point((n.lat, n.lon), angle, range_m);

                        let samples = crate::engine::download_tracker::with_download_trigger(
                            crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
                            || sample_coverage_terrain(&tm, [(n.lat, n.lon), (lat, lon)], num_pts, &generation, is_preview),
                        );
                        let (profile, missing_offline) = coverage_ray_from_samples(samples);

                        // Clutter and surface samples follow the same shortened
                        // path; terrain spacing remains that of the full ray.
                        let fraction = profile.len().saturating_sub(1) as f64 / (num_pts - 1) as f64;
                        lat = n.lat + (lat - n.lat) * fraction;
                        lon = n.lon + (lon - n.lon) * fraction;

                        let (classes, clutter) =
                            class_and_clutter((n.lat, n.lon), (lat, lon), profile.len());
                        (ray_idx, profile, classes, clutter, missing_offline)
                    })
                    }).collect();

                        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                            return;
                        }

                        report_stage(
                            n.id,
                            miss_slot_index,
                            crate::node_work::NodeWorkStage::Solving,
                            0.5,
                        );

                        let ray_pattern_db = |ray_idx: usize| {
                            let angle = (ray_idx as f64 / num_rays as f64) * 360.0;
                            n.pattern_offset_db(90.0 - angle)
                        };

                        // The GPU solves previews only. Full runs, which feed the cache, use the
                        // CPU path even when the GPU setting is on.
                        if use_gpu_acceleration
                            && is_preview
                            && let Some(gpu) = gpu_engine.as_ref()
                        {
                            for (ray_idx, profile, _, _, _) in &profiles {
                                if profile.is_empty() {
                                    continue;
                                }
                                ray_data[*ray_idx].push(100.0);
                            }

                            let stride = 2 * num_pts + 2;
                            let mut flat_profiles = Vec::with_capacity(profiles.len() * stride);
                            let mut valid_rays = Vec::with_capacity(profiles.len());
                            for (ray_idx, profile, _, clutter, _) in &profiles {
                                if profile.len() < 2 {
                                    continue;
                                }
                                let step_m = range_m / (num_pts - 1) as f64;
                                flat_profiles.push(step_m as f32);
                                flat_profiles.push(profile.len() as f32);
                                for &v in profile.iter() {
                                    flat_profiles.push(v as f32);
                                }
                                flat_profiles
                                    .extend(std::iter::repeat_n(0.0f32, num_pts - profile.len()));
                                // The shader subtracts this array from the
                                // endpoints so a terminal can stand on bare
                                // ground under a clutter-topped profile. The
                                // profile is bare ground now, so nothing needs
                                // subtracting — but a surface-referenced antenna
                                // stands on top of the clutter at its own end,
                                // which is the same as subtracting a negative
                                // offset. Slot 0 is only ever read for the
                                // transmitter and slot `ring` only for the
                                // receiver, so the two references stay separate.
                                let tx_lift = near
                                    .height_agl_over(clutter.first().copied().unwrap_or(0.0))
                                    - near.antenna_height_agl;
                                for (i, &c) in clutter.iter().take(profile.len()).enumerate() {
                                    let lift = if i == 0 {
                                        tx_lift
                                    } else {
                                        far.height_agl_over(c) - far.antenna_height_agl
                                    };
                                    flat_profiles.push((-lift) as f32);
                                }
                                let written = clutter.len().min(profile.len());
                                flat_profiles
                                    .extend(std::iter::repeat_n(0.0f32, num_pts - written));
                                valid_rays.push(*ray_idx);
                            }

                            if !flat_profiles.is_empty() {
                                let gpu_params = crate::engine::gpu::ProfileParams {
                                    freq_mhz: freq_mhz as f32,
                                    // Structural heights above ground; any surface
                                    // reference rides in the offset array above.
                                    tx_height_m: near.antenna_height_agl.max(1.0) as f32,
                                    rx_height_m: far.antenna_height_agl.max(1.0) as f32,
                                    step_m: 0.0,
                                    points_per_profile: num_pts as u32,
                                    num_profiles: 0,
                                    _padding: [0; 2],
                                };

                                if !generation.is_current() {
                                    return;
                                }
                                let pl_results =
                                    gpu.calculate_propagation_radial(gpu_params, &flat_profiles);
                                let rings = num_pts - 1;

                                let Some(results) = generation.map(valid_rays.len(), |vi| {
                                    let ray_idx = valid_rays[vi];
                                    let mut snrs = vec![100.0];
                                    let (_, profile, classes, clutter, _) = &profiles[ray_idx];
                                    let pattern_db = ray_pattern_db(ray_idx);
                                    let canopy: Vec<f64> = profile
                                        .iter()
                                        .zip(clutter)
                                        .map(|(ground, height)| ground + height.max(0.0))
                                        .collect();
                                    for i in 1..profile.len() {
                                        if !generation.is_current() {
                                            return None;
                                        }
                                        let mut path_loss = pl_results
                                            .get(vi * rings + (i - 1))
                                            .copied()
                                            .unwrap_or(0.0)
                                            as f64;
                                        path_loss += legacy_clutter_penalty(
                                            path_loss,
                                            profile,
                                            clutter,
                                            classes,
                                            i,
                                            range_m / (num_pts - 1) as f64,
                                            Some(&canopy),
                                        );
                                        let rsl =
                                            eirp - path_loss + ant_gain - sys_loss + pattern_db;
                                        let snr = rsl - rx_sens;
                                        snrs.push(snr);
                                    }
                                    Some((ray_idx, snrs))
                                }) else {
                                    return;
                                };
                                for (ray_idx, snrs) in results {
                                    ray_data[ray_idx] = snrs;
                                }
                            }
                        } else {
                            let Some(results) = generation.map(profiles.len(), |ray_idx| {
                                let (_, profile, classes, clutter, _) = &profiles[ray_idx];
                                if profile.is_empty() {
                                    return Some((ray_idx, Vec::new(), None));
                                }
                                let step_m = range_m / (num_pts - 1) as f64;
                                let mut snrs = Vec::with_capacity(profile.len());
                                snrs.push(100.0);
                                let mut reverse_snrs = produce_joint.then(|| vec![100.0]);
                                let canopy: Vec<f64> = profile
                                    .iter()
                                    .zip(clutter)
                                    .map(|(ground, height)| ground + height.max(0.0))
                                    .collect();
                                for i in 1..profile.len() {
                                    if !generation.is_current() {
                                        return None;
                                    }
                                    let dist_m = i as f64 * step_m;
                                    let mut path_loss = terrain_path_loss(
                                        &profile[0..=i],
                                        &clutter[..=i],
                                        &classes[..=i],
                                        step_m,
                                        dist_m,
                                        [
                                            (n.lat, n.lon),
                                            coverage_radial_point(
                                                (n.lat, n.lon),
                                                (ray_idx as f64 / num_rays as f64) * 360.0,
                                                dist_m,
                                            ),
                                        ],
                                        mode,
                                    );
                                    path_loss += legacy_clutter_penalty(
                                        path_loss,
                                        profile,
                                        clutter,
                                        classes,
                                        i,
                                        step_m,
                                        Some(&canopy),
                                    );
                                    let angle = (ray_idx as f64 / num_rays as f64) * 360.0;
                                    let (ray_lat, ray_lon) =
                                        coverage_radial_point((n.lat, n.lon), angle, dist_m);
                                    let elevation = crate::graph::models::ray_elevation_deg(
                                        profile[0] + near.height_agl_over(clutter[0]),
                                        profile[i] + far.height_agl_over(clutter[i]),
                                        dist_m,
                                    );
                                    let pattern_db = near.pattern_offset_for_ray_db(
                                        crate::graph::models::bearing_deg(
                                            n.lat, n.lon, ray_lat, ray_lon,
                                        ),
                                        elevation,
                                    ) + far.pattern_offset_for_ray_db(
                                        crate::graph::models::bearing_deg(
                                            ray_lat, ray_lon, n.lat, n.lon,
                                        ),
                                        -elevation,
                                    );
                                    let rsl = eirp - path_loss + ant_gain - sys_loss + pattern_db;
                                    let snr = rsl - receiver_reference_at(ray_lat, ray_lon);
                                    snrs.push(snr);
                                    if let (Some(values), Some(reference)) =
                                        (&mut reverse_snrs, secondary_reference)
                                    {
                                        let loss = if direction_changes_path_loss {
                                            let mut loss = terrain_path_loss(
                                                &profile[..=i],
                                                &clutter[..=i],
                                                &classes[..=i],
                                                step_m,
                                                dist_m,
                                                [(n.lat, n.lon), (ray_lat, ray_lon)],
                                                CoverageMode::RxCoverage,
                                            );
                                            loss += legacy_clutter_penalty(
                                                loss,
                                                profile,
                                                clutter,
                                                classes,
                                                i,
                                                step_m,
                                                Some(&canopy),
                                            );
                                            loss
                                        } else {
                                            path_loss
                                        };
                                        values.push(
                                            test_node.eirp() - loss + n.antenna_gain_dbi
                                                - n.system_loss_db
                                                + pattern_db
                                                - reference,
                                        );
                                    }
                                }
                                Some((ray_idx, snrs, reverse_snrs))
                            }) else {
                                return;
                            };
                            for (ray_idx, snrs, secondary) in results {
                                if !snrs.is_empty() {
                                    ray_data[ray_idx] = snrs;
                                }
                                if let (Some(values), Some(secondary)) =
                                    (&mut secondary_ray_data, secondary)
                                {
                                    values[ray_idx] = secondary;
                                }
                            }
                        }

                        // Each cell is a bilinear blend of the four surrounding (ray, ring) samples.
                        // If any of the four is absent the cell stays at NEG_INFINITY (unreached).
                        let step_m = range_m / (num_pts - 1).max(1) as f64;
                        for (idx, &(_q, _r, lat, lon)) in valid_hexes.iter().enumerate() {
                            if !generation.is_current() {
                                return;
                            }
                            let dist = crate::engine::terrain::haversine_distance_m(
                                n.lat, n.lon, lat, lon,
                            );
                            let angle_deg = (90.0
                                - crate::graph::models::bearing_deg(n.lat, n.lon, lat, lon))
                            .rem_euclid(360.0);

                            let ray_f = angle_deg / 360.0 * num_rays as f64;
                            let ray_idx0 = ray_f.floor() as usize % num_rays;
                            let ray_frac = ray_f - ray_f.floor();
                            // A zero-weight neighbor contributes neither signal
                            // nor missing terrain to an exact-ray sample.
                            let ray_idx1 = if ray_frac == 0.0 {
                                ray_idx0
                            } else {
                                (ray_idx0 + 1) % num_rays
                            };

                            let dist_f = dist / step_m;
                            let dist_idx0 = dist_f.floor() as usize;
                            let dist_idx1 = dist_f.ceil() as usize;
                            let dist_frac = dist_f - dist_f.floor();

                            if (profiles[ray_idx0].4 && dist_idx1 >= profiles[ray_idx0].1.len())
                                || (profiles[ray_idx1].4 && dist_idx1 >= profiles[ray_idx1].1.len())
                            {
                                computed_snrs[idx] = COVERAGE_UNAVAILABLE_OFFLINE;
                                if let Some(secondary) = &mut secondary_snrs {
                                    secondary[idx] = COVERAGE_UNAVAILABLE_OFFLINE;
                                }
                                continue;
                            }

                            let interpolate = |rays: &[Vec<f64>]| -> Option<f32> {
                                let get_snr = |r_idx: usize, d_idx: usize| -> Option<f64> {
                                    if let Some(snrs) = rays.get(r_idx)
                                        && d_idx < snrs.len()
                                    {
                                        return Some(snrs[d_idx]);
                                    }
                                    None
                                };

                                let s00 = get_snr(ray_idx0, dist_idx0);
                                let s10 = get_snr(ray_idx1, dist_idx0);
                                let s01 = get_snr(ray_idx0, dist_idx1);
                                let s11 = get_snr(ray_idx1, dist_idx1);

                                if let (Some(v00), Some(v10), Some(v01), Some(v11)) =
                                    (s00, s10, s01, s11)
                                {
                                    let v0 = v00 * (1.0 - ray_frac) + v10 * ray_frac;
                                    let v1 = v01 * (1.0 - ray_frac) + v11 * ray_frac;
                                    let v = v0 * (1.0 - dist_frac) + v1 * dist_frac;
                                    Some(if v.is_nan() {
                                        COVERAGE_UNAVAILABLE_OFFLINE
                                    } else {
                                        v as f32
                                    })
                                } else {
                                    None
                                }
                            };
                            if let Some(value) = interpolate(&ray_data) {
                                computed_snrs[idx] = value;
                            }
                            if let (Some(values), Some(rays)) =
                                (&mut secondary_snrs, &secondary_ray_data)
                                && let Some(value) = interpolate(rays)
                            {
                                values[idx] = value;
                            }
                        }
                    }

                    if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                        return;
                    }
                    let solve_elapsed = solve_started.elapsed();
                    let data_stayed_warm = terrain_revision == tm.terrain_data_version()
                        && terrain_downloads
                            == crate::engine::terrain::fetcher::download_attempt_generation()
                        && clutter_revision == lcm.data_revision()
                        && clutter_downloads
                            == lcm
                                .download_attempts
                                .load(std::sync::atomic::Ordering::Relaxed);
                    // Deliberately not re-read: `surface_context` is frozen for this node (every
                    // retry reuses the same `Arc`, see `coverage_queue`), so its revision cannot
                    // change mid-solve. Only the data fingerprint folded into the hash can, which
                    // is what the retry comparison below detects.
                    let final_surface_revision = initial_surface_revision;
                    let final_hash = if is_preview {
                        None
                    } else {
                        cache_hash_for(n, final_surface_revision)
                    };
                    let final_secondary_hash = if produce_joint && !is_preview {
                        directional_cache_hash_for(
                            n,
                            final_surface_revision,
                            CoverageMode::RxCoverage,
                        )
                    } else {
                        None
                    };
                    // Inputs changed while solving (the hash covers the data fingerprint), so the
                    // grid may be stale: solve once more, then accept whatever the second pass gives.
                    if !is_preview
                        && (initial_hash != final_hash
                            || initial_secondary_hash != final_secondary_hash)
                        && attempt == 0
                    {
                        attempt += 1;
                        continue;
                    }
                    if data_stayed_warm && !computed_snrs.contains(&COVERAGE_UNAVAILABLE_OFFLINE) {
                        node_timing = Some(solve_elapsed);
                    }
                    // Persist only a complete solve whose data remained stable. A second
                    // changing pass is displayed but left uncached for the next request.
                    // Revision zero keys the categorical fallback separately from measured data.
                    if initial_hash == final_hash
                        && !computed_snrs.contains(&COVERAGE_UNAVAILABLE_OFFLINE)
                        && let Some(hash) = final_hash
                        && let Ok(mgr) = cache_mgr.lock()
                        && cancel_flag.load(std::sync::atomic::Ordering::Relaxed) == version
                    {
                        mgr.write_cache_if_current(hash, &computed_snrs, || {
                            cancel_flag.load(std::sync::atomic::Ordering::Relaxed) == version
                        });
                    }
                    if let Some(secondary) = secondary_snrs {
                        if initial_secondary_hash == final_secondary_hash
                            && !secondary.contains(&COVERAGE_UNAVAILABLE_OFFLINE)
                            && let Some(hash) = final_secondary_hash
                            && let Ok(mgr) = cache_mgr.lock()
                            && generation.is_current()
                        {
                            mgr.write_cache_if_current(hash, &secondary, || {
                                generation.is_current()
                            });
                        }
                        if let Some(pass) = &joint {
                            pass.results.publish(node_position, secondary, &generation);
                        }
                    }
                    solved_new_coverage |= !is_preview;
                    nodes_solved += 1;
                    break computed_snrs;
                }
            };

            // Train only on real full solves with complete terrain. Cache
            // reads and preview approximations have different costs, and an
            // offline hole skips profiles that the preflight estimate counts.
            if !is_preview && let Some(solve_elapsed) = node_timing {
                let mut work = crate::coverage_eta::CoverageWork::default();
                work.add_node(range_m, node_res_m, angular_res, algorithm);
                timing_units += work.units;
                timing_elapsed += solve_elapsed;
            }

            // Fold this node's own grid into the grid the run draws.
            //
            // The two are usually the same grid, and then this is a copy.
            // When the run has to be coarser -- a wide selection under the
            // whole-run cell bound -- each merged cell takes the value of
            // the node cell its center falls in. That is a point sample, so
            // it reads the same way computing directly at the merged
            // resolution used to, and unlike averaging or max-holding into
            // merged cells it can neither leave holes where no node cell
            // center happened to land nor count one node into one cell
            // twice (which would inflate the Redundancy counts).
            let direct_grid = (node_res_m - hex_res_m).abs() <= f64::EPSILON;

            // The same link budget the real calculation uses, but with the
            // terrain model replaced by bare free-space path loss. What
            // survives is the best case this node could ever do, which is
            // what the covered population is worth reporting against.
            let (fs_src, fs_dst) = match mode {
                CoverageMode::TxCoverage => (n, &test_node),
                CoverageMode::RxCoverage => (&test_node, n),
                CoverageMode::TwoWayCoverage => unreachable!("handled by two-way runner"),
            };
            let free_space_budget = free_space_budget_db(fs_src, fs_dst, freq_mhz);
            let fold_noise_at =
                |point| noise_at(coverage_receiver_location(mode, n, &test_node, point));
            let fixed_noise = (use_effective_noise && mode == CoverageMode::RxCoverage)
                .then(|| fold_noise_at((n.lat, n.lon)));

            let (merged_q_center, merged_r_center) = latlon_to_hex(n.lat, n.lon);
            let merged_max_r = (range_m / (2.0 * hex_res_m * 0.75)).ceil() as i32;
            let merged_max_q = (range_m / (3.0f64.sqrt() * hex_res_m)).ceil() as i32
                + (merged_max_r as f64 / 2.0).ceil() as i32;
            let merged_cells: Box<dyn Iterator<Item = CoverageFoldCell> + '_> = if direct_grid {
                Box::new(
                    valid_hexes
                        .iter()
                        .zip(&snrs)
                        .map(|(&(q, r, lat, lon), &snr)| (q, r, lat, lon, Some(snr))),
                )
            } else {
                Box::new((-merged_max_q..=merged_max_q).flat_map(|dq| {
                    (-merged_max_r..=merged_max_r).map(move |dr| {
                        let (q, r) = (merged_q_center + dq, merged_r_center + dr);
                        let (lat, lon) = hex_to_latlon(q, r);
                        (q, r, lat, lon, None)
                    })
                }))
            };
            for (q, r, lat, lon, direct_snr) in merged_cells {
                if !generation.is_current() {
                    return;
                }
                let dist_m = crate::engine::terrain::haversine_distance_m(n.lat, n.lon, lat, lon);
                if dist_m > range_m {
                    continue;
                }
                let pattern_db =
                    n.pattern_offset_db(crate::graph::models::bearing_deg(n.lat, n.lon, lat, lon));
                // Same admission test the bands use, so the denominator
                // is "cells that would land in some band if propagation
                // were perfect" rather than a looser disc.
                let mut free_space_snr = free_space_snr_db(free_space_budget, dist_m, pattern_db);
                if use_effective_noise
                    && let Some(reference) =
                        fixed_noise.unwrap_or_else(|| fold_noise_at((lat, lon)))
                {
                    free_space_snr += fs_dst.rx_sensitivity_dbm - reference;
                }
                if free_space_snr > snr_marginal || (is_study && free_space_snr >= snr_threshold) {
                    free_space_hexes.insert((q, r));
                }
                let Some(snr) = direct_snr.or_else(|| {
                    let (nq, nr) =
                        crate::engine::site_finder::latlon_to_hex_global(lat, lon, node_res_m);
                    node_grid.as_ref()?.index_of(nq, nr).map(|idx| snrs[idx])
                }) else {
                    continue;
                };
                if snr == COVERAGE_UNAVAILABLE_OFFLINE {
                    if free_space_hexes.contains(&(q, r)) {
                        unavailable_cells.insert((q, r));
                        unavailable_paths += 1;
                    }
                } else if snr as f64 >= snr_threshold {
                    // Settle ties by selection order first. `record_reachable_node` only replaces
                    // on a strictly higher margin, so without this the winner would depend on
                    // which ready node happened to be processed first.
                    if let Some(owner) = global_grid.get_mut(&(q, r)) {
                        *owner =
                            preferred_coverage_owner(*owner, (snr as f64, n.id), &node_positions);
                    }
                    record_reachable_node(
                        &mut global_grid,
                        &mut best_unit_margins,
                        (q, r),
                        node_index,
                        n.id,
                        snr as f64,
                    );
                }
            }

            completed_nodes += 1;
            if let (Some(preparation), Some(miss_slot)) = (&preparation, miss_slot) {
                preparation.finished(miss_slot);
            }
            let phases = if is_preview || consume_joint {
                Vec::new()
            } else if let Some(miss_slot) = miss_slot {
                let mut steps = node_steps.borrow_mut();
                steps[miss_slot] = 3;
                [
                    CalcPhase::BuildingSurfaces,
                    CalcPhase::SamplingTerrain,
                    CalcPhase::SolvingCoverage,
                ]
                .into_iter()
                .enumerate()
                .filter(|&(step, _)| step != 0 || measured_node_surface_enabled)
                .map(|(step, phase)| {
                    PhaseUpdate::counted(
                        phase,
                        steps.iter().filter(|&&done| done > step).count(),
                        miss_total,
                    )
                })
                .collect()
            } else {
                Vec::new()
            };
            let _ = tx.send(CoverageUpdate {
                hexes: Vec::new(),
                grid_resolution_m: None,
                is_finished: false,
                solved_new_coverage: false,
                is_preview,
                version,
                processed_units: completed_nodes,
                total_units: nodes.len(),
                duration_ms: None,
                outcome: None,
                timing: None,
                best_unit_node_colors: None,
                best_unit_adjacency: None,
                free_space_centers: None,
                node_progress: None,
                finished_node: Some(n.id),
                phases,
            });
            wake.notify();
        }

        if !generation.is_current() {
            return;
        }
        drop(preparation);

        // The boundary graph is kept alongside the colors so a later palette edit can
        // re-color this coverage without recalculating it.
        let owner_adjacency = if (merge_mode == CoverageMergeMode::BestUnit
            || merge_mode == CoverageMergeMode::UniqueCoverage)
            && nodes.len() > 1
        {
            best_unit_adjacency(&global_grid)
        } else {
            HashMap::new()
        };
        let node_colors = if (merge_mode == CoverageMergeMode::BestUnit
            || merge_mode == CoverageMergeMode::UniqueCoverage)
            && nodes.len() > 1
        {
            assign_best_unit_colors_from_adjacency(
                nodes.iter().map(|node| node.id),
                &owner_adjacency,
                &best_unit_palette,
            )
        } else {
            HashMap::new()
        };
        let best_unit_nodes: Arc<[CoverageNodeSummary]> = nodes
            .iter()
            .map(|node| CoverageNodeSummary {
                id: node.id,
                name: node.name.clone(),
            })
            .collect::<Vec<_>>()
            .into();
        let node_indices: HashMap<crate::graph::models::NodeId, u32> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.id, u32::try_from(index).unwrap_or(u32::MAX)))
            .collect();

        // Convert global_grid to HexCells
        report_phases(vec![PhaseUpdate::counted(
            CalcPhase::AssemblingMap,
            0,
            global_grid.len(),
        )]);
        let mut final_hexes = Vec::new();
        let mut visible_cells = 0;
        for (cell_index, (&(q, r), &(snr, ref best_id))) in global_grid.iter().enumerate() {
            if cell_index.is_multiple_of(1_024)
                && cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version
            {
                return;
            }
            let hex = (q, r);
            // Corners come from the grid itself. Deriving them here from a
            // local `lon_to_m` is what let the drawn cell drift away from
            // the cell the data was binned into.
            let vertices = crate::engine::site_finder::hex_cell_polygon(q, r, hex_res_m).to_vec();

            let margins_opt = best_unit_margins
                .as_mut()
                .and_then(|by_hex| by_hex.remove(&hex))
                .map(PendingCoverageMargins::into_vec);

            let color_rgba = match merge_mode {
                CoverageMergeMode::MaxFadeMargin => snr_color_rgba(snr),
                CoverageMergeMode::BestUnit => {
                    if nodes.len() == 1 {
                        snr_color_rgba(snr)
                    } else {
                        *node_colors.get(best_id).unwrap_or(&best_unit_palette[0])
                    }
                }
                CoverageMergeMode::Redundancy => {
                    let count = margins_opt.as_ref().map_or(0, |margins| {
                        margins
                            .iter()
                            .filter(|m| m.fade_margin_db as f64 >= snr_marginal)
                            .count()
                    });
                    crate::coverage_bands::redundancy_color_rgba(count)
                }
                CoverageMergeMode::UniqueCoverage => {
                    let covered_count = margins_opt.as_ref().map_or(0, |margins| {
                        margins
                            .iter()
                            .filter(|m| m.fade_margin_db as f64 >= snr_marginal)
                            .count()
                    });
                    let is_target = target_nodes.as_ref().is_none_or(|t| t.contains(best_id));
                    if covered_count > 1 || !is_target {
                        (0, 0, 0, 0)
                    } else {
                        if nodes.len() == 1 {
                            snr_color_rgba(snr)
                        } else {
                            *node_colors.get(best_id).unwrap_or(&best_unit_palette[0])
                        }
                    }
                }
            };
            let best_unit = margins_opt.and_then(|mut margins| {
                margins.sort_by(|a, b| {
                    b.fade_margin_db
                        .total_cmp(&a.fade_margin_db)
                        .then_with(|| a.node_index.cmp(&b.node_index))
                });
                let fallback_winner = margins.first()?.node_index;
                let winner_index = node_indices
                    .get(best_id)
                    .copied()
                    .unwrap_or(fallback_winner);
                Some(BestUnitCoverage {
                    directional_margins: Vec::new(),
                    nodes: best_unit_nodes.clone(),
                    winner_index,
                    margins,
                })
            });

            visible_cells += usize::from(color_rgba.3 > 0);
            final_hexes.push(HexCell {
                polygon: vertices,
                color_rgba,
                snr_db: snr,
                unavailable_offline: false,
                best_unit,
            });
        }

        // Offer recovery for missing paths even where another node supplies
        // coverage: the winning node and redundancy may still be incomplete.
        let terrain_notice = if !is_preview && on_missing_terrain.is_some() {
            crate::coverage_terrain::missing_terrain_notice(
                &tm.config(),
                unavailable_cells.iter().map(|&(q, r)| hex_to_latlon(q, r)),
            )
        } else {
            None
        };
        // Retain known coverage visually, showing purple only where no node
        // supplies an evaluated reachable result.
        for (q, r) in unavailable_cells {
            if global_grid.contains_key(&(q, r)) {
                continue;
            }
            final_hexes.push(HexCell {
                polygon: crate::engine::site_finder::hex_cell_polygon(q, r, hex_res_m).to_vec(),
                color_rgba: crate::coverage_bands::MISSING_TERRAIN_RGBA,
                snr_db: 0.0,
                unavailable_offline: true,
                best_unit: None,
            });
        }

        let total_units = final_hexes.len();
        let chunk_size = COVERAGE_RESULT_CHUNK_SIZE.min(total_units.max(1));
        let mut sent = 0usize;
        let mut hex_iter = final_hexes.into_iter();
        loop {
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                return;
            }
            let chunk: Vec<_> = hex_iter.by_ref().take(chunk_size).collect();
            if chunk.is_empty() {
                break;
            }
            sent += chunk.len();
            let _ = tx.send(CoverageUpdate {
                hexes: chunk,
                grid_resolution_m: Some(hex_res_m),
                is_finished: false,
                solved_new_coverage: false,
                is_preview,
                version,
                processed_units: 0,
                total_units: 0,
                duration_ms: None,
                outcome: None,
                timing: None,
                best_unit_node_colors: None,
                best_unit_adjacency: None,
                free_space_centers: None,
                node_progress: None,
                finished_node: None,
                phases: if is_preview {
                    Vec::new()
                } else {
                    vec![PhaseUpdate::counted(
                        CalcPhase::AssemblingMap,
                        sent,
                        total_units,
                    )]
                },
            });
            wake.notify();
        }

        let best_unit_node_colors = if merge_mode == CoverageMergeMode::BestUnit
            || merge_mode == CoverageMergeMode::UniqueCoverage
        {
            Some(
                node_colors
                    .iter()
                    .map(|(&node_id, &rgba)| (node_id, rgba))
                    .collect(),
            )
        } else {
            None
        };

        if let Some(perf) = &mut perf {
            perf.set("nodes_solved", nodes_solved);
            perf.set("cells", total_units);
            perf.finished();
        }
        let _ = tx.send(CoverageUpdate {
            hexes: Vec::new(),
            grid_resolution_m: Some(hex_res_m),
            is_finished: true,
            solved_new_coverage,
            is_preview,
            version,
            processed_units: 0,
            total_units: 0,
            duration_ms: Some(start_time.elapsed().as_millis() as u64),
            outcome: Some(crate::jobs::CoverageOutcome {
                visible_cells,
                unavailable_paths,
                surface_fallback_radios,
            }),
            timing: (timing_units > 0.0).then_some(crate::coverage_eta::CoverageTimingSample {
                key: timing_key,
                units: timing_units,
                elapsed: timing_elapsed,
            }),
            best_unit_node_colors,
            best_unit_adjacency: (merge_mode == CoverageMergeMode::BestUnit
                || merge_mode == CoverageMergeMode::UniqueCoverage)
                .then_some(owner_adjacency),
            free_space_centers: Some(
                free_space_hexes
                    .into_iter()
                    .map(|(q, r)| hex_to_latlon(q, r))
                    .collect(),
            ),
            node_progress: None,
            finished_node: None,
            phases: Vec::new(),
        });
        wake.notify();
        if generation.is_current()
            && let (Some(report), Some(notice)) = (on_missing_terrain, terrain_notice)
        {
            report(notice, &nodes);
            wake.notify();
        }
    }
}

#[cfg(test)]
mod best_unit_color_tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    fn ownership_grid(cells: &[((i32, i32), crate::graph::models::NodeId)]) -> CoverageGrid {
        cells
            .iter()
            .map(|&(hex, owner)| (hex, (0.0, owner)))
            .collect()
    }

    fn conflicting_boundaries(
        grid: &CoverageGrid,
        colors: &HashMap<crate::graph::models::NodeId, Rgba>,
    ) -> usize {
        grid.iter()
            .map(|(&(q, r), (_, owner))| {
                FORWARD_HEX_NEIGHBORS
                    .iter()
                    .filter_map(|&(dq, dr)| grid.get(&(q + dq, r + dr)))
                    .filter(|(_, neighbor)| {
                        owner != neighbor && colors.get(owner) == colors.get(neighbor)
                    })
                    .count()
            })
            .sum()
    }

    #[test]
    fn best_unit_palette_uses_vivid_colors_away_from_blue_and_green() {
        for (index, &(r, g, b, alpha)) in BEST_UNIT_PALETTE.iter().enumerate() {
            let brightest = r.max(g).max(b);
            let darkest = r.min(g).min(b);
            // Warm colors are red-dominant. For violet through magenta, red must
            // be at least halfway from green to blue to keep the hue out of blue.
            let warm_or_purple = r >= g && r - g >= b.saturating_sub(r);
            assert!(
                alpha == 255 && brightest >= 195 && brightest - darkest >= 150 && warm_or_purple,
                "owner color {} should be vivid and outside blue and green: ({r}, {g}, {b}, {alpha})",
                index + 1
            );
        }
    }

    #[test]
    fn adjacent_owners_receive_different_colors() {
        let grid = ownership_grid(&[
            ((0, 0), 1),
            ((1, 0), 2),
            ((2, 0), 3),
            ((1, -1), 4),
            ((10, 10), 5),
        ]);
        let colors = assign_best_unit_colors([1, 2, 3, 4, 5], &grid);

        assert_eq!(conflicting_boundaries(&grid, &colors), 0);
        assert_eq!(
            colors.values().copied().collect::<HashSet<_>>().len(),
            colors.len(),
            "palette colors should not be reused before the palette is exhausted"
        );
    }

    #[test]
    fn weighted_coloring_minimizes_unavoidable_boundary_conflicts() {
        // These three cells form a triangle, so two colors must leave exactly one conflict.
        let grid = ownership_grid(&[((0, 0), 1), ((1, 0), 2), ((0, 1), 3)]);
        let palette = [(10, 20, 200, 150), (230, 80, 20, 150)];
        let colors = assign_best_unit_colors_from_palette([1, 2, 3], &grid, &palette);

        assert_eq!(conflicting_boundaries(&grid, &colors), 1);
    }

    #[test]
    fn owners_are_colored_from_the_supplied_palette() {
        let grid = ownership_grid(&[((0, 0), 1), ((1, 0), 2), ((10, 10), 3)]);
        let palette = [(7, 8, 9, 40), (200, 100, 50, 40)];
        let colors = assign_best_unit_colors_from_palette([1, 2, 3], &grid, &palette);

        assert_eq!(colors.len(), 3);
        assert!(
            colors.values().all(|color| palette.contains(color)),
            "every owner must be colored from the supplied palette"
        );
        assert_eq!(conflicting_boundaries(&grid, &colors), 0);
    }

    #[test]
    fn recoloring_from_a_retained_adjacency_matches_recalculating() {
        let grid = ownership_grid(&[((0, 0), 1), ((1, 0), 2), ((2, 0), 3), ((1, -1), 4)]);
        let ids = [1, 2, 3, 4];
        // A palette edit re-colors the coverage already on the map from the retained boundary
        // graph, so it has to produce exactly what a fresh calculation would.
        let edited = [(1, 2, 3, 90), (250, 250, 0, 90), (0, 128, 128, 90)];

        let recolored =
            assign_best_unit_colors_from_adjacency(ids, &best_unit_adjacency(&grid), &edited);
        let recalculated = assign_best_unit_colors_from_palette(ids, &grid, &edited);

        assert_eq!(recolored, recalculated);
        assert!(recolored.values().all(|color| edited.contains(color)));
    }

    #[test]
    fn a_single_color_palette_still_colors_every_owner() {
        let grid = ownership_grid(&[((0, 0), 1), ((1, 0), 2)]);
        let palette = [(64, 64, 64, 150)];
        let colors = assign_best_unit_colors_from_palette([1, 2], &grid, &palette);

        assert_eq!(colors.len(), 2);
        assert!(colors.values().all(|&color| color == palette[0]));
    }

    #[test]
    fn best_unit_cell_retains_every_reachable_nodes_margin() {
        let mut grid = CoverageGrid::new();
        let mut margins = Some(BestUnitMargins::new());
        // Index into the node list and the node's own id are different
        // things: the margins are addressed by position, the grid records the
        // winning id.
        record_reachable_node(&mut grid, &mut margins, (4, -2), 0, 1, 3.5);
        record_reachable_node(&mut grid, &mut margins, (4, -2), 1, 2, 12.25);
        record_reachable_node(&mut grid, &mut margins, (4, -2), 2, 3, 7.75);

        assert_eq!(grid.get(&(4, -2)), Some(&(12.25, 2)));
        let retained = margins.as_ref().unwrap()[&(4, -2)].as_slice();
        assert_eq!(retained.len(), 3);
        assert_eq!(retained[0].node_index, 0);
        assert_eq!(retained[0].fade_margin_db, 3.5);
        assert_eq!(retained[1].node_index, 1);
        assert_eq!(retained[1].fade_margin_db, 12.25);
        assert_eq!(retained[2].node_index, 2);
        assert_eq!(retained[2].fade_margin_db, 7.75);
    }
}

#[cfg(test)]
mod lidar_coverage_cache_tests {
    use super::*;

    #[test]
    fn categorical_fallback_cache_cannot_suppress_a_later_lidar_attempt() {
        assert!(!coverage_cache_entry_is_usable(true, true, 0));
        assert!(coverage_cache_entry_is_usable(true, true, 42));
        assert!(coverage_cache_entry_is_usable(true, false, 0));
        assert!(!coverage_cache_entry_is_usable(false, false, 42));
    }
}

#[cfg(test)]
mod offline_coverage_tests {
    use super::*;
    use crate::engine::terrain::{ElevationSample, ElevationSource};

    #[test]
    fn offline_missing_terrain_is_unavailable_but_a_real_weak_signal_is_not() {
        let samples = vec![
            ElevationSample {
                elevation_m: 100.0,
                source: ElevationSource::Glo30,
            },
            ElevationSample {
                elevation_m: 100.0,
                source: ElevationSource::Fallback,
            },
        ];
        assert!(coverage_profile_from_samples(samples).is_none());
        assert_ne!(-20.0_f32, COVERAGE_UNAVAILABLE_OFFLINE);
    }

    #[test]
    fn empty_non_offline_ray_is_not_labeled_as_missing_offline_terrain() {
        let (profile, missing_offline) = coverage_ray_from_samples(Vec::new());
        assert!(profile.is_empty());
        assert!(!missing_offline);

        let samples = vec![ElevationSample {
            elevation_m: 100.0,
            source: ElevationSource::Fallback,
        }];
        let (profile, missing_offline) = coverage_ray_from_samples(samples);
        assert!(profile.is_empty());
        assert!(missing_offline);
    }

    #[test]
    fn radial_missing_terrain_preserves_the_valid_prefix() {
        let samples = vec![
            ElevationSample {
                elevation_m: 120.0,
                source: ElevationSource::Glo30,
            },
            ElevationSample {
                elevation_m: 125.0,
                source: ElevationSource::Glo30,
            },
            ElevationSample {
                elevation_m: 100.0,
                source: ElevationSource::Fallback,
            },
            ElevationSample {
                elevation_m: 130.0,
                source: ElevationSource::Glo30,
            },
        ];
        let (prefix, missing) = coverage_ray_from_samples(samples);
        assert!(missing);
        assert_eq!(prefix, vec![120.0, 125.0]);
    }
}

#[cfg(test)]
mod missing_terrain_run_tests {
    use super::*;
    use crate::coverage_terrain::TerrainDataset;
    use crate::engine::terrain::TerrainManagerConfig;
    use crate::graph::models::NodeProfile;
    use std::path::Path;
    use std::sync::mpsc;
    use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
    use tiff::tags::Tag;

    fn write_tile(path: &Path, pixels: &[f32; 4], nodata: Option<&str>) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
        if let Some(nodata) = nodata {
            image.encoder().write_tag(Tag::GdalNodata, nodata).unwrap();
        }
        image.write_data(pixels).unwrap();
    }

    /// Runs one offline coverage for `algorithm` and `model` over sloped terrain with forest land
    /// cover, and folds every cell's position and fade margin into one digest.
    /// Coordinates are kept to 1e-9 degrees (about 0.1 mm) and SNR to 1e-6 dB, then SNR is
    /// hashed at 0.01 dB. Exact float bits differ between platforms: ITM on macOS arm64
    /// differs from Windows and Linux by about 3e-4 dB in a couple of cells. That says
    /// nothing about the solver changing, while any real change moves a result by far more.
    const DEGREE_QUANTUM: f64 = 1e9;
    const DB_QUANTUM: f64 = 1e6;
    /// 0.01 dB in `DB_QUANTUM` units.
    const DB_HASH_STEP: i64 = 10_000;

    fn round_to_hash_step(snr: i64) -> i64 {
        (snr + DB_HASH_STEP / 2).div_euclid(DB_HASH_STEP)
    }

    fn quantize(value: f64, scale: f64) -> i64 {
        (value * scale).round() as i64
    }

    fn coverage_digest(
        algorithm: CoverageAlgorithm,
        model: crate::engine::propagation::PropagationModel,
    ) -> u64 {
        let dir = tempfile::tempdir().unwrap();
        // Uneven corners so the bilinear surface slopes and the model sees real terrain.
        write_tile(
            &dir.path().join("3dep13/USGS_13_n44w079.tif"),
            &[100.0, 340.0, 180.0, 260.0],
            None,
        );
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(dir.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        ));
        let land_cover = Arc::new(LandCoverManager::new(Some(dir.path().join("land-cover"))));
        let mut classes = TiffEncoder::new(
            std::fs::File::create(land_cover.cache_dir().join("nlcd_n43_w079.tif")).unwrap(),
        )
        .unwrap();
        classes
            .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
            .unwrap()
            .write_data(&[41, 21, 41, 82])
            .unwrap();
        drop(classes);
        land_cover.load_cached_tile_for_point(43.5, -78.5);
        let nodes = vec![
            NodeProfile {
                id: 1,
                lat: 43.5,
                lon: -78.5,
                coverage_resolution_m: 250.0,
                ..Default::default()
            }
            .resolve(None),
        ];
        let (tx, rx) = mpsc::sync_channel(4);
        let run = CoverageRun {
            shared_surface_context: Default::default(),
            nodes,
            is_preview: false,
            target_nodes: None,
            policy: CoverageRunPolicy::Recompute,
            test_node: NodeProfile::default().resolve(None),
            mode: CoverageMode::TxCoverage,
            merge_mode: CoverageMergeMode::MaxFadeMargin,
            algorithm,
            frequency_mhz: 146.0,
            snr_threshold: -1000.0,
            best_unit_threshold: -1000.0,
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marginal: -1000.0,
            smooth_coverage_colors: false,
            hex_resolution_m: 250.0,
            range_m: 3000.0,
            angular_resolution_deg: 10.0,
            visible_bounds: None,
            best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
            land_cover_config: LandCoverConfig {
                enabled: true,
                ..Default::default()
            },
            propagation: PropagationSettings {
                model,
                p1812_complete: Some(crate::engine::p1812_complete::P1812Settings {
                    delta_n_n_per_km: Some(40.0),
                    sea_level_refractivity_n: Some(301.0),
                    radio_climatic_zone: Some(
                        crate::engine::p1812_complete::RadioClimaticZone::Inland,
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ambient_noise: AmbientNoiseConfig::default(),
            terrain,
            land_cover,
            cache: Arc::new(Mutex::new(CoverageCache::new(dir.path()))),
            gpu: None,
            use_gpu_acceleration: false,
            lidar_storage: Default::default(),
            cancel_flag: Arc::new(AtomicU64::new(1)),
            version: 1,
            is_height_study: false,
            study_budget: None,
            on_budget_exceeded: None,
            on_missing_terrain: None,
        };
        let worker = std::thread::spawn(move || run.run(tx, Wake::noop()));
        let mut cells = Vec::new();
        while let Ok(update) = rx.recv_timeout(std::time::Duration::from_secs(60)) {
            cells.extend(update.hexes.into_iter().map(|cell| {
                let (lat, lon) = cell.center();
                (
                    quantize(lat, DEGREE_QUANTUM),
                    quantize(lon, DEGREE_QUANTUM),
                    quantize(cell.snr_db, DB_QUANTUM),
                )
            }));
        }
        worker.join().unwrap();
        assert!(!cells.is_empty());
        cells.sort_unstable();
        // TEMP-DIAG
        eprintln!("CELLS {algorithm:?} {model:?} n={}", cells.len());
        for (lat, lon, snr) in &cells {
            eprintln!("C {lat} {lon} {snr}");
        }
        // FNV-1a over the sorted cells, so the pinned values do not depend on the Rust version.
        cells
            .iter()
            .flat_map(|&(lat, lon, snr)| [lat, lon, round_to_hash_step(snr)])
            .flat_map(i64::to_le_bytes)
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
            })
    }

    /// Pins the CPU solvers' output for every model, including ITM's legacy clutter penalty, so
    /// a refactor of the shared path-loss code cannot change a result unnoticed. Recorded
    /// identically before and after the vertex-grid/radial path-loss code was shared.
    #[test]
    fn cpu_solver_output_is_pinned() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        use crate::engine::propagation::PropagationModel::*;
        let expected = [
            (
                CoverageAlgorithm::VertexGrid,
                ItmLongleyRice,
                1328042428828084204,
            ),
            (
                CoverageAlgorithm::VertexGrid,
                ItuRP1812,
                16655958332444039606,
            ),
            (
                CoverageAlgorithm::VertexGrid,
                ItuRP1812Complete,
                9216029754237527696,
            ),
            (
                CoverageAlgorithm::RadialSweep,
                ItmLongleyRice,
                4643189908577481097,
            ),
            (
                CoverageAlgorithm::RadialSweep,
                ItuRP1812,
                14329581129926338510,
            ),
            (
                CoverageAlgorithm::RadialSweep,
                ItuRP1812Complete,
                8494338902432624193,
            ),
        ];
        assert_eq!(
            expected.len(),
            2 * crate::engine::propagation::PropagationModel::ALL.len(),
            "a new model needs a pinned digest"
        );
        for (algorithm, model, _) in expected {
            eprintln!(
                "DIGEST {algorithm:?} {model:?} {}",
                coverage_digest(algorithm, model)
            );
        }
        for (algorithm, model, digest) in expected {
            assert_eq!(
                coverage_digest(algorithm, model),
                digest,
                "{algorithm:?} output changed under {model:?}; if intended, re-record the digest"
            );
        }
    }

    #[test]
    fn coverage_workers_keep_captured_models_when_globals_change() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        assert_eq!(
            crate::engine::download_tracker::control_state(),
            crate::engine::download_tracker::DownloadControlState::Offline
        );
        use crate::engine::propagation::{self, PropagationModel};
        struct Restore(PropagationSettings);
        impl Drop for Restore {
            fn drop(&mut self) {
                propagation::configure(self.0.clone());
            }
        }
        let _restore = Restore(propagation::settings());
        for algorithm in [
            CoverageAlgorithm::VertexGrid,
            CoverageAlgorithm::RadialSweep,
        ] {
            let mut outputs_by_model = Vec::new();
            for model in PropagationModel::ALL {
                let mut outputs_by_global = Vec::new();
                for global_model in PropagationModel::ALL {
                    let dir = tempfile::tempdir().unwrap();
                    write_tile(
                        &dir.path().join("3dep13/USGS_13_n44w079.tif"),
                        &[120.0; 4],
                        None,
                    );
                    let terrain = Arc::new(TerrainManager::with_config_prepared(
                        Some(dir.path().to_path_buf()),
                        TerrainManagerConfig {
                            enable_3dep: false,
                            enable_3dep_s3_mirror: true,
                            enable_glo30: false,
                            enable_legacy_skadi_fallback: false,
                            downloads_offline: true,
                            ..Default::default()
                        },
                    ));
                    let land_cover =
                        Arc::new(LandCoverManager::new(Some(dir.path().join("land-cover"))));
                    let mut classes = TiffEncoder::new(
                        std::fs::File::create(land_cover.cache_dir().join("nlcd_n43_w079.tif"))
                            .unwrap(),
                    )
                    .unwrap();
                    classes
                        .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
                        .unwrap()
                        .write_data(&[41; 4])
                        .unwrap();
                    drop(classes);
                    land_cover.load_cached_tile_for_point(43.5, -78.5);
                    assert_eq!(
                        land_cover
                            .loaded_tile_for_point(43.5, -78.5)
                            .unwrap()
                            .get_pixel(43.5, -78.5),
                        41
                    );
                    let nodes = vec![
                        NodeProfile {
                            id: 1,
                            lat: 43.5,
                            lon: -78.5,
                            coverage_resolution_m: 250.0,
                            ..Default::default()
                        }
                        .resolve(None),
                    ];
                    let captured = PropagationSettings {
                        model,
                        p1812_complete: Some(crate::engine::p1812_complete::P1812Settings {
                            delta_n_n_per_km: Some(40.0),
                            sea_level_refractivity_n: Some(301.0),
                            radio_climatic_zone: Some(
                                crate::engine::p1812_complete::RadioClimaticZone::Inland,
                            ),
                            ..Default::default()
                        }),
                        itm: crate::engine::propagation::ItmSettings {
                            confidence_percent: 90.0,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    let (tx, rx) = mpsc::sync_channel(4);
                    let run = CoverageRun {
                        shared_surface_context: Default::default(),
                        nodes: nodes.clone(),
                        is_preview: false,
                        target_nodes: None,
                        policy: CoverageRunPolicy::Recompute,
                        test_node: NodeProfile::default().resolve(None),
                        mode: CoverageMode::TxCoverage,
                        merge_mode: CoverageMergeMode::MaxFadeMargin,
                        algorithm,
                        frequency_mhz: 146.0,
                        snr_threshold: -1000.0,
                        best_unit_threshold: -1000.0,
                        snr_good: 20.0,
                        snr_fair: 10.0,
                        snr_marginal: -1000.0,
                        smooth_coverage_colors: false,
                        hex_resolution_m: 250.0,
                        range_m: 1000.0,
                        angular_resolution_deg: 10.0,
                        visible_bounds: None,
                        best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
                        land_cover_config: LandCoverConfig {
                            enabled: false,
                            ..Default::default()
                        },
                        propagation: captured.clone(),
                        ambient_noise: AmbientNoiseConfig::default(),
                        terrain: terrain.clone(),
                        land_cover: land_cover.clone(),
                        cache: Arc::new(Mutex::new(CoverageCache::new(dir.path()))),
                        gpu: None,
                        use_gpu_acceleration: false,
                        lidar_storage: Default::default(),
                        cancel_flag: Arc::new(AtomicU64::new(1)),
                        version: 1,
                        is_height_study: false,
                        study_budget: None,
                        on_budget_exceeded: None,
                        on_missing_terrain: None,
                    };
                    // The run already owns its settings before the application changes.
                    propagation::configure(PropagationSettings {
                        model: global_model,
                        ..Default::default()
                    });
                    let worker = std::thread::spawn(move || run.run(tx, Wake::noop()));
                    let mut cells = Vec::new();
                    let mut finished = false;
                    while let Ok(update) = rx.recv_timeout(std::time::Duration::from_secs(30)) {
                        finished |= update.is_finished;
                        cells.extend(update.hexes.into_iter().map(|cell| {
                            assert!(!cell.unavailable_offline);
                            let (lat, lon) = cell.center();
                            (lat.to_bits(), lon.to_bits(), cell.snr_db)
                        }));
                    }
                    worker.join().unwrap();
                    assert!(finished);
                    assert!(!cells.is_empty());
                    assert_eq!(
                        land_cover
                            .download_attempts
                            .load(std::sync::atomic::Ordering::Relaxed),
                        0
                    );
                    cells.sort_by_key(|cell| (cell.0, cell.1));
                    outputs_by_global.push(cells);
                }
                assert_eq!(
                    outputs_by_global[0], outputs_by_global[1],
                    "{algorithm:?} changed with the global model"
                );
                assert!(
                    outputs_by_global
                        .iter()
                        .all(|output| output == &outputs_by_global[0]),
                    "{algorithm:?} changed with a later global model variant"
                );
                outputs_by_model.push(outputs_by_global.remove(0));
            }
            assert_ne!(
                outputs_by_model[0], outputs_by_model[1],
                "fixture must distinguish the two kernels"
            );
        }
    }

    #[test]
    fn completed_partial_coverage_offers_a_dataset_and_retry_fills_the_holes() {
        for (algorithm, overlapping_nodes) in [
            (CoverageAlgorithm::VertexGrid, false),
            (CoverageAlgorithm::RadialSweep, false),
            (CoverageAlgorithm::VertexGrid, true),
            (CoverageAlgorithm::RadialSweep, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write_tile(
                &dir.path().join("3dep13/USGS_13_n44w079.tif"),
                &[120.0, -999_999.0, -999_999.0, -999_999.0],
                Some("-999999"),
            );
            if overlapping_nodes {
                // A blank stripe between two surveyed sites. One node can
                // reach an endpoint whose path from the other crosses a gap.
                let mut encoder = TiffEncoder::new(
                    std::fs::File::create(dir.path().join("3dep13/USGS_13_n44w079.tif")).unwrap(),
                )
                .unwrap();
                let mut image = encoder.new_image::<Gray32Float>(32, 32).unwrap();
                image
                    .encoder()
                    .write_tag(Tag::GdalNodata, "-999999")
                    .unwrap();
                let pixels: Vec<f32> = (0..1024)
                    .map(|i| {
                        if (14..=17).contains(&(i % 32)) {
                            -999_999.0
                        } else {
                            120.0
                        }
                    })
                    .collect();
                image.write_data(&pixels).unwrap();
            }
            // Already cached, but disabled until the user accepts the suggestion.
            write_tile(
                &dir.path()
                    .join("glo30/Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif"),
                &[135.0; 4],
                None,
            );
            let terrain = Arc::new(TerrainManager::with_config_prepared(
                Some(dir.path().to_path_buf()),
                TerrainManagerConfig {
                    enable_3dep: false,
                    enable_3dep_s3_mirror: true,
                    enable_glo30: false,
                    enable_legacy_skadi_fallback: false,
                    ..Default::default()
                },
            ));
            let land_cover = Arc::new(LandCoverManager::new(Some(dir.path().join("landcover"))));
            let cache = Arc::new(Mutex::new(CoverageCache::new(dir.path())));
            let (q, r) = crate::engine::site_finder::latlon_to_hex_global(43.254, -78.75, 250.0);
            let (lat, lon) = crate::engine::site_finder::hex_to_latlon_global(q, r, 250.0);
            let node = NodeProfile {
                id: 1,
                lat,
                lon,
                coverage_resolution_m: 250.0,
                ..Default::default()
            }
            .resolve(None);
            let mut nodes = vec![node.clone()];
            let (resolution, range) = if overlapping_nodes {
                nodes[0].lat = 43.5;
                nodes[0].lon = -78.62;
                nodes[0].coverage_resolution_m = 2500.0;
                let mut other = nodes[0].clone();
                other.id = 2;
                other.lon = -78.38;
                nodes.push(other);
                (2500.0, 20_000.0)
            } else {
                (250.0, 1000.0)
            };
            // Cold retry, warm recompute, then cache reuse: only the warm
            // computation should teach the ETA a solve rate.
            for (pass, retry) in [false, true, true, true].into_iter().enumerate() {
                if pass == 1 {
                    let mut config = terrain.config();
                    TerrainDataset::CopernicusGlo30.enable(&mut config);
                    terrain.update_config(config);
                }
                let (tx, rx) = mpsc::sync_channel(4);
                let (notice_tx, notice_rx) = mpsc::channel();
                let mut propagation = PropagationSettings::default();
                propagation.itm_dsm.land_cover_blobs = false;
                let run = CoverageRun {
                    shared_surface_context: Default::default(),
                    nodes: nodes.clone(),
                    is_preview: false,
                    target_nodes: None,
                    policy: if pass == 3 {
                        CoverageRunPolicy::Normal
                    } else {
                        CoverageRunPolicy::Recompute
                    },
                    test_node: NodeProfile::default().resolve(None),
                    mode: CoverageMode::TxCoverage,
                    merge_mode: CoverageMergeMode::MaxFadeMargin,
                    algorithm,
                    frequency_mhz: 146.0,
                    snr_threshold: -1000.0,
                    best_unit_threshold: -1000.0,
                    snr_good: 20.0,
                    snr_fair: 10.0,
                    snr_marginal: -1000.0,
                    smooth_coverage_colors: false,
                    hex_resolution_m: resolution,
                    range_m: range,
                    angular_resolution_deg: 10.0,
                    visible_bounds: None,
                    best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
                    land_cover_config: LandCoverConfig {
                        enabled: false,
                        ..Default::default()
                    },
                    propagation,
                    ambient_noise: AmbientNoiseConfig::default(),
                    terrain: terrain.clone(),
                    land_cover: land_cover.clone(),
                    cache: cache.clone(),
                    gpu: None,
                    use_gpu_acceleration: false,
                    lidar_storage: Default::default(),
                    cancel_flag: Arc::new(AtomicU64::new(1)),
                    version: 1,
                    is_height_study: false,
                    study_budget: None,
                    on_budget_exceeded: None,
                    on_missing_terrain: Some(Box::new(move |notice, nodes| {
                        assert_eq!(nodes.len(), if overlapping_nodes { 2 } else { 1 });
                        notice_tx.send(notice).unwrap();
                    })),
                };
                let worker = std::thread::spawn(move || {
                    // Each fixture gets its own sampling threads and tile caches.
                    rayon::ThreadPoolBuilder::new()
                        .num_threads(2)
                        .build()
                        .unwrap()
                        .install(|| run.run(tx, Wake::noop()));
                });
                let mut cells = Vec::new();
                let mut finished = false;
                let mut prepared_before_solve = false;
                let mut saw_solve = false;
                while let Ok(update) = rx.recv_timeout(std::time::Duration::from_secs(30)) {
                    if pass == 0
                        && let Some((_, stage, _)) = update.node_progress
                    {
                        if stage == crate::node_work::NodeWorkStage::Fetching
                            || stage == crate::node_work::NodeWorkStage::PreparingProfiles
                        {
                            prepared_before_solve |= !saw_solve;
                        }
                        saw_solve |= stage == crate::node_work::NodeWorkStage::Solving;
                    }
                    if pass == 2 && update.is_finished {
                        let timing = update
                            .timing
                            .expect("a completed uncached solve trains the ETA");
                        assert!(timing.units > 0.0);
                        assert!(!timing.elapsed.is_zero());
                        assert_eq!(timing.key.algorithm, algorithm);
                        assert!(!timing.key.clutter);
                    }
                    if pass == 3 && update.is_finished {
                        assert!(
                            update.timing.is_none(),
                            "cache reuse must not train the solve rate"
                        );
                    }
                    cells.extend(update.hexes);
                    finished |= update.is_finished;
                }
                worker.join().unwrap();
                assert!(finished, "{algorithm:?} did not finish");
                if pass == 0 {
                    assert!(
                        prepared_before_solve,
                        "{algorithm:?} reported calculating while it was still acquiring profiles"
                    );
                }
                assert!(
                    cells.iter().any(|cell| !cell.unavailable_offline),
                    "valid coverage must still render"
                );
                let missing = cells.iter().filter(|cell| cell.unavailable_offline).count();
                if retry {
                    assert_eq!(missing, 0, "enabled GLO-30 must fill every gap");
                    assert!(notice_rx.try_recv().is_err());
                } else {
                    assert!(missing > 0, "disabled cached GLO-30 must not be used");
                    // The blank area starts about 445 m south of the node.
                    // A gap at the far end of a radial ray cannot invalidate
                    // its fully surveyed inner paths.
                    assert!(
                        overlapping_nodes
                            || cells
                                .iter()
                                .filter(|cell| {
                                    let (lat, lon) = cell.center();
                                    let dy = (lat - node.lat) * 111_000.0;
                                    let dx =
                                        (lon - node.lon) * 111_000.0 * node.lat.to_radians().cos();
                                    dx.hypot(dy) < 400.0
                                })
                                .all(|cell| !cell.unavailable_offline),
                        "{algorithm:?} lost valid inner coverage"
                    );
                    let notice = notice_rx.try_recv().unwrap();
                    assert_eq!(notice.dataset, TerrainDataset::CopernicusGlo30);
                    if overlapping_nodes {
                        assert!(
                            notice.unavailable_cells > missing,
                            "missing paths must be reported even where another node supplies coverage"
                        );
                    } else {
                        assert_eq!(notice.unavailable_cells, missing);
                    }
                }
                let cached_nodes = std::fs::read_dir(dir.path().join("coverage"))
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "rcov"))
                    .count();
                assert_eq!(
                    cached_nodes,
                    if retry { nodes.len() } else { 0 },
                    "incomplete per-node results must not be cached"
                );
            }
        }
    }
}

#[cfg(test)]
mod coverage_grid_tests {
    use super::*;

    #[test]
    fn joint_handoff_preserves_ready_order_and_exits_on_producer_stop_or_cancel() {
        let current = AtomicU64::new(1);
        let generation = CoverageGeneration {
            current: &current,
            version: 1,
        };
        let results = Arc::new(JointCoverageResults::default());
        let producer = JointCoverageEndpoint(JointCoveragePass {
            results: results.clone(),
            produce: true,
        });
        results.publish(2, vec![3.0], &generation);
        results.publish(0, vec![1.0, 2.0], &generation);
        assert_eq!(results.next(&generation), Some((2, vec![3.0])));
        assert_eq!(results.next(&generation), Some((0, vec![1.0, 2.0])));
        drop(producer);
        assert_eq!(results.next(&generation), None);
        assert_eq!(results.state.lock().unwrap().bytes, 0);

        let stopped = Arc::new(JointCoverageResults::default());
        drop(JointCoverageEndpoint(JointCoveragePass {
            results: stopped.clone(),
            produce: false,
        }));
        stopped.publish(0, vec![1.0], &generation);
        assert!(stopped.state.lock().unwrap().pending.is_empty());
        current.store(2, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(JointCoverageResults::default().next(&generation), None);
    }

    #[test]
    fn receiver_noise_memo_shares_parallel_and_fold_requests_but_tracks_radio_and_data() {
        use crate::engine::ambient_noise::ReceiverNoiseLocation;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let radio = crate::graph::models::NodeProfile::default().resolve(None);
        let other_radio = radio.clone();
        let location = ReceiverNoiseLocation {
            radio: &radio,
            coordinate: (47.0, -122.0),
        };
        let memo = CoverageReceiverNoise::default();
        let evaluations = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    assert_eq!(
                        memo.get_or_evaluate(location, 1, || {
                            evaluations.fetch_add(1, Ordering::Relaxed);
                            Some(-112.5)
                        }),
                        Some(-112.5)
                    );
                });
            }
        });
        // Folding asks for the same receiver again; its histogram is retained.
        assert_eq!(
            memo.get_or_evaluate(location, 1, || unreachable!()),
            Some(-112.5)
        );
        assert_eq!(evaluations.load(Ordering::Relaxed), 1);
        assert_eq!(memo.get_or_evaluate(location, 2, || None), None);
        assert_eq!(memo.get_or_evaluate(location, 2, || unreachable!()), None);
        assert_eq!(
            memo.get_or_evaluate(
                ReceiverNoiseLocation {
                    radio: &other_radio,
                    ..location
                },
                1,
                || Some(-90.0)
            ),
            Some(-90.0)
        );
        assert_eq!(
            memo.get_or_evaluate(
                ReceiverNoiseLocation {
                    coordinate: (47.001, -122.0),
                    ..location
                },
                1,
                || Some(-95.0)
            ),
            Some(-95.0)
        );
    }

    #[test]
    fn receiver_noise_memo_bounds_disjoint_grids_and_reserves_current_node() {
        use crate::engine::ambient_noise::ReceiverNoiseLocation;
        let radio = crate::graph::models::NodeProfile::default().resolve(None);
        let memo = CoverageReceiverNoise {
            max_entries: 2,
            ..Default::default()
        };
        for latitude in [47.0, 47.001, 47.002] {
            assert_eq!(
                memo.get_or_evaluate(
                    ReceiverNoiseLocation {
                        radio: &radio,
                        coordinate: (latitude, -122.0)
                    },
                    1,
                    || Some(latitude)
                ),
                Some(latitude)
            );
        }
        assert_eq!(
            memo.values.lock().unwrap().len(),
            2,
            "overflow is evaluated without retention"
        );
        memo.prepare_for_node(2);
        assert!(memo.values.lock().unwrap().is_empty());
        let point = ReceiverNoiseLocation {
            radio: &radio,
            coordinate: (48.0, -122.0),
        };
        assert_eq!(
            memo.get_or_evaluate(point, 1, || Some(-112.0)),
            Some(-112.0)
        );
        memo.prepare_for_node(1);
        assert_eq!(
            memo.get_or_evaluate(point, 1, || unreachable!()),
            Some(-112.0),
            "overlapping grids retain reuse when the next node fits"
        );
    }

    #[test]
    fn preparation_includes_tiles_at_receiver_noise_rectangle_corners() {
        let noise = AmbientNoiseConfig {
            context_radius_m: 600.0,
            local_radius_m: 0.0,
            atmospheric: Some(crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(1, 0)),
            ..Default::default()
        };
        let jobs = LandCoverManager::coverage_preparation_keys(
            &[(
                47.0052,
                -121.9925,
                100.0 + coverage_land_cover_padding(&noise, noise.atmospheric.is_some()),
            )],
            &AtomicU64::new(1),
            1,
        );
        assert!(
            jobs[0].contains(&(-123, 46)),
            "southwest histogram corner needs this tile"
        );
    }

    #[test]
    fn radial_samples_stay_inside_each_nodes_prepared_radius() {
        for latitude in [65.0, 47.0, -33.0] {
            let origin = (latitude, -122.0);
            for angle in [0.0, 45.0, 90.0, 180.0, 270.0] {
                let endpoint = coverage_radial_point(origin, angle, 10_000.0);
                let distance = crate::engine::terrain::haversine_distance_m(
                    origin.0, origin.1, endpoint.0, endpoint.1,
                );
                assert!((distance - 10_000.0).abs() < 0.001);
            }
        }
    }

    #[test]
    fn prepared_radial_profiles_cross_the_dateline_by_the_short_path() {
        let origin = (47.0, 179.99);
        let endpoint = coverage_radial_point(origin, 0.0, 10_000.0);
        assert!(endpoint.1 > 180.0);
        for index in 0..=10 {
            let point = coverage_profile_point([origin, endpoint], index as f64 / 10.0);
            assert!(point.1.abs() > 179.0);
            assert!(
                crate::engine::terrain::haversine_distance_m(origin.0, origin.1, point.0, point.1,)
                    <= 10_000.001
            );
        }
    }

    #[test]
    fn equal_margin_ownership_does_not_depend_on_download_completion_order() {
        let positions = std::collections::HashMap::from([(9, 0), (2, 1)]);
        assert_eq!(
            preferred_coverage_owner((12.0, 2), (12.0, 9), &positions),
            (12.0, 9)
        );
        assert_eq!(
            preferred_coverage_owner((12.0, 9), (12.0, 2), &positions),
            (12.0, 9)
        );
        assert_eq!(
            preferred_coverage_owner((12.0, 9), (13.0, 2), &positions),
            (13.0, 2)
        );
    }

    #[test]
    fn atmospheric_reference_changes_both_directional_margins_at_actual_receivers() {
        use crate::engine::ambient_noise::{
            LandCoverAreaHistogram, NoiseFloorInput, calculate_noise_floor,
        };
        let mut node = crate::graph::models::NodeProfile::default().resolve(None);
        node.lat = -20.0;
        node.lon = -60.0;
        node.receiver_noise_figure_db = 4.0;
        let mut test_node = node.clone();
        test_node.lat = 80.0;
        test_node.lon = 0.0;
        test_node.receiver_noise_figure_db = 2.0;
        let point = (40.0, 165.0);
        let empty = LandCoverAreaHistogram::default();
        let noise = AmbientNoiseConfig {
            atmospheric: Some(crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(1, 0)),
            ..Default::default()
        };
        let floor = |location: crate::engine::ambient_noise::ReceiverNoiseLocation<'_>| {
            let radio = location.radio;
            calculate_noise_floor(
                NoiseFloorInput {
                    receiver_coordinate: Some(location.coordinate),
                    frequency_mhz: 25.0,
                    receiver_noise_figure_db: radio.receiver_noise_figure_db,
                    noise_equivalent_bandwidth_hz: radio.noise_equivalent_bandwidth_hz,
                    equipment_configuration_id: &radio.equipment_configuration_id,
                    mode: radio.noise_floor_mode,
                    measurements: &radio.measured_noise_floors,
                    local: &empty,
                    context: None,
                    population_density_per_km2: None,
                    now_unix_seconds: 0,
                },
                &noise,
            )
            .complete_noise_floor_dbm()
            .unwrap_or(f64::NAN)
        };
        let tx = coverage_receiver_location(CoverageMode::TxCoverage, &node, &test_node, point);
        let rx = coverage_receiver_location(CoverageMode::RxCoverage, &node, &test_node, point);
        assert_eq!(tx.coordinate, point);
        assert_eq!(rx.coordinate, (node.lat, node.lon));
        assert!(std::ptr::eq(tx.radio, &test_node));
        assert!(std::ptr::eq(rx.radio, &node));
        let legacy = AmbientNoiseConfig::default();
        for location in [tx, rx] {
            assert_eq!(
                coverage_receiver_reference(location, legacy.atmospheric.is_some(), |_| panic!(
                    "absent option must perform no receiver sampling"
                ))
                .to_bits(),
                location.radio.rx_sensitivity_dbm.to_bits()
            );
        }
        let tx_reference = coverage_receiver_reference(tx, noise.atmospheric.is_some(), floor);
        let rx_reference = coverage_receiver_reference(rx, noise.atmospheric.is_some(), floor);
        let received = -100.0;
        let (_, raw) = crate::two_way_coverage::same_site_margins(
            &[CoverageNodeMargin {
                node_index: 0,
                fade_margin_db: (received - tx_reference) as f32,
            }],
            &[CoverageNodeMargin {
                node_index: 0,
                fade_margin_db: (received - rx_reference) as f32,
            }],
        );
        assert_ne!(
            raw[0].tx_margin_db,
            Some((received - test_node.rx_sensitivity_dbm) as f32)
        );
        assert_ne!(
            raw[0].rx_margin_db,
            Some((received - node.rx_sensitivity_dbm) as f32)
        );
        assert_eq!(raw[0].tx_margin_db, Some((received - floor(tx)) as f32));
        assert_eq!(raw[0].rx_margin_db, Some((received - floor(rx)) as f32));
        let wrong = crate::engine::ambient_noise::ReceiverNoiseLocation {
            radio: &test_node,
            coordinate: (test_node.lat, test_node.lon),
        };
        assert!(
            (tx_reference - floor(wrong)).abs() > 0.01,
            "template geography must not stand in for the receiver point"
        );
    }

    /// One node's coverage-cache key must not move when the rest of the
    /// selection does. This is the whole point of splitting the node grid from
    /// the merged grid, and it is what keeps a node that already has coverage
    /// from being recalculated the moment a neighbour is selected — or, worse,
    /// deselected, which used to invalidate everything left behind.
    ///
    /// The type system carries most of the guarantee: `res_m` on
    /// `CoverageCacheInputs` is a `NodeGridResolution`, and the only thing that
    /// mints one is [`node_grid_resolution_m`], whose arguments do not include
    /// anything about the run. This pins the rest: that the function really is
    /// constant across selections, and that the merged grid — which does move
    /// with the selection — never leaks into it.
    #[test]
    fn a_nodes_grid_ignores_the_rest_of_the_selection() {
        let range_m = 30_000.0;
        let requested = 50.0;
        let node_res = node_grid_resolution_m(range_m, requested);

        // Every one of these stands for a different selection around the same
        // node: alone, with a neighbour, with a distant node, in a large run.
        for (bb_area, node_count) in [
            (4.0 * range_m * range_m, 1usize),
            (9.0 * range_m * range_m, 2),
            (400.0 * range_m * range_m, 3),
            (2500.0 * range_m * range_m, 24),
        ] {
            let max_hexes = 150_000.0f64.min(MAX_RETAINED_COVERAGE_MARGINS / node_count as f64);
            let merged = merged_grid_resolution_m(bb_area, requested, node_res.meters(), max_hexes);
            assert_eq!(
                node_grid_resolution_m(range_m, requested),
                node_res,
                "the node grid moved for a selection of {node_count} over {bb_area} m²",
            );
            assert!(
                merged >= node_res.meters(),
                "merged grid {merged} is finer than the node grid {} it samples",
                node_res.meters(),
            );
        }
    }

    /// The merged grid is where a bound that depends on the whole run belongs,
    /// and it still has to hold: the run draws one polygon per merged cell, so
    /// an unbounded cell count is an unbounded allocation.
    #[test]
    fn the_merged_grid_still_bounds_the_cells_a_run_draws() {
        let requested = 50.0;
        for (bb_area, node_count) in [(3.6e9, 1usize), (4.0e10, 12), (2.5e11, 60)] {
            let max_hexes = 150_000.0f64.min(MAX_RETAINED_COVERAGE_MARGINS / node_count as f64);
            let node_res = node_grid_resolution_m(30_000.0, requested);
            let merged = merged_grid_resolution_m(bb_area, requested, node_res.meters(), max_hexes);
            let cells = bb_area / (HEX_AREA_PER_RADIUS_SQUARED * merged * merged);
            assert!(
                cells <= max_hexes * 1.001,
                "{cells} cells over a {bb_area} m² run exceeds the {max_hexes} bound",
            );
        }
    }

    /// A node small enough to fit its own cell budget is computed at exactly
    /// the resolution the user asked for. Coarsening one of those would be a
    /// silent quality loss.
    #[test]
    fn a_small_node_is_computed_at_the_requested_resolution() {
        assert_eq!(node_grid_resolution_m(5_000.0, 50.0).meters(), 50.0);
        assert_eq!(node_grid_resolution_m(30_000.0, 500.0).meters(), 500.0);
        // Never finer than the floor the rest of the pipeline assumes.
        assert_eq!(node_grid_resolution_m(1_000.0, 1.0).meters(), 10.0);
    }

    /// [`MAX_HEXES_PER_NODE`] was chosen to reproduce the cell size a
    /// single-node run used to get from the whole-run bound, so the change that
    /// made the cache stable did not also quietly change what a lone node looks
    /// like. Lowering it would coarsen every long-range node.
    #[test]
    fn a_lone_node_keeps_the_cell_size_it_always_had() {
        let range_m = 30_000.0;
        // What the old whole-run bound gave a single node: its bounding box
        // over the 150_000-cell cap.
        let bb_area = 4.0 * range_m * range_m;
        let previous = (bb_area / 150_000.0 / HEX_AREA_PER_RADIUS_SQUARED).sqrt();
        let now = node_grid_resolution_m(range_m, 50.0).meters();
        assert!(
            (now / previous - 1.0).abs() < 0.15,
            "a lone node's cells moved from {previous} m to {now} m",
        );
    }

    #[test]
    fn node_hex_grid_index_of_matches_hashmap() {
        let grid = NodeHexGrid::build_full(43.5, -78.5, 5_000.0, 250.0, || true).unwrap();
        let expected: std::collections::HashMap<(i32, i32), usize> = grid
            .cells
            .iter()
            .enumerate()
            .map(|(idx, &(q, r, _, _))| ((q, r), idx))
            .collect();
        for (&(q, r), &idx) in &expected {
            assert_eq!(grid.index_of(q, r), Some(idx));
        }
        assert_eq!(grid.index_of(i32::MAX, i32::MAX), None);
        assert_eq!(grid.index_of(i32::MIN, i32::MIN), None);
        let first = grid.cells[0];
        assert_eq!(grid.index_of(first.0, first.1 - 1), None);
    }

    #[test]
    fn cached_coverage_matches_uncached_and_only_prepares_when_needed() {
        use crate::calc_phases::CalcPhase;
        use crate::engine::terrain::TerrainManagerConfig;
        use crate::graph::models::NodeProfile;
        use std::sync::mpsc;

        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let terrain_path = dir.path().join("3dep13/USGS_13_n44w079.tif");
        std::fs::create_dir_all(terrain_path.parent().unwrap()).unwrap();
        let mut encoder =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(&terrain_path).unwrap()).unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray32Float>(4, 4)
            .unwrap()
            .write_data(&[120.0; 16])
            .unwrap();
        drop(encoder);

        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(dir.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        ));
        let land_cover = Arc::new(LandCoverManager::new(Some(dir.path().join("landcover"))));
        tiff::encoder::TiffEncoder::new(
            std::fs::File::create(land_cover.cache_dir().join("nlcd_n43_w079.tif")).unwrap(),
        )
        .unwrap()
        .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
        .unwrap()
        .write_data(&[41; 4])
        .unwrap();
        let cache = Arc::new(Mutex::new(CoverageCache::new(dir.path())));

        let mut node_a = NodeProfile {
            id: 1,
            lat: 43.5,
            lon: -78.5,
            antenna_height_agl: Some(20.0),
            ..Default::default()
        }
        .resolve(None);
        node_a.coverage_resolution_m = 250.0;
        let mut node_b = node_a.clone();
        node_b.id = 2;
        node_b.lon = -78.49;

        for (coarse_run, measured, nodes, hex_res) in [
            (false, false, vec![node_a.clone()], 250.0),
            (true, false, vec![node_a.clone(), node_b], 500.0),
            (false, true, vec![node_a], 250.0),
        ] {
            let mut propagation = PropagationSettings::default();
            propagation.itm_dsm.land_cover_blobs = measured;
            // A missing catalog source exercises fallback without changing
            // the process-wide download policy or contacting a provider.
            propagation.itm_dsm.catalog_source_id =
                measured.then(|| "coverage-fallback-test-source".into());
            let make_run = |policy: CoverageRunPolicy| CoverageRun {
                shared_surface_context: Default::default(),
                nodes: nodes.clone(),
                is_preview: false,
                target_nodes: None,
                policy,
                test_node: NodeProfile::default().resolve(None),
                mode: CoverageMode::TxCoverage,
                merge_mode: CoverageMergeMode::MaxFadeMargin,
                algorithm: CoverageAlgorithm::VertexGrid,
                frequency_mhz: 146.0,
                snr_threshold: -1000.0,
                best_unit_threshold: -1000.0,
                snr_good: 20.0,
                snr_fair: 10.0,
                snr_marginal: -1000.0,
                smooth_coverage_colors: false,
                hex_resolution_m: hex_res,
                range_m: 1_500.0,
                angular_resolution_deg: 10.0,
                visible_bounds: None,
                best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
                land_cover_config: LandCoverConfig {
                    enabled: false,
                    ..Default::default()
                },
                propagation: propagation.clone(),
                ambient_noise: AmbientNoiseConfig::default(),
                terrain: terrain.clone(),
                land_cover: land_cover.clone(),
                cache: cache.clone(),
                gpu: None,
                use_gpu_acceleration: false,
                lidar_storage: Default::default(),
                cancel_flag: Arc::new(AtomicU64::new(1)),
                version: 1,
                is_height_study: false,
                study_budget: None,
                on_budget_exceeded: None,
                on_missing_terrain: None,
            };

            // Warm cache via Recompute.
            let (tx1, rx1) = mpsc::sync_channel(64);
            let run1 = make_run(CoverageRunPolicy::Recompute);
            let worker1 = std::thread::spawn(move || run1.run(tx1, Wake::noop()));
            let mut uncached_cells: Vec<(i64, i64, f64)> = Vec::new();
            let mut uncached_finished = false;
            while let Ok(update) = rx1.recv_timeout(std::time::Duration::from_secs(30)) {
                for cell in update.hexes {
                    let (lat, lon) = cell.center();
                    uncached_cells.push((
                        (lat * 1e6).round() as i64,
                        (lon * 1e6).round() as i64,
                        cell.snr_db,
                    ));
                }
                uncached_finished |= update.is_finished;
            }
            worker1.join().unwrap();
            assert!(uncached_finished);
            assert!(!uncached_cells.is_empty());

            // The normal run reuses the same cells. A missing measured surface
            // still needs another preparation attempt before fallback reuse.
            let (tx2, rx2) = mpsc::sync_channel(64);
            let run2 = make_run(CoverageRunPolicy::Normal);
            let worker2 = std::thread::spawn(move || run2.run(tx2, Wake::noop()));
            let mut cached_cells: Vec<(i64, i64, f64)> = Vec::new();
            let mut skipped_phases = Vec::new();
            let mut solve_stages = Vec::new();
            let mut planned_surfaces = false;
            let mut finished = false;
            let mut solved_new = true;
            while let Ok(update) = rx2.recv_timeout(std::time::Duration::from_secs(30)) {
                if let Some((_, stage, _)) = update.node_progress {
                    solve_stages.push(stage);
                }
                for phase in update.phases {
                    if phase.is_skipped() {
                        skipped_phases.push(phase.phase);
                    } else if phase.phase == CalcPhase::PlanningSurfaces {
                        planned_surfaces = true;
                    }
                }
                for cell in update.hexes {
                    let (lat, lon) = cell.center();
                    cached_cells.push((
                        (lat * 1e6).round() as i64,
                        (lon * 1e6).round() as i64,
                        cell.snr_db,
                    ));
                }
                if update.is_finished {
                    finished = true;
                    solved_new = update.solved_new_coverage;
                }
            }
            worker2.join().unwrap();
            assert!(finished, "coarse_run={coarse_run}");
            assert!(!solved_new, "coarse_run={coarse_run}, measured={measured}");
            assert_eq!(planned_surfaces, measured);
            if measured {
                use crate::node_work::NodeWorkStage;
                assert!(!solve_stages.iter().any(|stage| matches!(
                    stage,
                    NodeWorkStage::PreparingProfiles | NodeWorkStage::Solving
                )));
            } else {
                assert!(solve_stages.is_empty(), "{solve_stages:?}");
                for phase in [
                    CalcPhase::FetchingTerrain,
                    CalcPhase::PlanningSurfaces,
                    CalcPhase::FetchingLidar,
                    CalcPhase::BuildingSurfaces,
                    CalcPhase::SamplingTerrain,
                    CalcPhase::SolvingCoverage,
                ] {
                    assert!(
                        skipped_phases.contains(&phase),
                        "missing skipped phase {phase:?}"
                    );
                }
            }
            uncached_cells.sort_by_key(|&(lat, lon, _)| (lat, lon));
            cached_cells.sort_by_key(|&(lat, lon, _)| (lat, lon));
            assert_eq!(uncached_cells, cached_cells);
        }
    }

    #[test]
    fn corrupt_cache_payload_header_hit_falls_back_to_uncached_solve() {
        use crate::engine::terrain::TerrainManagerConfig;
        use crate::graph::models::NodeProfile;
        use std::sync::mpsc;

        let dir = tempfile::tempdir().unwrap();
        let terrain_path = dir.path().join("3dep13/USGS_13_n44w079.tif");
        std::fs::create_dir_all(terrain_path.parent().unwrap()).unwrap();
        let mut encoder =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(&terrain_path).unwrap()).unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray32Float>(4, 4)
            .unwrap()
            .write_data(&[120.0; 16])
            .unwrap();
        drop(encoder);

        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(dir.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        ));
        let land_cover = Arc::new(LandCoverManager::new(Some(dir.path().join("landcover"))));
        let cache = Arc::new(Mutex::new(CoverageCache::new(dir.path())));
        let node = NodeProfile {
            id: 7,
            lat: 43.5,
            lon: -78.5,
            antenna_height_agl: Some(20.0),
            ..Default::default()
        }
        .resolve(None);

        let mut propagation = PropagationSettings::default();
        propagation.itm_dsm.land_cover_blobs = false;
        let make_run = || CoverageRun {
            shared_surface_context: Default::default(),
            nodes: vec![node.clone()],
            is_preview: false,
            target_nodes: None,
            policy: CoverageRunPolicy::Normal,
            test_node: NodeProfile::default().resolve(None),
            mode: CoverageMode::TxCoverage,
            merge_mode: CoverageMergeMode::MaxFadeMargin,
            algorithm: CoverageAlgorithm::VertexGrid,
            frequency_mhz: 146.0,
            snr_threshold: -1000.0,
            best_unit_threshold: -1000.0,
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marginal: -1000.0,
            smooth_coverage_colors: false,
            hex_resolution_m: 250.0,
            range_m: 1_000.0,
            angular_resolution_deg: 10.0,
            visible_bounds: None,
            best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
            land_cover_config: LandCoverConfig {
                enabled: false,
                ..Default::default()
            },
            propagation: propagation.clone(),
            ambient_noise: AmbientNoiseConfig::default(),
            terrain: terrain.clone(),
            land_cover: land_cover.clone(),
            cache: cache.clone(),
            gpu: None,
            use_gpu_acceleration: false,
            lidar_storage: Default::default(),
            cancel_flag: Arc::new(AtomicU64::new(1)),
            version: 1,
            is_height_study: false,
            study_budget: None,
            on_budget_exceeded: None,
            on_missing_terrain: None,
        };

        // Populate cache on disk.
        let (tx1, rx1) = mpsc::sync_channel(64);
        let run1 = make_run();
        let worker1 = std::thread::spawn(move || run1.run(tx1, Wake::noop()));
        while let Ok(update) = rx1.recv_timeout(std::time::Duration::from_secs(30)) {
            if update.is_finished {
                break;
            }
        }
        worker1.join().unwrap();

        // Corrupt the compressed payload past the header so probe_cache_header
        // succeeds in preflight, then read_cache fails during parallel batch fold.
        let rcov = std::fs::read_dir(dir.path().join("coverage"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.extension().and_then(|s| s.to_str()) == Some("rcov"))
            .expect("cached .rcov file");
        let mut bytes = std::fs::read(&rcov).unwrap();
        assert!(bytes.len() > 82);
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(&rcov, &bytes).unwrap();

        let (tx2, rx2) = mpsc::sync_channel(64);
        let run2 = make_run();
        let worker2 = std::thread::spawn(move || run2.run(tx2, Wake::noop()));
        let mut saw_queued = false;
        let mut saw_solving = false;
        let mut solved_new = false;
        let mut finished = false;
        let mut hex_count = 0usize;
        while let Ok(update) = rx2.recv_timeout(std::time::Duration::from_secs(30)) {
            if let Some((_, stage, _)) = update.node_progress {
                if stage == crate::node_work::NodeWorkStage::Queued {
                    saw_queued = true;
                }
                if stage == crate::node_work::NodeWorkStage::Solving {
                    saw_solving = true;
                }
            }
            hex_count += update.hexes.len();
            if update.is_finished {
                finished = true;
                solved_new = update.solved_new_coverage;
            }
        }
        worker2.join().unwrap();
        assert!(finished);
        assert!(solved_new, "corrupt payload fallback must solve cleanly");
        assert!(saw_queued);
        assert!(saw_solving);
        assert!(hex_count > 0);
    }

    fn write_test_f32_tiff(path: &std::path::Path, value: f32) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut encoder =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray32Float>(4, 4)
            .unwrap()
            .write_data(&[value; 16])
            .unwrap();
    }

    fn write_test_u8_tiff(path: &std::path::Path, value: u8) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut encoder =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
            .unwrap()
            .write_data(&[value; 4])
            .unwrap();
    }

    struct TestRunResult {
        cells: Vec<(i64, i64, f64)>,
        solved_new: bool,
        planned_surfaces: bool,
        skipped_phases: Vec<crate::calc_phases::CalcPhase>,
        stages: Vec<crate::node_work::NodeWorkStage>,
        outcome: Option<crate::jobs::CoverageOutcome>,
    }

    fn run_and_collect(run: CoverageRun) -> TestRunResult {
        let (tx, rx) = std::sync::mpsc::sync_channel(64);
        let worker = std::thread::spawn(move || run.run(tx, Wake::noop()));
        let mut cells = Vec::new();
        let mut skipped_phases = Vec::new();
        let mut stages = Vec::new();
        let mut planned_surfaces = false;
        let mut solved_new = false;
        let mut finished = false;
        let mut outcome = None;
        while let Ok(update) = rx.recv_timeout(std::time::Duration::from_secs(30)) {
            if let Some((_, stage, _)) = update.node_progress {
                stages.push(stage);
            }
            for phase in update.phases {
                if phase.is_skipped() {
                    skipped_phases.push(phase.phase);
                } else if phase.phase == crate::calc_phases::CalcPhase::PlanningSurfaces {
                    planned_surfaces = true;
                }
            }
            for cell in update.hexes {
                let (lat, lon) = cell.center();
                cells.push((
                    (lat * 1e6).round() as i64,
                    (lon * 1e6).round() as i64,
                    cell.snr_db,
                ));
            }
            if update.is_finished {
                finished = true;
                solved_new = update.solved_new_coverage;
                outcome = update.outcome;
            }
        }
        worker.join().unwrap();
        assert!(finished);
        assert!(
            !planned_surfaces
                || !skipped_phases.contains(&crate::calc_phases::CalcPhase::PlanningSurfaces)
        );
        cells.sort_by_key(|&(lat, lon, _)| (lat, lon));
        TestRunResult {
            cells,
            solved_new,
            planned_surfaces,
            skipped_phases,
            stages,
            outcome,
        }
    }

    #[test]
    fn outside_nlcd_node_reuses_cache_in_preflight_without_surface_fallback_warning() {
        use crate::calc_phases::CalcPhase;
        use crate::engine::terrain::TerrainManagerConfig;
        use crate::graph::models::NodeProfile;

        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        write_test_f32_tiff(
            &dir.path()
                .join("glo30/Copernicus_DSM_COG_10_N61_00_W149_00_DEM.tif"),
            120.0,
        );
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(dir.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: true,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        ));
        let land_cover = Arc::new(LandCoverManager::new(Some(dir.path().join("landcover"))));
        let cache = Arc::new(Mutex::new(CoverageCache::new(dir.path())));

        let mut node = NodeProfile {
            id: 11,
            lat: 61.5,
            lon: -148.5,
            antenna_height_agl: Some(20.0),
            ..Default::default()
        }
        .resolve(None);
        node.coverage_resolution_m = 250.0;

        let mut propagation = PropagationSettings::default();
        propagation.itm_dsm.land_cover_blobs = true;
        propagation.itm_dsm.catalog_source_id = Some("coverage-fallback-test-source".into());

        let make_run = |policy: CoverageRunPolicy| CoverageRun {
            shared_surface_context: Default::default(),
            nodes: vec![node.clone()],
            is_preview: false,
            target_nodes: None,
            policy,
            test_node: NodeProfile::default().resolve(None),
            mode: CoverageMode::TxCoverage,
            merge_mode: CoverageMergeMode::MaxFadeMargin,
            algorithm: CoverageAlgorithm::VertexGrid,
            frequency_mhz: 146.0,
            snr_threshold: -1000.0,
            best_unit_threshold: -1000.0,
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marginal: -1000.0,
            smooth_coverage_colors: false,
            hex_resolution_m: 250.0,
            range_m: 1_500.0,
            angular_resolution_deg: 10.0,
            visible_bounds: None,
            best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
            land_cover_config: LandCoverConfig {
                enabled: false,
                ..Default::default()
            },
            propagation: propagation.clone(),
            ambient_noise: AmbientNoiseConfig::default(),
            terrain: terrain.clone(),
            land_cover: land_cover.clone(),
            cache: cache.clone(),
            gpu: None,
            use_gpu_acceleration: false,
            lidar_storage: Default::default(),
            cancel_flag: Arc::new(AtomicU64::new(1)),
            version: 1,
            is_height_study: false,
            study_budget: None,
            on_budget_exceeded: None,
            on_missing_terrain: None,
        };

        let first = run_and_collect(make_run(CoverageRunPolicy::Recompute));
        assert!(first.solved_new);
        assert!(!first.cells.is_empty());
        assert_eq!(first.outcome.unwrap().surface_fallback_radios, 0);

        let second = run_and_collect(make_run(CoverageRunPolicy::Normal));
        assert!(!second.solved_new);
        assert!(!second.planned_surfaces);
        assert!(second.stages.is_empty(), "{:?}", second.stages);
        assert_eq!(second.outcome.unwrap().surface_fallback_radios, 0);
        for phase in [
            CalcPhase::FetchingTerrain,
            CalcPhase::PlanningSurfaces,
            CalcPhase::FetchingLidar,
            CalcPhase::BuildingSurfaces,
            CalcPhase::SamplingTerrain,
            CalcPhase::SolvingCoverage,
        ] {
            assert!(
                second.skipped_phases.contains(&phase),
                "missing skipped {phase:?}"
            );
        }
        assert_eq!(first.cells, second.cells);
    }

    #[test]
    fn confirmed_uncovered_and_offline_fallback_nodes_hit_preflight_cache_and_recompute_retries() {
        use crate::calc_phases::CalcPhase;
        use crate::engine::lidar::sources::{SourceCatalog, TestCatalogRestore};
        use crate::engine::terrain::TerrainManagerConfig;
        use crate::graph::models::NodeProfile;

        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let _root = crate::engine::lidar::cache::TestRootRestore::replace(dir.path());
        crate::engine::itm_dsm::clear_uncovered_surfaces();

        // Install an automatic catalog whose sole regional source lies far away,
        // so RequestPlan::resolve returns NoAcquisitionCoverage deterministically
        // with no network calls.
        let mut catalog = SourceCatalog::parse(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/resources/sources/lidar_sources.json"
        )))
        .unwrap();
        let mut distant = catalog.source("microsoft-3dep-copc").unwrap().clone();
        distant.id = "distant-test-region".into();
        distant.name = "distant-test-region".into();
        distant.coverage.bbox = Some([10.0, 10.0, 11.0, 11.0]);
        distant.coverage.regions.clear();
        catalog.default_source_id = distant.id.clone();
        catalog.sources = vec![distant];
        catalog.states.clear();
        let _catalog = TestCatalogRestore::replace(catalog);

        write_test_f32_tiff(&dir.path().join("3dep13/USGS_13_n44w079.tif"), 120.0);
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(dir.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        ));
        let land_cover = Arc::new(LandCoverManager::new(Some(dir.path().join("landcover"))));
        write_test_u8_tiff(&land_cover.cache_dir().join("nlcd_n43_w079.tif"), 41);
        let cache = Arc::new(Mutex::new(CoverageCache::new(dir.path())));

        let mut node = NodeProfile {
            id: 12,
            lat: 43.5,
            lon: -78.5,
            antenna_height_agl: Some(20.0),
            ..Default::default()
        }
        .resolve(None);
        node.coverage_resolution_m = 250.0;

        let mut propagation = PropagationSettings::default();
        propagation.itm_dsm.land_cover_blobs = true;

        let make_run = |policy: CoverageRunPolicy| CoverageRun {
            shared_surface_context: Default::default(),
            nodes: vec![node.clone()],
            is_preview: false,
            target_nodes: None,
            policy,
            test_node: NodeProfile::default().resolve(None),
            mode: CoverageMode::TxCoverage,
            merge_mode: CoverageMergeMode::MaxFadeMargin,
            algorithm: CoverageAlgorithm::VertexGrid,
            frequency_mhz: 146.0,
            snr_threshold: -1000.0,
            best_unit_threshold: -1000.0,
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marginal: -1000.0,
            smooth_coverage_colors: false,
            hex_resolution_m: 250.0,
            range_m: 1_500.0,
            angular_resolution_deg: 10.0,
            visible_bounds: None,
            best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
            land_cover_config: LandCoverConfig {
                enabled: false,
                ..Default::default()
            },
            propagation: propagation.clone(),
            ambient_noise: AmbientNoiseConfig::default(),
            terrain: terrain.clone(),
            land_cover: land_cover.clone(),
            cache: cache.clone(),
            gpu: None,
            use_gpu_acceleration: false,
            lidar_storage: Default::default(),
            cancel_flag: Arc::new(AtomicU64::new(1)),
            version: 1,
            is_height_study: false,
            study_budget: None,
            on_budget_exceeded: None,
            on_missing_terrain: None,
        };

        // Run 1: solves and records ConfirmedUncovered for the node.
        let first = run_and_collect(make_run(CoverageRunPolicy::Normal));
        assert!(first.solved_new);
        assert!(first.planned_surfaces);
        assert_eq!(first.outcome.unwrap().surface_fallback_radios, 1);

        // Run 2: preflight hits immediately without PlanningSurfaces or preparation.
        let second = run_and_collect(make_run(CoverageRunPolicy::Normal));
        assert!(!second.solved_new);
        assert!(!second.planned_surfaces);
        assert!(second.stages.is_empty(), "{:?}", second.stages);
        assert_eq!(second.outcome.unwrap().surface_fallback_radios, 1);
        assert!(second.skipped_phases.contains(&CalcPhase::PlanningSurfaces));
        assert_eq!(first.cells, second.cells);

        // App restart simulation (clear in-memory negative cache only): persisted
        // uncovered confirmation still hits preflight immediately without planning.
        crate::engine::itm_dsm::clear_uncovered_surfaces_memory_only();
        let after_restart = run_and_collect(make_run(CoverageRunPolicy::Normal));
        assert!(!after_restart.solved_new);
        assert!(!after_restart.planned_surfaces);
        assert!(
            after_restart.stages.is_empty(),
            "{:?}",
            after_restart.stages
        );
        assert_eq!(after_restart.outcome.unwrap().surface_fallback_radios, 1);
        assert!(
            after_restart
                .skipped_phases
                .contains(&CalcPhase::PlanningSurfaces)
        );
        assert_eq!(first.cells, after_restart.cells);

        // Explicit Recalculate clears negative cache and retries LiDAR planning.
        let third = run_and_collect(make_run(CoverageRunPolicy::Recompute));
        assert!(third.solved_new);
        assert!(third.planned_surfaces);

        // Clearing the negative cache puts online mode back in NeedsPreparation,
        // while Work Offline still hits preflight immediately.
        crate::engine::itm_dsm::clear_uncovered_surfaces();
        struct RestoreDownloadState(crate::engine::download_tracker::DownloadControlState);
        impl Drop for RestoreDownloadState {
            fn drop(&mut self) {
                let offline =
                    self.0 == crate::engine::download_tracker::DownloadControlState::Offline;
                crate::engine::download_tracker::set_offline(offline);
                if self.0 == crate::engine::download_tracker::DownloadControlState::Paused {
                    crate::engine::download_tracker::pause_all();
                }
            }
        }
        let _restore_offline =
            RestoreDownloadState(crate::engine::download_tracker::control_state());
        crate::engine::download_tracker::set_offline(true);
        let fourth = run_and_collect(make_run(CoverageRunPolicy::Normal));
        drop(_restore_offline);
        assert!(!fourth.solved_new);
        assert!(!fourth.planned_surfaces);
        assert!(fourth.stages.is_empty(), "{:?}", fourth.stages);
        assert_eq!(fourth.outcome.unwrap().surface_fallback_radios, 1);
        assert!(fourth.skipped_phases.contains(&CalcPhase::PlanningSurfaces));
        assert_eq!(first.cells, fourth.cells);
        crate::engine::itm_dsm::clear_uncovered_surfaces();
    }
}
