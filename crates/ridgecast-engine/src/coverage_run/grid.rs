use super::*;

/// Inclusive axial bounds. The exact distance check trims the corners.
struct GridWindow {
    columns: std::ops::RangeInclusive<i32>,
    rows: std::ops::RangeInclusive<i32>,
}
impl GridWindow {
    fn new(
        lat: f64,
        lon: f64,
        range: f64,
        resolution: f64,
        admitted_cells: Option<usize>,
    ) -> Option<Self> {
        // Both full and coarsened resolutions have the per-node area floor.
        // Reject impossible dimensions before converting to integer loop bounds.
        let max_cells = admitted_cells.map_or(MAX_HEXES_PER_NODE, |cells| cells as f64);
        let limit = (max_cells * HEX_AREA_PER_RADIUS_SQUARED / std::f64::consts::PI)
            .sqrt()
            .ceil();
        if !(-90.0..=90.0).contains(&lat)
            || !lon.is_finite()
            || !range.is_finite()
            || range < 0.
            || !resolution.is_finite()
            || resolution <= 0.
            || range / resolution > limit
        {
            return None;
        }
        let (q, r) = crate::engine::site_finder::latlon_to_hex_global(lat, lon, resolution);
        let latitude_scale = if admitted_cells.is_some() { 0.99 } else { 1.0 };
        let dr = (range / (2.0 * resolution * 0.75 * latitude_scale)).ceil() as i32;
        let x_scale = if admitted_cells.is_some() {
            headless_ground_x_scale(lat, range)
        } else {
            1.0
        };
        let dq = (range / (3.0f64.sqrt() * resolution * x_scale)).ceil() as i32
            + (dr as f64 / 2.).ceil() as i32;
        Some(Self {
            columns: q.checked_sub(dq)?..=q.checked_add(dq)?,
            rows: r.checked_sub(dr)?..=r.checked_add(dr)?,
        })
    }
}

pub(crate) fn headless_ground_x_scale(lat: f64, range_m: f64) -> f64 {
    let edge = (lat.abs() + range_m / 110_500.0).min(90.0);
    crate::engine::site_finder::hex_ground_x_scale(edge)
}

/// Sorted column-indexed node coverage grid matching `valid_hexes` cell order so coarsened
/// lookups (`!direct_grid`) avoid building a large `HashMap` per node.
pub(super) struct NodeHexGrid {
    pub(super) cells: Vec<(i32, i32, f64, f64)>,
    q_min: i32,
    col_ranges: Vec<(usize, usize)>,
}

impl NodeHexGrid {
    #[cfg(test)]
    pub(super) fn build_full(
        lat: f64,
        lon: f64,
        range_m: f64,
        node_res_m: f64,
        is_current: impl Fn() -> bool,
    ) -> Option<Self> {
        Self::build(lat, lon, range_m, node_res_m, None, is_current)
    }

    pub(super) fn build(
        lat: f64,
        lon: f64,
        range_m: f64,
        node_res_m: f64,
        admitted_cells: Option<usize>,
        is_current: impl Fn() -> bool,
    ) -> Option<Self> {
        let window = GridWindow::new(lat, lon, range_m, node_res_m, admitted_cells)?;
        let q_min = *window.columns.start();
        let cols = window.columns.clone().count();
        let mut cells = Vec::new();
        let mut col_ranges = Vec::with_capacity(cols);
        for q_abs in window.columns {
            if !is_current() {
                return None;
            }
            let start = cells.len();
            for r_abs in window.rows.clone() {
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

    pub(super) fn index_of(&self, q: i32, r: i32) -> Option<usize> {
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

pub(super) struct FoldedNode {
    pub(super) position: usize,
    pub(super) free_space_hexes: Vec<(i32, i32)>,
    pub(super) unavailable_candidates: Vec<(i32, i32)>,
    pub(super) reachable: Vec<((i32, i32), f32)>,
    pub(super) secondary_snrs: Option<Vec<f32>>,
}

pub(super) struct FoldGridParams<'a> {
    pub(super) test_node: &'a ResolvedNodeProfile,
    pub(super) mode: CoverageMode,
    pub(super) freq_mhz: f64,
    pub(super) global_range_m: f64,
    pub(super) hex_res_m: f64,
    pub(super) snr_marginal: f64,
    pub(super) snr_threshold: f64,
    pub(super) is_study: bool,
    /// Emit every in-range sample for the two-way join, even if both directions are missing.
    pub(super) retain_paths: bool,
    pub(super) atmospheric_noise: bool,
    pub(super) noise_at: &'a (
            dyn Fn(f64, crate::engine::ambient_noise::ReceiverNoiseLocation<'_>) -> Option<f64>
                + Sync
        ),
    pub(super) is_current: &'a (dyn Fn() -> bool + Sync),
}

pub(super) fn fold_node_grid(
    position: usize,
    node: &ResolvedNodeProfile,
    node_res_m: f64,
    node_grid: &NodeHexGrid,
    snrs: &[f32],
    secondary_snrs: Option<Vec<f32>>,
    params: &FoldGridParams<'_>,
) -> Option<FoldedNode> {
    let mut free_space_hexes = Vec::new();
    let mut unavailable_candidates = Vec::new();
    let mut reachable = Vec::new();

    params.visit(
        node,
        node_res_m,
        &node_grid.cells,
        Some(node_grid),
        snrs,
        |hex, free, snr| {
            if free {
                free_space_hexes.push(hex);
            }
            if let Some(snr) = snr {
                if snr == COVERAGE_UNAVAILABLE_OFFLINE {
                    unavailable_candidates.push(hex);
                } else if snr as f64 >= params.snr_threshold {
                    reachable.push((hex, snr));
                }
            }
        },
    )?;
    Some(FoldedNode {
        position,
        free_space_hexes,
        unavailable_candidates,
        reachable,
        secondary_snrs,
    })
}

impl FoldGridParams<'_> {
    /// A coarse map samples each node grid at the map cell center. Averaging
    /// source cells would count the same radio twice for redundancy. Preview
    /// cells are already clipped to the viewport and use the direct path.
    ///
    /// The callback streams fresh solves directly into the merged grid.
    /// Parallel cache readers collect the same events until fingerprint checks
    /// permit publication. Both paths share the free-space population baseline.
    pub(super) fn visit(
        &self,
        node: &ResolvedNodeProfile,
        node_res_m: f64,
        cells: &[(i32, i32, f64, f64)],
        grid: Option<&NodeHexGrid>,
        snrs: &[f32],
        mut emit: impl FnMut((i32, i32), bool, Option<f32>),
    ) -> Option<()> {
        if snrs.len() != cells.len() {
            return None;
        }
        let range_m = node.coverage_range_m.unwrap_or(self.global_range_m);
        let direct_grid = (node_res_m - self.hex_res_m).abs() <= f64::EPSILON;
        let (fs_src, fs_dst) = match self.mode {
            CoverageMode::TxCoverage => (node, self.test_node),
            CoverageMode::RxCoverage => (self.test_node, node),
            CoverageMode::TwoWayCoverage => unreachable!("handled by two-way runner"),
        };
        let free_space_budget = free_space_budget_db(fs_src, fs_dst, node.radio.mhz(self.freq_mhz));
        let fold_noise_at = |point| {
            (self.noise_at)(
                node.radio.mhz(self.freq_mhz),
                coverage_receiver_location(self.mode, node, self.test_node, point),
            )
        };
        let fixed_noise = (self.atmospheric_noise && self.mode == CoverageMode::RxCoverage)
            .then(|| fold_noise_at((node.lat, node.lon)));

        let mut sample = |q, r, lat, lon, direct_snr: Option<f32>| {
            let dist_m = crate::engine::terrain::haversine_distance_m(node.lat, node.lon, lat, lon);
            if dist_m > range_m {
                return;
            }
            let pattern_db = node.pattern_offset_db(crate::graph::models::bearing_deg(
                node.lat, node.lon, lat, lon,
            ));
            let mut free_space_snr = free_space_snr_db(free_space_budget, dist_m, pattern_db);
            if self.atmospheric_noise
                && let Some(reference) = fixed_noise.unwrap_or_else(|| fold_noise_at((lat, lon)))
            {
                free_space_snr += fs_dst.rx_sensitivity_dbm - reference;
            }

            let free = free_space_snr > self.snr_marginal
                || (self.is_study && free_space_snr >= self.snr_threshold);
            let snr = direct_snr.or_else(|| {
                let (nq, nr) =
                    crate::engine::site_finder::latlon_to_hex_global(lat, lon, node_res_m);
                snrs.get(grid?.index_of(nq, nr)?).copied()
            });
            let snr = if self.retain_paths {
                Some(
                    snr.filter(|value| value.is_finite())
                        .unwrap_or(COVERAGE_UNAVAILABLE_OFFLINE),
                )
            } else {
                snr
            };
            emit((q, r), free, snr);
        };
        if direct_grid {
            for (&(q, r, lat, lon), &snr) in cells.iter().zip(snrs) {
                if !(self.is_current)() {
                    return None;
                }
                sample(q, r, lat, lon, Some(snr));
            }
        } else {
            let window = GridWindow::new(node.lat, node.lon, range_m, self.hex_res_m, None)?;
            for q in window.columns {
                for r in window.rows.clone() {
                    if !(self.is_current)() {
                        return None;
                    }
                    let (lat, lon) =
                        crate::engine::site_finder::hex_to_latlon_global(q, r, self.hex_res_m);
                    sample(q, r, lat, lon, None);
                }
            }
        }
        Some(())
    }
}

/// Smallest center-to-corner hex radius supported by coverage calculations.
pub const MIN_COVERAGE_HEX_RADIUS_M: f64 = 1.0;

/// Area of a pointy-topped hexagon whose center-to-corner radius is 1.
pub const HEX_AREA_PER_RADIUS_SQUARED: f64 = 2.598_076;

/// Base cell budget for a full coverage grid, before mode-specific limits.
pub const FULL_COVERAGE_CELL_BUDGET: usize = 250_000;

/// Explicit headless runs remain in memory. This is a per-request limit on
/// estimated node-cells, including overlap, and on retained merged cells.
pub const MAX_HEADLESS_COVERAGE_CELLS: usize = 2_000_000;

/// Cell budget for each node's independently cached grid.
pub const MAX_HEXES_PER_NODE: f64 = FULL_COVERAGE_CELL_BUDGET as f64;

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
        requested_res_m.max(MIN_COVERAGE_HEX_RADIUS_M).max(floor),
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
        .max(MIN_COVERAGE_HEX_RADIUS_M)
        .max(floor)
        .max(coarsest_node_res_m)
}

/// Slider bounds for one radio using the default evaluation radius.
pub fn single_radio_hex_radius_bounds_m(range_m: f64) -> std::ops::RangeInclusive<f64> {
    let minimum = merged_grid_resolution_m(
        (2.0 * range_m).powi(2),
        MIN_COVERAGE_HEX_RADIUS_M,
        node_grid_resolution_m(range_m, MIN_COVERAGE_HEX_RADIUS_M).meters(),
        FULL_COVERAGE_CELL_BUDGET as f64,
    );
    hex_radius_bounds_m(range_m, minimum)
}

pub(super) fn hex_radius_bounds_m(range_m: f64, minimum_m: f64) -> std::ops::RangeInclusive<f64> {
    // The fixed global grid can stretch east-west by up to √2 on the ground.
    // Keep the nearest hex center within range when the map budget allows it.
    minimum_m..=(range_m * std::f64::consts::FRAC_1_SQRT_2).max(minimum_m)
}

/// Replay the same full two-way sizing rule without starting a solver.
pub(crate) fn two_way_radius_m(
    nodes: &[ResolvedNodeProfile],
    range_m: f64,
    requested_m: f64,
) -> f64 {
    coverage_grid_limits(
        nodes,
        range_m,
        crate::two_way_coverage::DIRECTIONAL_MERGE_MODE,
        false,
        None,
    )
    .min_map_radius_m
    .max(requested_m)
}

pub(super) struct CoverageGridLimits {
    pub(super) bounds: RasterBounds,
    pub(super) max_cells: f64,
    pub(super) min_node_radius_m: f64,
    pub(super) min_map_radius_m: f64,
}

pub(super) fn coverage_grid_limits(
    nodes: &[ResolvedNodeProfile],
    default_range_m: f64,
    merge_mode: CoverageMergeMode,
    is_preview: bool,
    visible_bounds: Option<(f64, f64, f64, f64)>,
) -> CoverageGridLimits {
    const METERS_PER_DEGREE: f64 = 111_320.0;
    let mut bounds = RasterBounds {
        west: 180.0,
        east: -180.0,
        south: 90.0,
        north: -90.0,
    };
    let mut max_range_m: f64 = 0.0;
    for node in nodes {
        let range = node.coverage_range_m.unwrap_or(default_range_m);
        max_range_m = max_range_m.max(range.abs());
        let lat_offset = range / METERS_PER_DEGREE;
        let lon_offset = range / (METERS_PER_DEGREE * node.lat.to_radians().cos());
        bounds.south = bounds.south.min(node.lat - lat_offset);
        bounds.north = bounds.north.max(node.lat + lat_offset);
        bounds.west = bounds.west.min(node.lon - lon_offset);
        bounds.east = bounds.east.max(node.lon + lon_offset);
    }
    if is_preview && let Some((west, south, east, north)) = visible_bounds {
        bounds.west = bounds.west.max(west);
        bounds.south = bounds.south.max(south);
        bounds.east = bounds.east.min(east);
        bounds.north = bounds.north.min(north);
    }

    // Size the cell budget using flat-earth distances at the first radio's latitude.
    let center_lat = nodes.first().map_or(0.0, |node| node.lat);
    let longitude_scale = METERS_PER_DEGREE * center_lat.to_radians().cos();
    let width_m = (bounds.east - bounds.west) * longitude_scale;
    let height_m = (bounds.north - bounds.south) * METERS_PER_DEGREE;
    let base_max_cells = if is_preview {
        3_000.0
    } else {
        FULL_COVERAGE_CELL_BUDGET as f64
    };
    // Comparison modes retain each site's margin per cell, so also bound their total.
    let max_cells = if matches!(
        merge_mode,
        CoverageMergeMode::BestUnit
            | CoverageMergeMode::Redundancy
            | CoverageMergeMode::UniqueCoverage
    ) {
        base_max_cells.min(MAX_RETAINED_COVERAGE_MARGINS / nodes.len().max(1) as f64)
    } else {
        base_max_cells
    };
    let min_node_radius_m = if is_preview {
        0.0
    } else {
        node_grid_resolution_m(max_range_m, MIN_COVERAGE_HEX_RADIUS_M).meters()
    };
    let min_map_radius_m = merged_grid_resolution_m(
        width_m * height_m,
        MIN_COVERAGE_HEX_RADIUS_M,
        min_node_radius_m,
        max_cells,
    );
    CoverageGridLimits {
        bounds,
        max_cells,
        min_node_radius_m,
        min_map_radius_m,
    }
}
