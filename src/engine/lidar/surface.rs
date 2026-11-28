//! Native Rust LiDAR point cloud reader and DSM/DTM surface rasterizer.
//!
//! Replaces the external PDAL runtime (`pdal.exe`) with a pure-Rust pipeline
//! using `las` / `laz` for decompression, `rayon` for parallel tile fetching,
//! and `tiff` for GeoTIFF raster output.
//!
//! # Coordinate reference systems
//!
//! Public LiDAR is never delivered in the local frame RidgeCast rasterizes
//! into. USGS 3DEP EPT is EPSG:3857; NOAA coastal surveys are commonly UTM.
//! Every point is therefore reprojected source CRS -> WGS84 -> [`LocalFrame`]
//! before binning. An unrecognized CRS is a hard error: silently treating
//! projected meters as degrees puts the whole acquisition outside the crop and
//! yields an empty raster indistinguishable from "this area has no LiDAR".

use super::{
    SurfaceError, SurfaceErrorCode, SurfaceResult, geometry,
    geometry::{LocalFrame, NODATA},
};

pub mod compiler;
pub(crate) mod encoding;
pub(crate) mod memory;
mod native;
pub(crate) mod remote_points;
pub mod runtime;

/// Which surface a pipeline produces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    /// Maximum first/surface returns: buildings and canopy tops.
    Dsm,
    /// Classified ground returns.
    Dtm,
}

use las::Reader;
use rayon::prelude::*;
use sha2::Digest;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

/// Nodes fetched per parallel batch. Bounds peak memory: only one batch of
/// decoded points is resident at a time.
const FETCH_BATCH: usize = 32;

/// Refuses to walk an unbounded slice of a national dataset. A corridor or node
/// blob cropped to the ground it needs runs to a few thousand nodes even at
/// link lengths of tens of kilometers.
///
/// Each request/acquisition owns this budget, including its additive ancestors.
/// Exceeding it relaxes the depth up to [`MAX_DEPTH_RELAXATION`] levels; a
/// transport union of independent selections never imposes another budget.
const MAX_NODES: usize = 4_096;

#[cfg(test)]
thread_local! {
    static DECODED_POINT_HIGH_WATER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_WORKING_LIMIT: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static TEST_CHUNK_POINTS: std::cell::Cell<usize> = const { std::cell::Cell::new(memory::CHUNK_POINTS) };
}

/// The hierarchy was intentionally made coarser to keep an EPT request within
/// [`MAX_NODES`].  This is recorded by the planning pass as well as reported
/// by an on-demand build, so it is visible before point-cloud downloads start.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NodeBudgetFallback {
    /// The depth needed to match the requested DSM cell size.
    pub requested_depth: u32,
    /// The deepest level that fit within the node budget.
    pub selected_depth: u32,
    /// The request had at least this many nodes before the walk stopped.
    pub requested_nodes_at_least: usize,
    /// Nodes in the selected, coarser hierarchy walk.
    pub selected_nodes: usize,
    /// Approximate EPT source spacing at the requested depth, in local meters.
    pub requested_spacing_m: f64,
    /// Approximate EPT source spacing at the selected depth, in local meters.
    pub selected_spacing_m: f64,
}

/// Tiles selected for a planned download, plus any quality reduction needed
/// to make the hierarchy walk bounded.
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedTiles {
    pub tiles: Vec<PlannedTile>,
    pub budget_fallback: Option<NodeBudgetFallback>,
    pub detail: SourceDetail,
    pub(crate) base_url: String,
    /// Frozen transport choices; canonical dataset/dependency identities stay unchanged.
    asset_mirrors: Option<Vec<crate::engine::geodata_sources::MirrorEndpoint>>,
    frame: LocalFrame,
    rings: Vec<Vec<(f64, f64)>>,
    crops: Vec<(f64, f64, f64, f64)>,
    crs: SourceCrs,
    vertical_scale_m: f64,
    integrity: [u8; 32],
}

impl PlannedTiles {
    /// Owned heap bytes (allocator capacities) for memory-budget accounting.
    pub(crate) fn retained_bytes(&self) -> u64 {
        (std::mem::size_of::<Self>()
            + 2 * std::mem::size_of::<usize>()
            + self.tiles.capacity() * std::mem::size_of::<PlannedTile>()
            + self
                .tiles
                .iter()
                .map(|tile| tile.key.capacity())
                .sum::<usize>()
            + self.base_url.capacity()
            + self.asset_mirrors.as_ref().map_or(0, |mirrors| {
                mirrors.capacity()
                    * std::mem::size_of::<crate::engine::geodata_sources::MirrorEndpoint>()
                    + mirrors
                        .iter()
                        .map(|m| m.label.capacity() + m.url_template.capacity())
                        .sum::<usize>()
            })
            + self.detail.dataset.capacity()
            + self.rings.capacity() * std::mem::size_of::<Vec<(f64, f64)>>()
            + self
                .rings
                .iter()
                .map(|ring| ring.capacity() * std::mem::size_of::<(f64, f64)>())
                .sum::<usize>()
            + self.crops.capacity() * std::mem::size_of::<(f64, f64, f64, f64)>()) as u64
    }
    /// Re-checks a frozen selection before it is used: sane sizes, parseable node keys, finite
    /// bounds, and a digest of tiles/detail/fallback matching the one taken at planning time.
    fn validate_integrity(&self) -> SurfaceResult<()> {
        if self.tiles.len() > MAX_NODES
            || !self.vertical_scale_m.is_finite()
            || self.vertical_scale_m <= 0.0
            || !self.detail.valid()
            || self.tiles.iter().any(|tile| {
                tile.key.len() > 64
                    || EptNode::parse(&tile.key).is_none()
                    || ![tile.bounds.0, tile.bounds.1, tile.bounds.2, tile.bounds.3]
                        .iter()
                        .all(|v| v.is_finite())
            })
        {
            return Err(geometry::invalid_geometry("invalid frozen EPT selection"));
        }
        let actual = crate::engine::coverage_cache::stable_digest(&(
            &self.tiles,
            &self.detail,
            &self.budget_fallback,
            &self.asset_mirrors,
            self.vertical_scale_m,
        ));
        if actual != self.integrity {
            return Err(geometry::invalid_geometry(
                "the frozen EPT selection was modified",
            ));
        }
        Ok(())
    }
}

/// Output grid spacing and nominal EPT input detail are distinct quantities.
/// The digest binds validated metadata, exact geometry and additive dependencies.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SourceDetail {
    /// 64-hex-digit digest identifying the dataset (checked by `valid`).
    pub dataset: String,
    pub requested_grid_spacing_m: f64,
    pub requested_depth: u32,
    pub selected_depth: u32,
    pub requested_source_spacing_m: f64,
    pub selected_source_spacing_m: f64,
    pub selected_nodes: usize,
    /// Finest populated additive node actually present, distinct from the depth cap.
    pub deepest_populated_depth: Option<u32>,
    pub finest_populated_spacing_m: Option<f64>,
    pub maximum_depth_limited: bool,
    pub budget_fallback: Option<NodeBudgetFallback>,
    pub dependency_digest: [u8; 32],
}
impl SourceDetail {
    /// Consistency check for detail read back from a manifest or cache. Spacing doubles per
    /// octree level, so spacing ratios must equal 2^(depth difference).
    pub(crate) fn valid(&self) -> bool {
        self.requested_depth <= 21
            && self.selected_depth <= self.requested_depth
            && self.requested_depth - self.selected_depth <= MAX_DEPTH_RELAXATION
            && self.selected_nodes <= MAX_NODES
            && self.dataset.len() == 64
            && self.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            && match (
                self.deepest_populated_depth,
                self.finest_populated_spacing_m,
            ) {
                (None, None) => self.selected_nodes == 0,
                (Some(depth), Some(spacing)) => {
                    self.selected_nodes > 0
                        && depth <= self.selected_depth
                        && spacing.is_finite()
                        && spacing > 0.0
                        && (spacing / self.selected_source_spacing_m
                            - 2_f64.powi((self.selected_depth - depth) as i32))
                        .abs()
                            < 1e-6
                }
                _ => false,
            }
            && [
                self.requested_grid_spacing_m,
                self.requested_source_spacing_m,
                self.selected_source_spacing_m,
            ]
            .iter()
            .all(|v| v.is_finite() && *v > 0.0)
            && (self.selected_source_spacing_m / self.requested_source_spacing_m
                - 2_f64.powi((self.requested_depth - self.selected_depth) as i32))
            .abs()
                < 1e-6
            && self.budget_fallback.is_some() == (self.selected_depth < self.requested_depth)
            && self.budget_fallback.as_ref().is_none_or(|b| {
                b.requested_depth == self.requested_depth
                    && b.selected_depth == self.selected_depth
                    && b.selected_nodes == self.selected_nodes
                    && b.requested_nodes_at_least > MAX_NODES
                    && b.requested_spacing_m == self.requested_source_spacing_m
                    && b.selected_spacing_m == self.selected_source_spacing_m
            })
    }
}

/// Largest ground-return void bridged by directional interpolation. This is
/// wide enough for a warehouse roof but bounded so sparse ground coverage
/// cannot drive interpolation across an arbitrarily large region.
const MAX_DTM_GAP_SPAN_M: f64 = 300.0;

// ---------------------------------------------------------------------------
// Coordinate reference systems
// ---------------------------------------------------------------------------

/// The horizontal CRS a LiDAR source delivers coordinates in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum SourceCrs {
    /// EPSG:4326 — already geographic degrees.
    Wgs84,
    /// EPSG:3857 and its historical aliases. The USGS 3DEP public EPT bucket.
    WebMercator,
    /// EPSG:326xx (north) / 327xx (south).
    Utm { zone: u8, north: bool },
    /// Other supported EPSG horizontal definitions, including NAD83 State Plane feet.
    Epsg(u32),
}

const WGS84_A: f64 = 6_378_137.0;
const WGS84_F: f64 = 1.0 / 298.257_223_563;

impl SourceCrs {
    /// `None` for any EPSG code outside the supported set; callers must treat that as a hard
    /// error (see the module docs), not guess a CRS.
    pub fn from_epsg(code: u32) -> Option<Self> {
        match code {
            4326 => Some(Self::Wgs84),
            // 3785 and 900913 are pre-standard aliases still present in older
            // survey metadata; they describe the same projection as 3857.
            3857 | 3785 | 900_913 | 102_100 | 102_113 => Some(Self::WebMercator),
            32_601..=32_660 => Some(Self::Utm {
                zone: (code - 32_600) as u8,
                north: true,
            }),
            32_701..=32_760 => Some(Self::Utm {
                zone: (code - 32_700) as u8,
                north: false,
            }),
            _ => super::remote::crs::Transform::new(code)
                .ok()
                .map(|_| Self::Epsg(code)),
        }
    }

    /// Converts one source coordinate to `(latitude, longitude)` in degrees.
    pub fn to_wgs84(self, x: f64, y: f64) -> (f64, f64) {
        match self {
            Self::Wgs84 => (y, x),
            Self::WebMercator => {
                let lon = (x / WGS84_A).to_degrees();
                let lat =
                    (2.0 * (y / WGS84_A).exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees();
                (lat, lon)
            }
            Self::Utm { zone, north } => utm_to_wgs84(x, y, zone, north),
            Self::Epsg(code) => super::remote::crs::cached_to_wgs84(code, x, y)
                .map(|(lon, lat)| (lat, lon))
                .unwrap_or((f64::NAN, f64::NAN)),
        }
    }
}

/// Snyder's inverse transverse Mercator series on the WGS84 ellipsoid, which
/// stays well under a centimeter anywhere inside a UTM zone's valid extent.
///
/// Returns `(latitude, longitude)` degrees. Southern-zone northings carry the 10,000 km false
/// northing; both hemispheres carry the 500 km false easting.
fn utm_to_wgs84(easting: f64, northing: f64, zone: u8, north: bool) -> (f64, f64) {
    const K0: f64 = 0.9996;
    let e2 = WGS84_F * (2.0 - WGS84_F);
    let ep2 = e2 / (1.0 - e2);

    let x = easting - 500_000.0;
    let y = if north {
        northing
    } else {
        northing - 10_000_000.0
    };

    let m = y / K0;
    let e1 = (1.0 - (1.0 - e2).sqrt()) / (1.0 + (1.0 - e2).sqrt());
    let mu = m / (WGS84_A * (1.0 - e2 / 4.0 - 3.0 * e2 * e2 / 64.0 - 5.0 * e2.powi(3) / 256.0));
    let phi1 = mu
        + (3.0 * e1 / 2.0 - 27.0 * e1.powi(3) / 32.0) * (2.0 * mu).sin()
        + (21.0 * e1 * e1 / 16.0 - 55.0 * e1.powi(4) / 32.0) * (4.0 * mu).sin()
        + (151.0 * e1.powi(3) / 96.0) * (6.0 * mu).sin()
        + (1097.0 * e1.powi(4) / 512.0) * (8.0 * mu).sin();

    let (sin_phi1, cos_phi1) = phi1.sin_cos();
    let tan_phi1 = sin_phi1 / cos_phi1;
    let c1 = ep2 * cos_phi1 * cos_phi1;
    let t1 = tan_phi1 * tan_phi1;
    let sqrt_term = (1.0 - e2 * sin_phi1 * sin_phi1).sqrt();
    let n1 = WGS84_A / sqrt_term;
    let r1 = WGS84_A * (1.0 - e2) / sqrt_term.powi(3);
    let d = x / (n1 * K0);

    let lat = phi1
        - (n1 * tan_phi1 / r1)
            * (d * d / 2.0
                - (5.0 + 3.0 * t1 + 10.0 * c1 - 4.0 * c1 * c1 - 9.0 * ep2) * d.powi(4) / 24.0
                + (61.0 + 90.0 * t1 + 298.0 * c1 + 45.0 * t1 * t1 - 252.0 * ep2 - 3.0 * c1 * c1)
                    * d.powi(6)
                    / 720.0);
    let lon = (d - (1.0 + 2.0 * t1 + c1) * d.powi(3) / 6.0
        + (5.0 - 2.0 * c1 + 28.0 * t1 - 3.0 * c1 * c1 + 8.0 * ep2 + 24.0 * t1 * t1) * d.powi(5)
            / 120.0)
        / cos_phi1;

    let central_meridian = (zone as f64 - 1.0) * 6.0 - 180.0 + 3.0;
    (lat.to_degrees(), central_meridian + lon.to_degrees())
}

// ---------------------------------------------------------------------------
// Raster
// ---------------------------------------------------------------------------

/// Extracted raster surface in memory. `min_x` / `max_y` address the upper-left
/// crop corner. Binning uses half-open cells measured inward from this corner.
#[derive(Clone, Debug)]
pub struct SurfaceRaster {
    pub min_x: f64,
    pub max_y: f64,
    pub width: usize,
    pub height: usize,
    pub resolution_m: f64,
    pub data: Vec<f32>,
}

impl SurfaceRaster {
    /// A `NODATA`-filled raster over the given local-frame crop, in metres. Fails with
    /// `SurfaceTooLarge` rather than aborting when the dimensions or allocation are too big.
    fn try_new(
        min_x: f64,
        max_x: f64,
        min_y: f64,
        max_y: f64,
        resolution_m: f64,
    ) -> SurfaceResult<Self> {
        let (width, height, cells) = raster_dimensions((min_x, max_x, min_y, max_y), resolution_m)?;
        let mut data = Vec::new();
        data.try_reserve_exact(cells).map_err(|error| {
            SurfaceError::new(
                SurfaceErrorCode::SurfaceTooLarge,
                format!("could not allocate a {width}x{height} LiDAR raster: {error}"),
            )
        })?;
        data.resize(cells, NODATA);
        Ok(Self {
            min_x,
            max_y,
            width,
            height,
            resolution_m,
            data,
        })
    }

    #[cfg(test)]
    pub fn new(min_x: f64, max_x: f64, min_y: f64, max_y: f64, resolution_m: f64) -> Self {
        Self::try_new(min_x, max_x, min_y, max_y, resolution_m)
            .expect("test raster dimensions should be valid")
    }

    /// Row-major index; row 0 is the north (`max_y`) edge. Does not bounds-check.
    #[inline]
    pub fn index(&self, col: usize, row: usize) -> usize {
        row * self.width + col
    }

    /// Cell value, or `None` where nothing was measured.
    #[inline]
    fn measured(&self, col: usize, row: usize) -> Option<f32> {
        if col >= self.width || row >= self.height {
            return None;
        }
        let value = self.data[self.index(col, row)];
        (value != NODATA && value.is_finite()).then_some(value)
    }

    /// Averages this raster down by [`geometry::GROUND_DECIMATION`].
    ///
    /// Averaging rather than sampling because a decimated cell stands for the
    /// whole block it covers; taking one corner of an 8x8 block would put a
    /// bump in the ground wherever that corner landed on a ditch or a berm.
    /// Blocks with no measured cell at all stay [`NODATA`].
    #[cfg(test)]
    pub fn decimated(&self) -> Self {
        self.try_decimated().expect("valid test raster")
    }

    /// Non-cancellable [`Self::try_decimated_cancellable`].
    pub fn try_decimated(&self) -> SurfaceResult<Self> {
        self.try_decimated_cancellable(&AtomicBool::new(false))
    }

    /// Block-averages by [`geometry::GROUND_DECIMATION`] (see the test-only `decimated` for
    /// why averaging). Checks `cancel` every 16 output rows.
    pub fn try_decimated_cancellable(&self, cancel: &AtomicBool) -> SurfaceResult<Self> {
        use super::geometry::GROUND_DECIMATION as STEP;
        let width = self.width.div_ceil(STEP).max(1);
        let height = self.height.div_ceil(STEP).max(1);
        let mut data = Vec::new();
        data.try_reserve_exact(
            width
                .checked_mul(height)
                .ok_or_else(|| memory::too_large("decimated raster size overflowed"))?,
        )
        .map_err(|e| memory::too_large(e.to_string()))?;
        for row in 0..height {
            if row.is_multiple_of(16) && cancel.load(Ordering::Relaxed) {
                return Err(SurfaceError::canceled());
            }
            for col in 0..width {
                let mut total = 0.0_f64;
                let mut count = 0_u32;
                for offset_row in 0..STEP {
                    for offset_col in 0..STEP {
                        if let Some(value) =
                            self.measured(col * STEP + offset_col, row * STEP + offset_row)
                        {
                            total += value as f64;
                            count += 1;
                        }
                    }
                }
                data.push(if count == 0 {
                    NODATA
                } else {
                    (total / count as f64) as f32
                });
            }
        }
        Ok(Self {
            // The corner is unchanged: a block starts where the cells it
            // covers start, and `min_x`/`max_y` address the corner rather than
            // the first cell center.
            min_x: self.min_x,
            max_y: self.max_y,
            width,
            height,
            resolution_m: self.resolution_m * STEP as f64,
            data,
        })
    }

    /// Cell accessors. Production code writes through `ingest` and reads the
    /// finished raster through the GeoTIFF; these exist so tests can build and
    /// inspect a raster directly.
    #[cfg(test)]
    #[inline]
    pub fn get(&self, col: usize, row: usize) -> f32 {
        if col < self.width && row < self.height {
            self.data[self.index(col, row)]
        } else {
            NODATA
        }
    }

    #[cfg(test)]
    #[inline]
    pub fn set(&mut self, col: usize, row: usize, val: f32) {
        if col < self.width && row < self.height {
            let idx = self.index(col, row);
            self.data[idx] = val;
        }
    }

    /// Ingests a single local-frame 3D point into the raster cell.
    ///
    /// DSM keeps the highest z per cell, DTM the lowest. Points west or north of the crop are
    /// rejected before the unsigned cast, which would otherwise saturate them into column/row 0.
    pub fn update_point(&mut self, x: f64, y: f64, z: f64, surface: Surface) {
        if x < self.min_x || y > self.max_y {
            return;
        }
        let col = ((x - self.min_x) / self.resolution_m) as usize;
        let row = ((self.max_y - y) / self.resolution_m) as usize;

        if col >= self.width || row >= self.height {
            return;
        }

        let idx = self.index(col, row);
        let current = self.data[idx];
        let z_f32 = z as f32;

        match surface {
            Surface::Dsm => {
                if current == NODATA || z_f32 > current {
                    self.data[idx] = z_f32;
                }
            }
            Surface::Dtm => {
                if current == NODATA || z_f32 < current {
                    self.data[idx] = z_f32;
                }
            }
        }
    }

    /// Cells holding a measurement or fill, i.e. not `NODATA`.
    pub fn filled_cells(&self) -> usize {
        self.data.iter().filter(|value| **value != NODATA).count()
    }

    /// Fills gaps with a focal average over a `radius_cells` window, repeated
    /// `passes` times so a wider void closes from its edges inward.
    ///
    /// Ground returns under dense canopy are sparse, so a DTM needs more
    /// aggressive filling than a DSM: a cell holding a DSM sample but no DTM
    /// sample yields no obstruction height at all.
    pub fn fill_gaps(&mut self, radius_cells: usize, passes: usize) -> SurfaceResult<()> {
        self.fill_gaps_with_support(radius_cells, passes, None)
    }

    fn fill_gaps_with_support(
        &mut self,
        radius_cells: usize,
        passes: usize,
        support: Option<(&mut geometry::SupportRaster, Surface)>,
    ) -> SurfaceResult<()> {
        self.fill_gaps_with_support_cancellable(
            radius_cells,
            passes,
            support,
            &AtomicBool::new(false),
        )
    }

    /// Focal fill that optionally carries per-cell support evidence alongside the values.
    /// Each pass reads a snapshot, so within a pass a filled cell never feeds its neighbours;
    /// that keeps rows independent for rayon. Stops early once no `NODATA` remains.
    /// Cancellation is polled per pass and per row, and a canceled run returns `Canceled`
    /// with the raster partially filled.
    fn fill_gaps_with_support_cancellable(
        &mut self,
        radius_cells: usize,
        passes: usize,
        mut support: Option<(&mut geometry::SupportRaster, Surface)>,
        cancel: &AtomicBool,
    ) -> SurfaceResult<()> {
        let _timing = compiler::span(compiler::BuildStage::Fill, 0, self.data.len() as u64);
        if radius_cells == 0 {
            return Ok(());
        }
        let rad = radius_cells as isize;
        let (width, height) = (self.width, self.height);
        let task_cancel = crate::engine::download_tracker::current_task_cancellation();
        for _ in 0..passes {
            if cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
            {
                return Err(SurfaceError::canceled());
            }
            if !self.data.contains(&NODATA) {
                return Ok(());
            }
            let scratch = try_clone_slice(&self.data)?;
            let evidence = support
                .as_ref()
                .map(|(raster, _)| try_clone_slice(&raster.cells))
                .transpose()?;
            let is_ground = support
                .as_ref()
                .is_some_and(|(_, kind)| *kind == Surface::Dtm);
            let resolution_m = self.resolution_m;
            // Every output row reads only `scratch`, so rows are independent.
            let fill_row =
                |row: usize,
                 output: &mut [f32],
                 mut output_evidence: Option<&mut [geometry::CellSupport]>| {
                    // The task flag's value 1 means "still running"; anything else is canceled.
                    if cancel.load(Ordering::Relaxed)
                        || task_cancel
                            .as_ref()
                            .is_some_and(|flag| flag.load(Ordering::Relaxed) != 1)
                    {
                        return;
                    }
                    for (col, cell) in output.iter_mut().enumerate() {
                        if *cell != NODATA {
                            continue;
                        }
                        let mut sum = 0.0f64;
                        let mut count = 0usize;
                        let mut sources = geometry::SupportAccumulator::default();
                        for dy in -rad..=rad {
                            let r = row as isize + dy;
                            if r < 0 || r >= height as isize {
                                continue;
                            }
                            for dx in -rad..=rad {
                                let c = col as isize + dx;
                                if c < 0 || c >= width as isize {
                                    continue;
                                }
                                let val = scratch[r as usize * width + c as usize];
                                if val != NODATA {
                                    sum += val as f64;
                                    count += 1;
                                    if let Some(evidence) = &evidence {
                                        sources.include(
                                            evidence[r as usize * width + c as usize],
                                            is_ground,
                                            (dx as f64).hypot(dy as f64) * resolution_m,
                                        );
                                    }
                                }
                            }
                        }
                        if count > 0 {
                            *cell = (sum / count as f64) as f32;
                            if let Some(evidence) = &mut output_evidence {
                                sources.apply(&mut evidence[col], is_ground, false);
                            }
                        }
                    }
                };
            if let Some((raster, _)) = &mut support {
                self.data
                    .par_chunks_mut(width)
                    .zip(raster.cells.par_chunks_mut(width))
                    .enumerate()
                    .for_each(|(row, (output, evidence))| fill_row(row, output, Some(evidence)));
            } else {
                self.data
                    .par_chunks_mut(width)
                    .enumerate()
                    .for_each(|(row, output)| fill_row(row, output, None));
            }
        }
        if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active()
        {
            return Err(SurfaceError::canceled());
        }
        Ok(())
    }

    /// Interpolates NoData runs bracketed by available values on a row and/or
    /// column. Unlike repeated focal filling, this crosses a large building in
    /// one pass and produces the ground plane needed beneath its roof.
    ///
    /// A directional estimate is skipped when its run reaches that axis's edge
    /// or exceeds `max_span_cells`. Where both directions are available their
    /// estimates are averaged, which reproduces a planar slope exactly and
    /// avoids favoring the raster orientation. Endpoints may already be focal
    /// estimates; tracked finishing retains their inherited support distances.
    #[cfg(test)]
    fn interpolate_enclosed_gaps(&mut self, max_span_cells: usize) -> SurfaceResult<()> {
        self.interpolate_enclosed_gaps_with_support(max_span_cells, None)
    }

    #[cfg(test)]
    fn interpolate_enclosed_gaps_with_support(
        &mut self,
        max_span_cells: usize,
        support: Option<&mut geometry::SupportRaster>,
    ) -> SurfaceResult<()> {
        self.interpolate_enclosed_gaps_with_support_cancellable(
            max_span_cells,
            support,
            &AtomicBool::new(false),
        )
    }
    fn interpolate_enclosed_gaps_with_support_cancellable(
        &mut self,
        max_span_cells: usize,
        mut support: Option<&mut geometry::SupportRaster>,
        cancel: &AtomicBool,
    ) -> SurfaceResult<()> {
        let _timing = compiler::span(compiler::BuildStage::Fill, 0, self.data.len() as u64);
        if max_span_cells == 0 || !self.data.contains(&NODATA) {
            return Ok(());
        }
        let mut sums = try_filled_vec(self.data.len(), 0.0f64)?;
        let mut counts = try_filled_vec(self.data.len(), 0u8)?;
        let mut evidence = support
            .as_ref()
            .map(|_| try_filled_vec(self.data.len(), geometry::SupportAccumulator::default()))
            .transpose()?;

        for row in 0..self.height {
            if cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
            {
                return Err(SurfaceError::canceled());
            }
            let row_start = row * self.width;
            let mut column = 0;
            while column < self.width {
                if self.data[row_start + column] != NODATA {
                    column += 1;
                    continue;
                }
                let gap_start = column;
                while column < self.width && self.data[row_start + column] == NODATA {
                    column += 1;
                }
                if gap_start == 0 || column == self.width {
                    continue;
                }
                let left = gap_start - 1;
                let right = column;
                let span = right - left;
                if span > max_span_cells + 1 {
                    continue;
                }
                let left_value = f64::from(self.data[row_start + left]);
                let right_value = f64::from(self.data[row_start + right]);
                for target in gap_start..right {
                    let fraction = (target - left) as f64 / span as f64;
                    let index = row_start + target;
                    sums[index] += left_value + (right_value - left_value) * fraction;
                    counts[index] += 1;
                    if let (Some(evidence), Some(support)) = (&mut evidence, &support) {
                        evidence[index].include(
                            support.cells[row_start + left],
                            true,
                            (target - left) as f64 * self.resolution_m,
                        );
                        evidence[index].include(
                            support.cells[row_start + right],
                            true,
                            (right - target) as f64 * self.resolution_m,
                        );
                    }
                }
            }
        }

        for column in 0..self.width {
            if cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
            {
                return Err(SurfaceError::canceled());
            }
            let mut row = 0;
            while row < self.height {
                if self.data[row * self.width + column] != NODATA {
                    row += 1;
                    continue;
                }
                let gap_start = row;
                while row < self.height && self.data[row * self.width + column] == NODATA {
                    row += 1;
                }
                if gap_start == 0 || row == self.height {
                    continue;
                }
                let above = gap_start - 1;
                let below = row;
                let span = below - above;
                if span > max_span_cells + 1 {
                    continue;
                }
                let above_value = f64::from(self.data[above * self.width + column]);
                let below_value = f64::from(self.data[below * self.width + column]);
                for target in gap_start..below {
                    let fraction = (target - above) as f64 / span as f64;
                    let index = target * self.width + column;
                    sums[index] += above_value + (below_value - above_value) * fraction;
                    counts[index] += 1;
                    if let (Some(evidence), Some(support)) = (&mut evidence, &support) {
                        evidence[index].include(
                            support.cells[above * self.width + column],
                            true,
                            (target - above) as f64 * self.resolution_m,
                        );
                        evidence[index].include(
                            support.cells[below * self.width + column],
                            true,
                            (below - target) as f64 * self.resolution_m,
                        );
                    }
                }
            }
        }

        for (index, count) in counts.into_iter().enumerate() {
            if index.is_multiple_of(4096)
                && (cancel.load(Ordering::Relaxed)
                    || !crate::engine::download_tracker::current_task_active())
            {
                return Err(SurfaceError::canceled());
            }
            if count > 0 {
                self.data[index] = (sums[index] / f64::from(count)) as f32;
                if let (Some(evidence), Some(support)) = (&evidence, &mut support) {
                    evidence[index].apply(&mut support.cells[index], true, true);
                }
            }
        }
        Ok(())
    }
}

/// `vec![value; len]` that reports allocation failure as `SurfaceTooLarge` instead of aborting.
pub(super) fn try_filled_vec<T: Copy>(len: usize, value: T) -> SurfaceResult<Vec<T>> {
    let mut values = Vec::new();
    values.try_reserve_exact(len).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            format!("could not allocate LiDAR finishing scratch: {error}"),
        )
    })?;
    values.resize(len, value);
    Ok(values)
}

/// Fallible `slice.to_vec()`: `SurfaceTooLarge` on allocation failure rather than an abort.
fn try_clone_slice<T: Copy>(slice: &[T]) -> SurfaceResult<Vec<T>> {
    let mut copy = Vec::new();
    copy.try_reserve_exact(slice.len()).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            format!("could not allocate LiDAR finishing scratch: {error}"),
        )
    })?;
    copy.extend_from_slice(slice);
    Ok(copy)
}

/// Gap-fill effort per surface as `(radius_cells, passes)`. A DSM is dense by construction; a
/// ground-only DTM is not.
fn fill_plan(surface: Surface) -> (usize, usize) {
    match surface {
        Surface::Dsm => (2, 1),
        Surface::Dtm => (4, 3),
    }
}

// ---------------------------------------------------------------------------
// Point decoding
// ---------------------------------------------------------------------------

/// One accepted return: local-frame position plus its ASPRS classification.
///
/// The class is retained rather than reduced to a ground flag because two
/// products need it. A DTM is separated from a DSM by the ground class alone;
/// the diagnostic return ratio additionally distinguishes bare-surface returns
/// from other accepted returns.
#[derive(Clone, Copy)]
struct DecodedPoint {
    x: f64,
    y: f64,
    z: f64,
    class: u8,
}

impl DecodedPoint {
    /// ASPRS class 2. A DTM is bare earth, which is exactly this.
    #[inline]
    const fn is_ground(self) -> bool {
        self.class == GROUND_CLASS
    }

    /// A return that reached a surface nothing is standing on.
    ///
    /// Water joins ground here because a return off a lake is a return that
    /// met no clutter — counting it as canopy would make open water read as
    /// solid. It is deliberately not part of [`Self::is_ground`]: water is not
    /// bare earth and must not be binned into a terrain model.
    #[inline]
    const fn is_bare_surface(self) -> bool {
        self.class == GROUND_CLASS || self.class == WATER_CLASS
    }
}

/// ASPRS classification for bare earth.
const GROUND_CLASS: u8 = 2;

/// ASPRS classification for water.
const WATER_CLASS: u8 = 9;

/// Reads points from a LAS/LAZ reader, reprojects them into the local frame,
/// and keeps those that fall inside both the requested polygon and any of
/// `crops`. EPT nodes are rectangular downloads, but the polygon prevents
/// points outside a narrow corridor from populating the displayed surface.
///
/// Both surfaces come out of a single decode. A DSM pass and a DTM pass over
/// the same acquisition would otherwise download and decompress every tile
/// twice for one link.
#[cfg(test)]
fn decode_points(
    reader: &mut impl native::PointStream,
    frame: &LocalFrame,
    crs: SourceCrs,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
) -> SurfaceResult<Vec<DecodedPoint>> {
    let mut points = Vec::new();
    decode_point_chunks(
        reader,
        DecodeArea {
            frame,
            crs,
            rings,
            crops,
        },
        &AtomicBool::new(false),
        |chunk| {
            points
                .try_reserve(chunk.len())
                .map_err(|e| memory::too_large(e.to_string()))?;
            points.extend_from_slice(chunk);
            Ok(())
        },
    )?;
    Ok(points)
}

/// Where decoded points are kept: inside `rings` and any of `crops`, in `frame` coordinates.
/// `crs` is the source file's CRS.
struct DecodeArea<'a> {
    frame: &'a LocalFrame,
    crs: SourceCrs,
    rings: &'a [Vec<(f64, f64)>],
    crops: &'a [(f64, f64, f64, f64)],
}

/// Streams points from `reader`, filters and reprojects them (see [`DecodeArea`]), and hands
/// them to `consume` in chunks of at most `memory::CHUNK_POINTS`. Projection
/// batches and eligible codec waves are admitted before allocation, keeping
/// decoded working storage within the memory allowance. Returns the count accepted.
///
/// Errors if the file ends short of its declared record count (a truncated download), and polls
/// cancellation every 1024 records in serial readers and at admitted codec-batch
/// boundaries for parallel LAZ. Projection and publication also poll cancellation.
/// An error from `consume` aborts the decode.
fn decode_point_chunks(
    reader: &mut impl native::PointStream,
    area: DecodeArea<'_>,
    cancel: &AtomicBool,
    consume: impl FnMut(&[DecodedPoint]) -> SurfaceResult<()>,
) -> SurfaceResult<u64> {
    decode_point_chunks_scaled(reader, area, 1.0, cancel, consume)
}
fn decode_point_chunks_scaled(
    reader: &mut impl native::PointStream,
    area: DecodeArea<'_>,
    vertical_scale_m: f64,
    cancel: &AtomicBool,
    mut consume: impl FnMut(&[DecodedPoint]) -> SurfaceResult<()>,
) -> SurfaceResult<u64> {
    if !vertical_scale_m.is_finite() || vertical_scale_m <= 0.0 {
        return Err(SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            "invalid LiDAR elevation scale",
        ));
    }
    let _timing = compiler::span(
        compiler::BuildStage::DecodeProject,
        0,
        reader.header().number_of_points(),
    );
    let DecodeArea {
        frame,
        crs,
        rings,
        crops,
    } = area;
    let expected = reader.header().number_of_points();
    memory::admit_bytes(reader.decode_bytes())?;
    let mut records = 0u64;
    let mut accepted = 0u64;
    let mut points = Vec::new();
    let mut input = Vec::new();
    input
        .try_reserve_exact(reader.batch_points())
        .map_err(|e| {
            memory::too_large(format!("could not allocate native projection batch: {e}"))
        })?;
    let chunk_points = memory::CHUNK_POINTS;
    #[cfg(test)]
    let chunk_points = TEST_CHUNK_POINTS.with(|size| size.get().clamp(1, chunk_points));
    points
        .try_reserve_exact(chunk_points)
        .map_err(|e| memory::too_large(format!("could not allocate native point chunk: {e}")))?;

    loop {
        reader.read_batch(&mut input, cancel)?;
        if input.is_empty() {
            break;
        }
        records += input.len() as u64;
        let task = crate::engine::download_tracker::current_task_cancellation();
        let mut project = || {
            input
                .par_iter_mut()
                .enumerate()
                .try_for_each(|(index, point)| {
                    if index.is_multiple_of(1024)
                        && (cancel.load(Ordering::Relaxed)
                            || task
                                .as_ref()
                                .is_some_and(|flag| flag.load(Ordering::Relaxed) != 1))
                    {
                        return Err(SurfaceError::canceled());
                    }

                    // Withheld returns are unusable independently of their classification.
                    // Noise classes 7/18 are likewise neither terrain nor clutter. Reject
                    // invalid source values before projection and before any surface or
                    // diagnostic tally can see them; elevations are ultimately stored as f32.
                    // The numeric missing marker has no observed-value representation,
                    // including finite f64 elevations that round to it during storage.
                    let class = point.class;
                    let z = point.z * vertical_scale_m;
                    let raster_z = z as f32;
                    if !point.usable
                        || class == 7
                        || class == 18
                        || !point.x.is_finite()
                        || !point.y.is_finite()
                        || !raster_z.is_finite()
                        || raster_z == NODATA
                    {
                        point.usable = false;
                        return Ok(());
                    }

                    let (lat, lon) = crs.to_wgs84(point.x, point.y);
                    // In addition to rejecting failed inverse projections, bounding degrees
                    // keeps malformed longitudes out of LocalFrame's iterative wrapping.
                    // A finite Mercator northing cannot reach either pole.
                    // Extreme values can nevertheless round/overflow to +/-90.
                    if !(-90.0..=90.0).contains(&lat)
                        || !(-180.0..=180.0).contains(&lon)
                        || (crs == SourceCrs::WebMercator && lat.abs() == 90.0)
                    {
                        point.usable = false;
                        return Ok(());
                    }
                    let (x, y) = frame.forward(lat, lon);
                    // Rectangle test before the costlier ring test.
                    if !crops.iter().any(|&(min_x, max_x, min_y, max_y)| {
                        x >= min_x && x <= max_x && y >= min_y && y <= max_y
                    }) {
                        point.usable = false;
                        return Ok(());
                    }
                    if !rings
                        .iter()
                        .any(|ring| geometry::point_in_ring(ring, (x, y)))
                    {
                        point.usable = false;
                        return Ok(());
                    }
                    point.x = x;
                    point.y = y;
                    point.z = z;
                    Ok(())
                })
        };
        if runtime::in_cpu_pool() {
            project()?;
        } else {
            runtime::install(cancel, project)?;
        }
        // Publish on the owning worker in original source order, preserving
        // exact accepted-point chunk boundaries regardless of codec batch size.
        for point in input.iter().filter(|point| point.usable) {
            points.push(DecodedPoint {
                x: point.x,
                y: point.y,
                z: point.z,
                class: point.class,
            });
            #[cfg(test)]
            DECODED_POINT_HIGH_WATER.with(|mark| mark.set(mark.get().max(points.len())));
            accepted += 1;
            if points.len() == chunk_points {
                consume(&points)?;
                points.clear();
                if cancel.load(Ordering::Relaxed)
                    || !crate::engine::download_tracker::current_task_active()
                {
                    return Err(SurfaceError::canceled());
                }
            }
        }
    }

    if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active() {
        return Err(SurfaceError::canceled());
    }
    if records != expected {
        return Err(SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("truncated LiDAR node: read {records} of {expected} declared records"),
        ));
    }
    consume(&points)?;
    Ok(accepted)
}

/// Local-frame extent of one decoded node, used to skip whole nodes against
/// whole tiles instead of testing every point against every tile.
fn point_extent(points: &[DecodedPoint]) -> Option<(f64, f64, f64, f64)> {
    let first = points.first()?;
    let mut extent = (first.x, first.x, first.y, first.y);
    for point in points {
        extent.0 = extent.0.min(point.x);
        extent.1 = extent.1.max(point.x);
        extent.2 = extent.2.min(point.y);
        extent.3 = extent.3.max(point.y);
    }
    Some(extent)
}

/// Routes one node's decoded points into every tile that covers them.
///
/// Tiles overlap by design, so a point near a seam lands in more than one; that
/// is what makes the seam invisible, and binning is idempotent — a maximum for
/// a DSM, a minimum for a DTM — so arriving twice changes nothing.
fn ingest_into_tiles(pairs: &mut [SurfacePair], points: &[DecodedPoint]) {
    let _timing = compiler::span(compiler::BuildStage::Aggregate, 0, points.len() as u64);
    let Some(extent) = point_extent(points) else {
        return;
    };
    if points.iter().any(|point| point.is_ground())
        && pairs.iter().any(|pair| !pair.has_classified_ground)
    {
        // Classification is an acquisition/request property, not a crop
        // property. A ground return in one tile proves that the candidates
        // retained in every other tile must be discarded.
        for pair in pairs.iter_mut() {
            pair.dtm.data.fill(NODATA);
            for support in &mut pair.support.cells {
                support.clear_ground();
            }
            pair.has_classified_ground = true;
        }
    }
    for pair in pairs.iter_mut() {
        if pair.overlaps(extent) {
            pair.ingest(points);
        }
    }
}

/// Per-cell return tallies, kept only while a crop is being built.
///
/// Two counters per cell: every return that landed in it, and the subset that
/// reached a bare surface. Their ratio is diagnostic return metadata stored in
/// [`geometry::DensityRaster`], and neither counter survives the build — the
/// finished plane is one byte per cell.
///
/// Counters saturate rather than wrap. A cell that has already seen 65,535
/// returns has a density long since settled to more precision than a byte can
/// hold, so refusing to count further changes nothing and cannot corrupt the
/// ratio the way an overflow would.
struct OccupancyGrid {
    width: usize,
    height: usize,
    min_x: f64,
    max_y: f64,
    resolution_m: f64,
    total: Vec<u16>,
    bare: Vec<u16>,
}

impl OccupancyGrid {
    /// Zeroed tallies over the same grid as the surface rasters of that crop.
    fn try_new(
        min_x: f64,
        max_x: f64,
        min_y: f64,
        max_y: f64,
        resolution_m: f64,
    ) -> SurfaceResult<Self> {
        let (width, height, cells) = raster_dimensions((min_x, max_x, min_y, max_y), resolution_m)?;
        let mut total = Vec::new();
        let mut bare = Vec::new();
        for counter in [&mut total, &mut bare] {
            counter.try_reserve_exact(cells).map_err(|error| {
                SurfaceError::new(
                    SurfaceErrorCode::SurfaceTooLarge,
                    format!("could not allocate a {width}x{height} return tally: {error}"),
                )
            })?;
            counter.resize(cells, 0);
        }
        Ok(Self {
            width,
            height,
            min_x,
            max_y,
            resolution_m,
            total,
            bare,
        })
    }

    /// Tallies one return. Indexing matches [`SurfaceRaster::update_point`], so
    /// a point lands in the same cell in every plane of a crop.
    #[inline]
    fn update_point(&mut self, point: &DecodedPoint) {
        if point.x < self.min_x || point.y > self.max_y {
            return;
        }
        let col = ((point.x - self.min_x) / self.resolution_m) as usize;
        let row = ((self.max_y - point.y) / self.resolution_m) as usize;
        if col >= self.width || row >= self.height {
            return;
        }
        let index = row * self.width + col;
        self.total[index] = self.total[index].saturating_add(1);
        if point.is_bare_surface() {
            self.bare[index] = self.bare[index].saturating_add(1);
        }
    }

    /// The finished diagnostic return-density plane.
    ///
    /// `classified` gates the whole product. The ratio is meaningless when the
    /// acquisition never labelled a bare surface, so an unclassified crop
    /// yields an all-sentinel plane.
    fn density(&self, classified: bool) -> SurfaceResult<geometry::DensityRaster> {
        let mut percent = Vec::new();
        percent
            .try_reserve_exact(self.total.len())
            .map_err(|e| memory::too_large(e.to_string()))?;
        for index in 0..self.width * self.height {
            let total = self.total[index];
            percent.push(if !classified || total == 0 {
                geometry::DENSITY_NODATA
            } else {
                let bare = f64::from(self.bare[index]).min(f64::from(total));
                geometry::quantize_density(1.0 - bare / f64::from(total))
            });
        }
        Ok(geometry::DensityRaster {
            width: self.width,
            height: self.height,
            // As with the obstruction plane: the grid addresses the crop corner,
            // the raster indexes from the first cell center, half a cell in.
            origin_x: self.min_x + self.resolution_m / 2.0,
            origin_y: self.max_y - self.resolution_m / 2.0,
            resolution_m: self.resolution_m,
            percent,
        })
    }
}

/// A DSM/DTM pair sharing one crop, resolution, and decode pass.
pub struct SurfacePair {
    pub dsm: SurfaceRaster,
    pub dtm: SurfaceRaster,
    support: geometry::SupportRaster,
    /// Return tallies behind the diagnostic density plane. Build-time only.
    occupancy: OccupancyGrid,
    bounds: (f64, f64, f64, f64),
    /// Whether this crop has shown that the acquisition is classified. Until
    /// the first class-2 return arrives, the minimum of all returns is retained
    /// as the documented ground fallback for unclassified point clouds.
    has_classified_ground: bool,
    /// False for supplied raw/edited XYZ pairs: no per-return classification was published.
    density_applicable: bool,
}

impl SurfacePair {
    /// Empty pair over `bounds` = `(min_x, max_x, min_y, max_y)` in local-frame metres.
    fn try_new(bounds: (f64, f64, f64, f64), resolution_m: f64) -> SurfaceResult<Self> {
        let (min_x, max_x, min_y, max_y) = bounds;
        let (width, height, _) = raster_dimensions(bounds, resolution_m)?;
        Ok(Self {
            dsm: SurfaceRaster::try_new(min_x, max_x, min_y, max_y, resolution_m)?,
            dtm: SurfaceRaster::try_new(min_x, max_x, min_y, max_y, resolution_m)?,
            support: geometry::SupportRaster::try_new(
                width,
                height,
                min_x + resolution_m / 2.0,
                max_y - resolution_m / 2.0,
                resolution_m,
            )?,
            occupancy: OccupancyGrid::try_new(min_x, max_x, min_y, max_y, resolution_m)?,
            bounds,
            has_classified_ground: false,
            density_applicable: true,
        })
    }

    #[cfg(test)]
    fn new(bounds: (f64, f64, f64, f64), resolution_m: f64) -> Self {
        Self::try_new(bounds, resolution_m).expect("test surface dimensions should be valid")
    }

    /// Closed-interval rectangle overlap with this crop's bounds.
    fn overlaps(&self, (min_x, max_x, min_y, max_y): (f64, f64, f64, f64)) -> bool {
        self.bounds.0 <= max_x
            && self.bounds.1 >= min_x
            && self.bounds.2 <= max_y
            && self.bounds.3 >= min_y
    }

    /// Bins points into the DSM, the DTM (class-2 returns only once the acquisition has shown it
    /// is classified, every return before that) and the support/occupancy grids. Returns early,
    /// without an error, when the owning task is canceled; the caller checks cancellation.
    fn ingest(&mut self, points: &[DecodedPoint]) {
        for (index, point) in points.iter().enumerate() {
            if index % 4096 == 0 && !crate::engine::download_tracker::current_task_active() {
                return;
            }
            if point.x < self.dsm.min_x || point.y > self.dsm.max_y {
                continue;
            }
            let col = ((point.x - self.dsm.min_x) / self.dsm.resolution_m) as usize;
            let row = ((self.dsm.max_y - point.y) / self.dsm.resolution_m) as usize;
            if col >= self.dsm.width || row >= self.dsm.height {
                continue;
            }
            let evidence = &mut self.support.cells[row * self.dsm.width + col];
            evidence.observe_surface();
            self.dsm
                .update_point(point.x, point.y, point.z, Surface::Dsm);
            if point.is_ground() || !self.has_classified_ground {
                evidence.observe_ground(self.has_classified_ground);
                self.dtm
                    .update_point(point.x, point.y, point.z, Surface::Dtm);
            }
            self.occupancy.update_point(point);
        }
    }

    /// Flags every cell touched by `bounds` as coming from a failed source node, so a hole left
    /// by a node that could not be read is not mistaken for open ground. The box is rounded
    /// outward to whole cells.
    fn mark_failed_region(
        &mut self,
        bounds: (f64, f64, f64, f64),
        cancel: &AtomicBool,
    ) -> SurfaceResult<()> {
        let (min_x, max_x, min_y, max_y) = bounds;
        if !self.overlaps(bounds) {
            return Ok(());
        }
        let resolution = self.dsm.resolution_m;
        let col0 = ((min_x - self.dsm.min_x) / resolution).floor().max(0.0) as usize;
        let col1 =
            (((max_x - self.dsm.min_x) / resolution).ceil().max(0.0) as usize).min(self.dsm.width);
        let row0 = ((self.dsm.max_y - max_y) / resolution).floor().max(0.0) as usize;
        let row1 =
            (((self.dsm.max_y - min_y) / resolution).ceil().max(0.0) as usize).min(self.dsm.height);
        for row in row0..row1 {
            if cancel.load(Ordering::Relaxed) {
                return Err(SurfaceError::canceled());
            }
            for col in col0..col1 {
                self.support.cells[row * self.dsm.width + col].mark_failed_source();
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn finish(self) -> SurfaceResult<Self> {
        runtime::finish_pair(self, &AtomicBool::new(false))
    }

    #[cfg(test)]
    fn finish_cpu(self) -> SurfaceResult<Self> {
        self.finish_cpu_cancellable(&AtomicBool::new(false))
    }
    /// CPU finishing: focal-fill both rasters (carrying support evidence), then bridge enclosed
    /// DTM voids up to [`MAX_DTM_GAP_SPAN_M`] by directional interpolation. The GPU path in
    /// `runtime` is the production alternative.
    fn finish_cpu_cancellable(mut self, cancel: &AtomicBool) -> SurfaceResult<Self> {
        if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active()
        {
            return Err(SurfaceError::canceled());
        }
        for (raster, surface) in [(&mut self.dsm, Surface::Dsm), (&mut self.dtm, Surface::Dtm)] {
            let (radius, passes) = fill_plan(surface);
            raster.fill_gaps_with_support_cancellable(
                radius,
                passes,
                Some((&mut self.support, surface)),
                cancel,
            )?;
        }
        let max_span_cells = (MAX_DTM_GAP_SPAN_M / self.dtm.resolution_m).ceil().max(1.0) as usize;
        self.dtm
            .interpolate_enclosed_gaps_with_support_cancellable(
                max_span_cells,
                Some(&mut self.support),
                cancel,
            )?;
        Ok(self)
    }

    /// Quantised height above ground, `max(dsm - dtm, 0)` cell by cell.
    ///
    /// This is the only thing a propagation profile ever asked the pair for, so
    /// it is what gets stored. A cell missing from either raster is unmeasured
    /// in the result: a DSM return with no ground beneath it says nothing about
    /// how tall anything is.
    #[cfg(test)]
    pub fn obstruction(&self) -> geometry::ObstructionRaster {
        self.try_obstruction().expect("valid test raster")
    }

    /// Non-cancellable [`Self::try_obstruction_cancellable`].
    pub fn try_obstruction(&self) -> SurfaceResult<geometry::ObstructionRaster> {
        self.try_obstruction_cancellable(&AtomicBool::new(false))
    }

    /// Height-above-ground plane; see the test-only `obstruction` for semantics. Cancel is
    /// polled every 16 rows.
    pub fn try_obstruction_cancellable(
        &self,
        cancel: &AtomicBool,
    ) -> SurfaceResult<geometry::ObstructionRaster> {
        let mut levels = Vec::new();
        levels
            .try_reserve_exact(self.dsm.data.len())
            .map_err(|e| memory::too_large(e.to_string()))?;
        for row in 0..self.dsm.height {
            if row.is_multiple_of(16) && cancel.load(Ordering::Relaxed) {
                return Err(SurfaceError::canceled());
            }
            for col in 0..self.dsm.width {
                levels.push(
                    match (self.dsm.measured(col, row), self.dtm.measured(col, row)) {
                        // A DSM return below the ground beneath it is a small
                        // measurement artefact, not a pit; it reads as open ground,
                        // exactly as the paired-raster subtraction used to.
                        (Some(top), Some(ground)) => {
                            geometry::quantize_obstruction(((top - ground) as f64).max(0.0))
                        }
                        _ => geometry::OBSTRUCTION_NODATA,
                    },
                );
            }
        }
        Ok(geometry::ObstructionRaster {
            width: self.dsm.width,
            height: self.dsm.height,
            // `SurfaceRaster` addresses the crop corner; `ObstructionRaster`
            // indexes from the first cell center, half a cell in.
            origin_x: self.dsm.min_x + self.dsm.resolution_m / 2.0,
            origin_y: self.dsm.max_y - self.dsm.resolution_m / 2.0,
            resolution_m: self.dsm.resolution_m,
            levels,
        })
    }

    /// Diagnostic non-bare return share, cell by cell.
    ///
    /// Deliberately not gap-filled. A cell with no returns has no diagnostic
    /// ratio, and inventing one from neighbours would misrepresent the survey.
    #[cfg(test)]
    pub fn density(&self) -> geometry::DensityRaster {
        self.try_density().expect("valid test raster")
    }

    pub fn try_density(&self) -> SurfaceResult<geometry::DensityRaster> {
        self.occupancy
            .density(self.has_classified_ground && self.density_applicable)
    }

    pub fn support(&self) -> &geometry::SupportRaster {
        &self.support
    }
}

/// `(width, height, cells)` for a crop at `resolution_m`, rounding up so the grid covers it.
/// Invalid bounds are `SurfaceIncomplete`; sizes that overflow `usize` are `SurfaceTooLarge`.
fn raster_dimensions(
    (min_x, max_x, min_y, max_y): (f64, f64, f64, f64),
    resolution_m: f64,
) -> SurfaceResult<(usize, usize, usize)> {
    let values = [min_x, max_x, min_y, max_y, resolution_m];
    if values.iter().any(|value| !value.is_finite())
        || resolution_m <= 0.0
        || max_x <= min_x
        || max_y <= min_y
    {
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            "the LiDAR raster has invalid bounds or resolution",
        ));
    }
    let width_f = ((max_x - min_x) / resolution_m).ceil().max(1.0);
    let height_f = ((max_y - min_y) / resolution_m).ceil().max(1.0);
    if width_f > usize::MAX as f64 || height_f > usize::MAX as f64 {
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            "the LiDAR raster dimensions exceed this platform's limits",
        ));
    }
    let width = width_f as usize;
    let height = height_f as usize;
    let cells = width.checked_mul(height).ok_or_else(|| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            "the LiDAR raster cell count overflowed",
        )
    })?;
    Ok((width, height, cells))
}

/// One empty [`SurfacePair`] per crop, after checking the whole set fits the memory budget.
fn surface_pairs_for_crops(
    crops: &[(f64, f64, f64, f64)],
    resolution_m: f64,
) -> SurfaceResult<Vec<SurfacePair>> {
    memory::WorkingSet::for_crops(crops, resolution_m)?.admit()?;
    let mut pairs = Vec::new();
    pairs
        .try_reserve_exact(crops.len())
        .map_err(|e| memory::too_large(e.to_string()))?;
    for &crop in crops {
        pairs.push(SurfacePair::try_new(crop, resolution_m)?);
    }
    Ok(pairs)
}

/// Infers a local file's CRS from the extent declared in its LAS header.
///
/// Only geographic degrees are safely recognizable this way. A projected file
/// is rejected rather than guessed at, because guessing wrong silently places
/// every point outside the crop.
fn infer_crs(header: &las::Header, path: &Path) -> SurfaceResult<SourceCrs> {
    let bounds = header.bounds();
    if bounds.min.x.abs() <= 180.0
        && bounds.max.x.abs() <= 180.0
        && bounds.min.y.abs() <= 90.0
        && bounds.max.y.abs() <= 90.0
    {
        return Ok(SourceCrs::Wgs84);
    }
    Err(SurfaceError::new(
        SurfaceErrorCode::PdalFailed,
        format!(
            "{} is in a projected CRS this build cannot identify from its header \
             (extent {:.1},{:.1} to {:.1},{:.1}); supply the EPSG code explicitly",
            path.display(),
            bounds.min.x,
            bounds.min.y,
            bounds.max.x,
            bounds.max.y
        ),
    ))
}

/// Processes a local `.las` or `.laz` file into one DSM/DTM pair per crop.
///
/// `crs` may be `None` for a file whose CRS should be inferred from its header.
pub fn extract_surfaces_from_laz(
    laz_path: &Path,
    frame: &LocalFrame,
    crs: Option<SourceCrs>,
    resolution_m: f64,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)], // each (min_x, max_x, min_y, max_y)
) -> SurfaceResult<Vec<SurfacePair>> {
    build_surfaces_from_laz(
        laz_path,
        frame,
        crs,
        resolution_m,
        rings,
        crops,
        &AtomicBool::new(false),
    )
    .map(|build| build.pairs)
}

/// One crop-aligned pair per requested crop, with the node tallies from building them.
pub struct SurfaceBuild {
    pub pairs: Vec<SurfacePair>,
    pub report: super::report::SurfaceBuildReport,
}

/// [`extract_surfaces_from_laz`] with cancellation and the build report. Reserves build
/// memory, runs the decode inside the runtime install, then finishes (gap-fills) the pairs.
/// Blocking; worker threads only.
pub fn build_surfaces_from_laz(
    laz_path: &Path,
    frame: &LocalFrame,
    crs: Option<SourceCrs>,
    resolution_m: f64,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    cancel: &AtomicBool,
) -> SurfaceResult<SurfaceBuild> {
    runtime::with_build_reservation(cancel, || {
        let build = runtime::install(cancel, || {
            build_surfaces_from_laz_inner(laz_path, frame, crs, resolution_m, rings, crops, cancel)
        })?;
        runtime::finish_build(build, cancel)
    })
}

fn build_surfaces_from_laz_inner(
    laz_path: &Path,
    frame: &LocalFrame,
    crs: Option<SourceCrs>,
    resolution_m: f64,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    cancel: &AtomicBool,
) -> SurfaceResult<SurfaceBuild> {
    geometry::validate_extraction(frame, rings, crops, resolution_m)?;
    if matches!(crs, Some(SourceCrs::Utm {zone,..}) if !(1..=60).contains(&zone)) {
        return Err(geometry::invalid_geometry("invalid UTM zone"));
    }
    if let Some(SourceCrs::Epsg(code)) = crs {
        super::remote::crs::Transform::new(code)?;
    }
    if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active() {
        return Err(SurfaceError::canceled());
    }
    let working = memory::WorkingSet::for_crops(crops, resolution_m)?.admit()?;
    let file = {
        let _read = compiler::span(compiler::BuildStage::Read, 0, 1);
        native::snapshot(laz_path, cancel)?
    };
    // Snapshot copying has ended before planes/native buffers coexist. The
    // reader's bounded I/O buffer is included in the native phase allowance.
    let mut reader = memory::with_available(
        memory::available().saturating_sub(working.persistent),
        || {
            native::reader_cancellable(
                std::io::BufReader::with_capacity(memory::ENCODED_IO_BYTES as usize, file),
                cancel,
            )
        },
    )?;
    let crs = match crs {
        Some(crs) => crs,
        None => infer_crs(reader.header(), laz_path)?,
    };

    let mut pairs = surface_pairs_for_crops(crops, resolution_m)?;
    let accepted = decode_point_chunks(
        &mut reader,
        DecodeArea {
            frame,
            crs,
            rings,
            crops,
        },
        cancel,
        |chunk| {
            ingest_into_tiles(&mut pairs, chunk);
            Ok(())
        },
    )?;
    drop(reader);
    let report = super::report::SurfaceBuildReport {
        selected_nodes: 1,
        decoded_nodes: 1,
        empty_nodes: u64::from(accepted == 0),
        accepted_points: accepted,
        ..Default::default()
    };
    if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active() {
        return Err(SurfaceError::canceled());
    }
    Ok(SurfaceBuild { pairs, report })
}

// ---------------------------------------------------------------------------
// Entwine Point Tile (EPT) source
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EptHeader {
    /// `[min_x, min_y, min_z, max_x, max_y, max_z]` of the octree *cube*, in
    /// the dataset's own CRS.
    pub bounds: [f64; 6],
    /// Deserialized for completeness; the walk is driven by the hierarchy.
    #[allow(dead_code)]
    pub points: u64,
    /// Voxels per cube edge within a single node — a point-density parameter,
    /// not a distance. Node extent comes from `bounds`, never from this.
    pub span: u32,
    #[serde(default)]
    pub srs: EptSrs,
}

#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
/// The `srs` block of `ept.json`; `horizontal` is the EPSG code as a string.
pub struct EptSrs {
    #[serde(default)]
    pub authority: Option<String>,
    #[serde(default)]
    pub horizontal: Option<String>,
    #[serde(default, skip_serializing)]
    pub wkt: Option<String>,
}

impl EptHeader {
    /// Validates the header (finite, ordered bounds; non-zero span; coordinates inside the
    /// CRS's domain) and resolves its CRS. Remote metadata is untrusted, so every failure is an
    /// error rather than a panic; an absent authority is taken to be EPSG.
    fn crs(&self) -> SurfaceResult<SourceCrs> {
        if !self.bounds.iter().all(|v| v.is_finite())
            || self.span == 0
            || (0..3).any(|i| self.bounds[i] > self.bounds[i + 3])
            || self.bounds[0] >= self.bounds[3]
            || self.bounds[1] >= self.bounds[4]
            || !(0..2).all(|i| (self.bounds[i + 3] - self.bounds[i]).is_finite())
        {
            return Err(geometry::invalid_geometry(
                "invalid EPT bounds or zero span",
            ));
        }
        let authority = self.srs.authority.as_deref().unwrap_or("EPSG");
        let horizontal = self.srs.horizontal.as_deref().unwrap_or_default();
        if !authority.eq_ignore_ascii_case("EPSG") {
            return Err(SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                format!("unsupported LiDAR CRS authority {authority}"),
            ));
        }
        let code: u32 = if horizontal.is_empty() {
            self.srs
                .wkt
                .as_deref()
                .map(super::remote::crs::wkt_epsg)
                .transpose()?
                .flatten()
                .ok_or_else(|| {
                    SurfaceError::new(
                        SurfaceErrorCode::PdalFailed,
                        "EPT has no horizontal EPSG declaration",
                    )
                })?
        } else {
            horizontal.parse().map_err(|_| {
                SurfaceError::new(
                    SurfaceErrorCode::PdalFailed,
                    format!("LiDAR acquisition declares an unreadable EPSG code {horizontal:?}"),
                )
            })?
        };
        let crs = SourceCrs::from_epsg(code).ok_or_else(|| {
            SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                format!(
                    "LiDAR acquisition uses EPSG:{code}, which this build cannot reproject; \
                     no supported EPSG projection definition is available"
                ),
            )
        })?;
        let valid_xy = match crs {
            SourceCrs::Wgs84 => {
                [-180.0..=180.0, -90.0..=90.0]
                    .iter()
                    .enumerate()
                    .all(|(i, range)| {
                        range.contains(&self.bounds[i]) && range.contains(&self.bounds[i + 3])
                    })
            }
            SourceCrs::WebMercator => [0, 1, 3, 4]
                .iter()
                .all(|&i| self.bounds[i].abs() <= 20_037_509.0),
            SourceCrs::Utm { .. } => {
                self.bounds[0] >= -1_000_000.0
                    && self.bounds[3] <= 2_000_000.0
                    && self.bounds[1] >= -1_000_000.0
                    && self.bounds[4] <= 11_000_000.0
            }
            SourceCrs::Epsg(_) => [
                (self.bounds[0], self.bounds[1]),
                (self.bounds[3], self.bounds[1]),
                (self.bounds[0], self.bounds[4]),
                (self.bounds[3], self.bounds[4]),
            ]
            .iter()
            .all(|&(x, y)| {
                let (lat, lon) = crs.to_wgs84(x, y);
                (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)
            }),
        };
        if !valid_xy {
            return Err(geometry::invalid_geometry(
                "EPT coordinates exceed supported CRS domain",
            ));
        }
        Ok(crs)
    }

    /// Edge of the octree cube in CRS units (the larger of the X and Y extents).
    fn cube_size(&self) -> f64 {
        (self.bounds[3] - self.bounds[0]).max(self.bounds[4] - self.bounds[1])
    }

    /// Deepest octree level worth fetching for a target ground resolution.
    ///
    /// Node point spacing is approximately `cube_size / (span * 2^depth)`, so
    /// the depth that first resolves `resolution_m` is the useful floor. Going
    /// deeper only multiplies requests without adding detail the raster can
    /// represent.
    fn depth_for_resolution(&self, resolution_m: f64, crs: SourceCrs, frame: &LocalFrame) -> u32 {
        let ratio = nominal_spacing_m(self, crs, frame, 0) / resolution_m;
        if ratio <= 1.0 {
            return 0;
        }
        (ratio.log2().ceil() as u32).min(21)
    }
}

/// One octree node's identity within the EPT hierarchy.
#[derive(Clone, Copy, Debug)]
struct EptNode {
    depth: u32,
    x: u32,
    y: u32,
    z: u32,
}

impl EptNode {
    /// Parses `depth-x-y-z`; `None` unless exactly four numbers with depth at most 21 and each
    /// coordinate inside that depth's grid.
    fn parse(key: &str) -> Option<Self> {
        let mut parts = key.split('-');
        let depth = parts.next()?.parse().ok()?;
        let x = parts.next()?.parse().ok()?;
        let y = parts.next()?.parse().ok()?;
        let z = parts.next()?.parse().ok()?;
        if parts.next().is_some() || depth > 21 || [x, y, z].iter().any(|&v| v >= (1_u32 << depth))
        {
            return None;
        }
        Some(Self { depth, x, y, z })
    }

    fn key(&self) -> String {
        format!("{}-{}-{}-{}", self.depth, self.x, self.y, self.z)
    }

    /// Local-frame bounding box of this node, obtained by reprojecting its
    /// corners. Conformal projections keep a node's footprint compact, so the
    /// corner hull is a sound conservative bound at these scales.
    fn local_bounds(
        &self,
        header: &EptHeader,
        crs: SourceCrs,
        frame: &LocalFrame,
    ) -> (f64, f64, f64, f64) {
        // `parse` caps depth at 21; the min only keeps the shift defined for hand-built nodes.
        let size = header.cube_size() / (1u64 << self.depth.min(31)) as f64;
        let node_min_x = header.bounds[0] + self.x as f64 * size;
        let node_min_y = header.bounds[1] + self.y as f64 * size;

        // A very broad source node can cross the projection's antipode. Its
        // additive samples still matter; a conservative world-size envelope
        // avoids collapsing -180/+180 onto one narrow edge.
        let (south, west) = crs.to_wgs84(node_min_x, node_min_y);
        let (north, east) = crs.to_wgs84(node_min_x + size, node_min_y + size);
        // 20.1 Mm is just beyond half the equatorial circumference: effectively "everywhere".
        if (east - west).abs() > 120.0 || (north - south).abs() > 120.0 {
            return (-20_100_000.0, 20_100_000.0, -20_100_000.0, 20_100_000.0);
        }

        let mut bounds = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
        for (dx, dy) in [
            (0.0, 0.0),
            (1.0, 0.0),
            (0.0, 1.0),
            (1.0, 1.0),
            (0.5, 0.0),
            (0.5, 1.0),
            (0.0, 0.5),
            (1.0, 0.5),
        ] {
            let (lat, lon) = crs.to_wgs84(node_min_x + dx * size, node_min_y + dy * size);
            let (x, y) = frame.forward(lat, lon);
            bounds.0 = bounds.0.min(x);
            bounds.1 = bounds.1.max(x);
            bounds.2 = bounds.2.min(y);
            bounds.3 = bounds.3.max(y);
        }
        bounds
    }

    /// Whether this node touches any requested polygon.
    ///
    /// Testing the actual rings, rather than their envelopes, preserves EPT's
    /// spatial selectivity for a diagonal RF corridor. The node payload remains
    /// the retrieval unit, but nodes wholly outside the corridor are not fetched.
    fn overlaps_any(
        &self,
        header: &EptHeader,
        crs: SourceCrs,
        frame: &LocalFrame,
        rings: &[Vec<(f64, f64)>],
    ) -> bool {
        let bounds = self.local_bounds(header, crs, frame);
        rings
            .iter()
            .any(|ring| geometry::ring_meets_box(ring, bounds))
    }
}

/// What makes an octree node worth downloading: where it has to land and how
/// deep the walk is allowed to go.
#[derive(Clone, Copy)]
struct NodeQuery<'a> {
    header: &'a EptHeader,
    crs: SourceCrs,
    frame: &'a LocalFrame,
    /// This request's polygons in its exact construction frame.
    rings: &'a [Vec<(f64, f64)>],
    max_depth: u32,
    mirrors: Option<&'a [crate::engine::geodata_sources::MirrorEndpoint]>,
}

/// Outcome of one hierarchy walk at a fixed depth: `(key, point count)` pairs in shallow-first
/// order, or the news that the walk went over [`MAX_NODES`].
enum NodeCollection {
    WithinBudget(Vec<(String, u64)>),
    OverBudget { nodes_at_least: usize },
}

/// Selected `(key, point count)` pairs plus the fallback record if the depth was relaxed.
type NodeWalkResult = (Vec<(String, u64)>, Option<NodeBudgetFallback>);

/// Walks the EPT hierarchy, following sub-page pointers, and collects the keys
/// of populated nodes that overlap the crop.
///
/// A hierarchy entry whose value is negative is *not* a point count: it means
/// the subtree continues in `ept-hierarchy/{key}.json`. Parsing the hierarchy
/// as unsigned therefore fails on the first such entry and silently yields no
/// nodes at all, which reads downstream as "this area has no LiDAR".
///
/// Returns `OverBudget` as soon as the walk exceeds [`MAX_NODES`].
/// That is a statement about this depth rather than about the request:
/// the caller answers it by walking one level shallower, not by giving up.
/// Blocking network I/O (cached on disk); worker threads only.
fn collect_nodes(
    client: &reqwest::blocking::Client,
    base_url: &str,
    query: &NodeQuery<'_>,
    geo_bounds: crate::engine::terrain::RasterBounds,
    cancel: &AtomicBool,
) -> SurfaceResult<NodeCollection> {
    let &NodeQuery {
        header,
        crs,
        frame,
        rings,
        max_depth,
        mirrors,
    } = query;
    let mut nodes = Vec::new();
    let mut selected = HashSet::new();
    let mut visited_pages = HashSet::new();
    let mut pending = vec!["0-0-0-0".to_string()];

    while let Some(page) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(SurfaceError::canceled());
        }
        if !visited_pages.insert(page.clone()) {
            continue;
        }
        if visited_pages.len() > MAX_NODES || pending.len() > MAX_NODES {
            return Err(SurfaceError::new(
                SurfaceErrorCode::SurfaceTooLarge,
                "EPT hierarchy page limit exceeded",
            ));
        }
        let url = format!("{base_url}ept-hierarchy/{page}.json");
        let entries: HashMap<String, i64> = fetch_dataset_document_with_mirrors(
            client, base_url, &page, &url, geo_bounds, cancel, mirrors,
        )?;

        for (key, count) in entries {
            let Some(node) = EptNode::parse(&key) else {
                return Err(geometry::invalid_geometry("invalid EPT node identity"));
            };
            if node.depth > max_depth || !node.overlaps_any(header, crs, frame, rings) {
                continue;
            }
            if count < 0 {
                pending.push(node.key());
            } else if count > 0 && selected.insert(node.key()) {
                nodes.push((node.key(), count as u64));
                if nodes.len() > MAX_NODES {
                    return Ok(NodeCollection::OverBudget {
                        nodes_at_least: nodes.len(),
                    });
                }
            }
        }
    }

    // Shallow levels first: an EPT octree is additive, so coarse nodes supply
    // the fallback samples that deeper ones refine.
    nodes.sort_by_key(|(key, _)| EptNode::parse(key).map(|n| (n.depth, n.x, n.y, n.z)));
    Ok(NodeCollection::WithinBudget(nodes))
}

/// How many octree levels a walk may give up to fit inside [`MAX_NODES`].
///
/// Each level doubles the point spacing and quarters the node count, so three
/// buys a sixty-four-fold larger area. A long link answered from a somewhat
/// sparser point cloud — gap filling closes the difference — is worth far more
/// to a planner than a link that refuses to evaluate at all, which is what the
/// fixed budget used to deliver.
const MAX_DEPTH_RELAXATION: u32 = 3;

/// Collects the nodes for a crop set, coarsening the walk one octree level at a time (at most
/// [`MAX_DEPTH_RELAXATION`] levels) until it fits [`MAX_NODES`]. The `Option` is `Some` when it
/// had to coarsen. Errors if even the coarsest allowed depth is over budget.
fn collect_nodes_within_budget(
    client: &reqwest::blocking::Client,
    base_url: &str,
    mut query: NodeQuery<'_>,
    geo_bounds: crate::engine::terrain::RasterBounds,
    cancel: &AtomicBool,
) -> SurfaceResult<NodeWalkResult> {
    let requested_depth = query.max_depth;
    let floor = requested_depth.saturating_sub(MAX_DEPTH_RELAXATION);
    let mut requested_nodes_at_least = None;
    loop {
        match collect_nodes(client, base_url, &query, geo_bounds, cancel)? {
            NodeCollection::WithinBudget(nodes) => {
                let fallback = requested_nodes_at_least.map(|nodes_at_least| NodeBudgetFallback {
                    requested_depth,
                    selected_depth: query.max_depth,
                    requested_nodes_at_least: nodes_at_least,
                    selected_nodes: nodes.len(),
                    requested_spacing_m: nominal_spacing_m(
                        query.header,
                        query.crs,
                        query.frame,
                        requested_depth,
                    ),
                    selected_spacing_m: nominal_spacing_m(
                        query.header,
                        query.crs,
                        query.frame,
                        query.max_depth,
                    ),
                });
                return Ok((nodes, fallback));
            }
            NodeCollection::OverBudget { nodes_at_least } => {
                requested_nodes_at_least.get_or_insert(nodes_at_least);
            }
        }
        if query.max_depth <= floor {
            return Err(SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                format!(
                    "the requested LiDAR area still needs more than {MAX_NODES} EPT nodes \
                     {MAX_DEPTH_RELAXATION} levels below the requested resolution; \
                     reduce the surface context or shorten the link"
                ),
            ));
        }
        query.max_depth -= 1;
    }
}

/// Nominal horizontal spacing in the spherical ground metric used by LocalFrame.
/// Angular data uses the longer axis; Mercator uses latitude at the scene
/// origin; UTM samples scale over the dataset domain. Bearing cannot change it.
fn nominal_spacing_m(header: &EptHeader, crs: SourceCrs, frame: &LocalFrame, depth: u32) -> f64 {
    let scale = match crs {
        // Use the larger of the two angular axes; latitude is never shorter
        // than longitude in the spherical metric used by LocalFrame.
        SourceCrs::Wgs84 => 6_371_008.8 * std::f64::consts::PI / 180.0,
        SourceCrs::WebMercator => frame.origin_lat.to_radians().cos().abs() * 6_371_008.8 / WGS84_A,
        SourceCrs::Utm { .. } | SourceCrs::Epsg(_) => {
            // Bound local scale over the source's XY domain. Distances (not a
            // rotated envelope) preserve scale under corridor bearing changes.
            let mut scale: f64 = 0.0;
            for u in [0.0, 0.5, 1.0] {
                for v in [0.0, 0.5, 1.0] {
                    let x = header.bounds[0] + (header.bounds[3] - header.bounds[0]) * u;
                    let y = header.bounds[1] + (header.bounds[4] - header.bounds[1]) * v;
                    let (lat, lon) = crs.to_wgs84(x, y);
                    for (dx, dy) in [(1.0, 0.0), (0.0, 1.0)] {
                        let (b_lat, b_lon) = crs.to_wgs84(x + dx, y + dy);
                        scale = scale.max(crate::engine::terrain::haversine_distance_m(
                            lat, lon, b_lat, b_lon,
                        ));
                    }
                }
            }
            scale
        }
    };
    header.cube_size() * scale / (header.span as f64 * 2_f64.powi(depth as i32))
}

/// Reports an on-demand quality reduction once for each dataset/depth pair.
/// A planned network reports the same information in its preflight summary;
/// this path covers one-off calculations that do not make a network plan.
fn report_budget_fallback(base_url: &str, fallback: &NodeBudgetFallback) {
    static REPORTED: OnceLock<Mutex<HashSet<(String, u32, u32)>>> = OnceLock::new();
    let reported = REPORTED.get_or_init(|| Mutex::new(HashSet::new()));
    let key = (
        base_url.to_string(),
        fallback.requested_depth,
        fallback.selected_depth,
    );
    if !reported
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(key)
    {
        return;
    }

    eprintln!(
        "[LiDAR] {base_url}: requested depth {} (~{:.1} m EPT spacing) needs at least {} \
         nodes; using {} nodes at depth {} (~{:.1} m) to stay within the {MAX_NODES}-node \
         budget. Reduce the surface footprint/context for finer input detail.",
        fallback.requested_depth,
        fallback.requested_spacing_m,
        fallback.requested_nodes_at_least,
        fallback.selected_nodes,
        fallback.selected_depth,
        fallback.selected_spacing_m,
    );
}

/// The crop's local-frame corners as geographic bounds, so the Downloads window
/// can place a LiDAR fetch on the map like any terrain tile.
fn geographic_bounds(
    frame: &LocalFrame,
    (min_x, max_x, min_y, max_y): (f64, f64, f64, f64),
) -> crate::engine::terrain::RasterBounds {
    geometry::geographic_bounds(
        frame,
        [
            (min_x, min_y),
            (min_x, max_y),
            (max_x, min_y),
            (max_x, max_y),
        ],
    )
}

/// Reads one immutable dataset document, from disk when it has been seen.
///
/// Small individually, but there is one header plus a hierarchy page per octree
/// branch for every crop built, and a neighbourhood produces dozens of crops.
/// A failure to cache is not a failure to fetch.
#[cfg(test)]
fn fetch_dataset_document<T: serde::de::DeserializeOwned>(
    client: &reqwest::blocking::Client,
    base_url: &str,
    name: &str,
    url: &str,
    geo_bounds: crate::engine::terrain::RasterBounds,
) -> SurfaceResult<T> {
    let mirrors = super::mirrors::configured_for(base_url);
    fetch_dataset_document_with_mirrors(
        client,
        base_url,
        name,
        url,
        geo_bounds,
        &AtomicBool::new(false),
        mirrors.as_deref(),
    )
}
const MAX_EPT_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;
fn read_dataset_document(path: &Path, cancel: &AtomicBool) -> SurfaceResult<Option<Vec<u8>>> {
    use std::io::Read;
    if cancel.load(Ordering::Acquire) || !crate::engine::download_tracker::current_task_active() {
        return Err(SurfaceError::canceled());
    }
    let mut input = match std::fs::File::open(path) {
        Ok(input) => input,
        Err(_) => return Ok(None),
    };
    let length = input
        .metadata()
        .map_err(|error| SurfaceError::new(SurfaceErrorCode::PdalFailed, error.to_string()))?
        .len();
    if length == 0 {
        return Ok(None);
    }
    if length > MAX_EPT_DOCUMENT_BYTES as u64 {
        return Err(memory::too_large(
            "cached EPT metadata exceeds bounded document allowance",
        ));
    }
    let mut bytes = Vec::new();
    memory::reserve_encoded(&mut bytes, length as usize, MAX_EPT_DOCUMENT_BYTES)?;
    let mut scratch = [0; 64 * 1024];
    loop {
        if cancel.load(Ordering::Acquire) || !crate::engine::download_tracker::current_task_active()
        {
            return Err(SurfaceError::canceled());
        }
        let read = input
            .read(&mut scratch)
            .map_err(|error| SurfaceError::new(SurfaceErrorCode::PdalFailed, error.to_string()))?;
        if read == 0 {
            break;
        }
        memory::reserve_encoded(&mut bytes, read, MAX_EPT_DOCUMENT_BYTES)?;
        bytes.extend_from_slice(&scratch[..read]);
    }
    Ok(Some(bytes))
}
#[allow(clippy::too_many_arguments)]
fn fetch_dataset_document_with_mirrors<T: serde::de::DeserializeOwned>(
    client: &reqwest::blocking::Client,
    base_url: &str,
    name: &str,
    url: &str,
    geo_bounds: crate::engine::terrain::RasterBounds,
    cancel: &AtomicBool,
    mirrors: Option<&[crate::engine::geodata_sources::MirrorEndpoint]>,
) -> SurfaceResult<T> {
    let relative = url.strip_prefix(base_url).unwrap_or(url);
    let urls = super::mirrors::asset_urls(base_url, relative, mirrors);
    fetch_dataset_document_urls_cancellable(client, base_url, name, &urls, geo_bounds, cancel)
}

/// Uses already rendered transport URLs while retaining the canonical cache identity.
#[cfg(test)]
fn fetch_dataset_document_urls<T: serde::de::DeserializeOwned>(
    client: &reqwest::blocking::Client,
    base_url: &str,
    name: &str,
    urls: &[String],
    geo_bounds: crate::engine::terrain::RasterBounds,
) -> SurfaceResult<T> {
    fetch_dataset_document_urls_cancellable(
        client,
        base_url,
        name,
        urls,
        geo_bounds,
        &AtomicBool::new(false),
    )
}
fn fetch_dataset_document_urls_cancellable<T: serde::de::DeserializeOwned>(
    _client: &reqwest::blocking::Client,
    base_url: &str,
    name: &str,
    urls: &[String],
    geo_bounds: crate::engine::terrain::RasterBounds,
    cancel: &AtomicBool,
) -> SurfaceResult<T> {
    let path = super::cache::dataset_document_path(base_url, name);
    if let Some(path) = path.as_ref()
        && let Some(bytes) = read_dataset_document(path, cancel)?
        && !bytes.is_empty()
        && let Ok(value) = serde_json::from_slice::<T>(&bytes)
    {
        crate::engine::disk_cache::touch(path);
        return Ok(value);
    }

    let flight_key = format!("doc:{base_url}:{name}");
    let bytes = super::cache::ASSET_COORDINATOR.coordinate(&flight_key, cancel, || {
        if let Some(path) = path.as_ref()
            && let Some(bytes) = read_dataset_document(path, cancel)?
            && !bytes.is_empty()
            && serde_json::from_slice::<T>(&bytes).is_ok()
        {
            return Ok(bytes);
        }
        let bytes = super::mirrors::fetch_first(urls, |url| {
            struct Interest<'a> {
                cancel: &'a AtomicBool,
                task: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
                generation: u64,
            }
            impl super::control::TransferInterest for Interest<'_> {
                fn is_interested(&self) -> bool {
                    !self.cancel.load(Ordering::Acquire)
                        && self
                            .task
                            .as_ref()
                            .is_none_or(|flag| flag.load(Ordering::Acquire) == 1)
                }
                fn download_generation(&self) -> u64 {
                    self.generation
                }
            }
            let interest = Interest {
                cancel,
                task: crate::engine::download_tracker::current_task_cancellation(),
                generation: crate::engine::download_tracker::current_download_generation(),
            };
            let body = super::net::controlled::tracked_get_controlled(
                &super::net::controlled::TransferRequest {
                    url,
                    download_type: "LiDAR index",
                    bounds: geo_bounds,
                    resolution: "metadata",
                    error_code: SurfaceErrorCode::PdalFailed,
                    timeout: std::time::Duration::from_secs(120),
                    max_response_bytes: MAX_EPT_DOCUMENT_BYTES,
                },
                &interest,
            )?;
            let mut bytes = Vec::new();
            memory::admit_bytes(body.as_slice().len() as u64 * 2 + memory::ENCODED_IO_BYTES)?;
            bytes
                .try_reserve_exact(body.as_slice().len())
                .map_err(|error| memory::too_large(error.to_string()))?;
            bytes.extend_from_slice(body.as_slice());
            // HTTP success can still be an error page or incompatible document. Keep it
            // outside the canonical cache and let failover try the next endpoint.
            serde_json::from_slice::<T>(&bytes).map_err(|error| {
                SurfaceError::new(
                    SurfaceErrorCode::PdalFailed,
                    format!("could not parse {url}: {error}"),
                )
            })?;
            Ok(bytes)
        })?;
        if let Some(path) = path.as_ref() {
            let _ = super::cache::write_bytes_atomically(path, &bytes);
        }
        Ok(bytes)
    })?;

    let value = serde_json::from_slice::<T>(&bytes).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not parse {base_url}{name}: {error}"),
        )
    })?;

    Ok(value)
}

/// Downloads-window label for a LiDAR fetch, tagged with the link corridor or proximity blob
/// that asked for it when the tracker's trigger or request context says so.
pub(crate) fn lidar_download_type(suffix: Option<&str>) -> String {
    let kind = match crate::engine::download_tracker::current_trigger() {
        crate::engine::download_tracker::DownloadTrigger::LidarLinkCorridor => {
            Some("link corridor")
        }
        crate::engine::download_tracker::DownloadTrigger::LidarProximityBlob => {
            Some("proximity blob")
        }
        _ => match crate::engine::download_tracker::current_request_context() {
            Some(crate::engine::download_tracker::DownloadContext::LinkCorridor { .. }) => {
                Some("link corridor")
            }
            Some(crate::engine::download_tracker::DownloadContext::ProximityBlob { .. }) => {
                Some("proximity blob")
            }
            _ => None,
        },
    };
    match (kind, suffix) {
        (Some(k), Some(s)) => format!("LiDAR point cloud ({k} {s})"),
        (Some(k), None) => format!("LiDAR point cloud ({k})"),
        (None, Some(s)) => format!("LiDAR point cloud ({s})"),
        (None, None) => "LiDAR point cloud".to_string(),
    }
}

/// [`fetch_tile_candidate`] returning only the bytes, always allowing a cache hit.
#[cfg(test)]
fn fetch_tile(
    client: &reqwest::blocking::Client,
    base_url: &str,
    key: &str,
    geo_bounds: crate::engine::terrain::RasterBounds,
    resolution_label: &str,
    batch: Option<&super::net::TrackedBatch>,
) -> SurfaceResult<Vec<u8>> {
    fetch_tile_candidate(
        client,
        base_url,
        key,
        geo_bounds,
        resolution_label,
        batch,
        TileFetchPolicy {
            bypass_cache: false,
            mirrors: super::mirrors::configured_for(base_url).as_deref(),
            cancel: None,
            require_cache: false,
        },
    )
    .map(|candidate| candidate.bytes)
}

/// Returns one provider tile, from disk when it has been seen before.
///
/// Crops are per request while tiles are per dataset, so overlapping requests —
/// a node blob, its neighbour's, and the corridor between them — are built from
/// largely the same tiles. Re-fetching them for every crop is the single
/// largest avoidable cost in a cold run, and it is the same bytes every time:
/// the provider's tiles are immutable, addressed by a content key.
///
/// A cache miss that cannot be written still returns the downloaded bytes. A
/// tile store that is full or unwritable should slow the next run down, not
/// fail this one. (A tile refused by the point-cloud cache budget is the exception:
/// that is `SurfaceTooLarge`.) `bypass_cache` skips the read, for the retry after a corrupt
/// cached copy. Blocking; worker threads only.
struct TileFetchPolicy<'a> {
    bypass_cache: bool,
    mirrors: Option<&'a [crate::engine::geodata_sources::MirrorEndpoint]>,
    cancel: Option<&'a AtomicBool>,
    require_cache: bool,
}

fn fetch_tile_candidate(
    _client: &reqwest::blocking::Client,
    base_url: &str,
    key: &str,
    geo_bounds: crate::engine::terrain::RasterBounds,
    resolution_label: &str,
    batch: Option<&super::net::TrackedBatch>,
    policy: TileFetchPolicy<'_>,
) -> SurfaceResult<super::cache::TileCandidate> {
    let bypass_cache = policy.bypass_cache;
    if !bypass_cache && let Some(candidate) = super::cache::read_tile(base_url, key)? {
        return Ok(candidate);
    }
    let flight_key = format!("{base_url}ept-data/{key}.laz");
    let never_canceled = AtomicBool::new(false);
    let asset = super::cache::ASSET_COORDINATOR.coordinate_asset(
        &flight_key,
        policy.cancel.unwrap_or(&never_canceled),
        || {
            if !bypass_cache && let Some(candidate) = super::cache::read_tile(base_url, key)? {
                return Ok(super::cache::CoordinatedAsset {
                    bytes: candidate.bytes,
                    persisted: true,
                });
            }
            let urls = super::mirrors::asset_urls(
                base_url,
                &format!("ept-data/{key}.laz"),
                policy.mirrors,
            );
            let dl_type = lidar_download_type(None);
            let response = super::mirrors::fetch_first(&urls, |url| {
                super::net::tile_get(
                    url,
                    &dl_type,
                    geo_bounds,
                    resolution_label,
                    batch,
                    policy.cancel,
                )
            })?;
            // Keep the transport's aggregate byte charge through capacity waits
            // and disk publication, rather than releasing it into unbounded saves.
            let bytes = response.as_slice();
            let path = super::cache::tile_path(base_url, key);
            if let Some(batch) = batch {
                batch.activity("Checking local tile inventory / storage capacity");
            }
            let _reservation = path
                .as_ref()
                .map(|path| {
                    crate::engine::disk_cache::reserve_storage(
                        crate::engine::disk_cache::CacheCategory::PointClouds,
                        path,
                        bytes.len() as u64,
                        || {
                            crate::engine::download_tracker::current_task_active()
                                && batch.is_none_or(|batch| batch.is_active())
                                && policy
                                    .cancel
                                    .is_none_or(|flag| !flag.load(Ordering::Acquire))
                        },
                    )
                })
                .transpose()
                .map_err(|error| match error {
                    crate::engine::disk_cache::StorageAdmissionError::Canceled => {
                        SurfaceError::canceled()
                    }
                    crate::engine::disk_cache::StorageAdmissionError::Capacity(error) => {
                        SurfaceError::new(SurfaceErrorCode::SurfaceTooLarge, error.to_string())
                    }
                })?;
            // Prefetch stores candidates. Only successful native extraction validates
            // their support; failed decode compare-invalidates this exact payload.
            if let Some(batch) = batch {
                batch.activity("Saving tile and updating local inventory");
            }
            let stored = super::cache::store_tile(base_url, key, bytes);
            memory::admit_bytes(
                (response.capacity_bytes() as u64)
                    .saturating_mul(2)
                    .saturating_add(memory::ENCODED_IO_BYTES),
            )?;
            let mut owned = Vec::new();
            memory::reserve_encoded(&mut owned, bytes.len(), super::cache::MAX_TILE_BYTES)?;
            owned.extend_from_slice(bytes);
            Ok(super::cache::CoordinatedAsset {
                bytes: owned,
                persisted: stored,
            })
        },
    )?;
    if policy.require_cache && !asset.persisted {
        return Err(SurfaceError::new(
            SurfaceErrorCode::CacheSerializationFailed,
            "Downloaded LiDAR tile could not be saved; check cache access and available disk space",
        ));
    }
    Ok(super::cache::TileCandidate::new(asset.bytes, false))
}

/// Client for reads that are index-only. Shorter timeout than a point-cloud
/// fetch because these are small documents and planning should not hang.
fn planning_client() -> SurfaceResult<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|error| {
            SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                format!("failed to initialize HTTP client: {error}"),
            )
        })
}

/// The dataset root a node key hangs off, derived from its `ept.json` URL. Always ends in `/`.
pub fn base_url_of(ept_url: &str) -> String {
    if ept_url.ends_with('/') {
        return ept_url.to_string();
    }
    let mut parts: Vec<&str> = ept_url.split('/').collect();
    parts.pop(); // remove ept.json
    format!("{}/", parts.join("/"))
}

/// Names every tile a set of areas needs from one dataset, without fetching any
/// of them.
///
/// Walks one actual request/acquisition, including all of its crop tiles.
/// Cached hierarchy pages can be shared between requests, but each request
/// keeps its independently selected depth and 4096-node budget.
///
/// Reads only the dataset header and hierarchy pages (cached on disk), never point data.
/// Blocking network I/O; worker threads only. The result is frozen and digest-protected.
pub fn plan_tiles(
    ept_url: &str,
    frame: &LocalFrame,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    resolution_m: f64,
    cancel: &AtomicBool,
) -> SurfaceResult<PlannedTiles> {
    geometry::validate_extraction(frame, rings, crops, resolution_m)?;
    if cancel.load(Ordering::Acquire) || !crate::engine::download_tracker::current_task_active() {
        return Err(SurfaceError::canceled());
    }
    let mirrors = super::mirrors::configured_for(&base_url_of(ept_url));
    plan_tiles_with_mirrors(ept_url, frame, rings, crops, resolution_m, cancel, mirrors)
}
fn plan_tiles_with_mirrors(
    ept_url: &str,
    frame: &LocalFrame,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    resolution_m: f64,
    cancel: &AtomicBool,
    asset_mirrors: Option<Vec<crate::engine::geodata_sources::MirrorEndpoint>>,
) -> SurfaceResult<PlannedTiles> {
    geometry::validate_extraction(frame, rings, crops, resolution_m)?;
    if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active() {
        return Err(SurfaceError::canceled());
    }
    if rings.is_empty() || crops.is_empty() {
        return Err(geometry::invalid_geometry("empty EPT request"));
    }
    let client = planning_client()?;
    let base_url = base_url_of(ept_url);
    // Bounds are only used to label a download in the UI, and planning issues
    // none, so the whole planned area is a fair enough label for the index
    // reads that do happen on a cold cache.
    let geo_bounds = geographic_bounds(frame, union_of(crops));
    let header: EptHeader = fetch_dataset_document_with_mirrors(
        &client,
        &base_url,
        "ept",
        ept_url,
        geo_bounds,
        cancel,
        asset_mirrors.as_deref(),
    )?;
    let crs = header.crs()?;
    let query = NodeQuery {
        header: &header,
        crs,
        frame,
        rings,
        max_depth: header.depth_for_resolution(resolution_m, crs, frame),
        mirrors: asset_mirrors.as_deref(),
    };
    let (keys, budget_fallback) =
        collect_nodes_within_budget(&client, &base_url, query, geo_bounds, cancel)?;
    let point_counts: HashMap<String, u64> = keys.iter().cloned().collect();
    let tiles: Vec<PlannedTile> =
        super::plan::unique_in_order(keys.into_iter().map(|(key, _)| key).collect())
            .into_iter()
            .map(|key| {
                let bounds = EptNode::parse(&key)
                    .map(|node| node.local_bounds(&header, crs, frame))
                    // Keys were parsed during the walk, so the fallback is unreachable in
                    // practice; the whole-area box is the safe over-approximation.
                    .unwrap_or(union_of(crops));
                let points = point_counts.get(&key).copied().unwrap_or(0);
                PlannedTile {
                    key,
                    bounds,
                    points,
                }
            })
            .collect();
    let requested_depth = query.max_depth;
    let selected_depth = budget_fallback
        .as_ref()
        .map_or(requested_depth, |b| b.selected_depth);
    let requested_source_spacing_m = nominal_spacing_m(&header, crs, frame, requested_depth);
    let deepest_populated_depth = tiles
        .iter()
        .filter_map(|tile| EptNode::parse(&tile.key).map(|n| n.depth))
        .max();
    let mut detail = SourceDetail {
        dataset: format!("{:x}", sha2::Sha256::digest(base_url.as_bytes())),
        requested_grid_spacing_m: resolution_m,
        requested_depth,
        selected_depth,
        requested_source_spacing_m,
        selected_source_spacing_m: nominal_spacing_m(&header, crs, frame, selected_depth),
        selected_nodes: tiles.len(),
        deepest_populated_depth,
        finest_populated_spacing_m: deepest_populated_depth
            .map(|depth| nominal_spacing_m(&header, crs, frame, depth)),
        // True when even the deepest level the walk may use is coarser than the DSM grid.
        maximum_depth_limited: requested_source_spacing_m > resolution_m,
        budget_fallback: budget_fallback.clone(),
        dependency_digest: crate::engine::coverage_cache::stable_digest(&(
            "metric-ept-v1",
            &base_url,
            &header,
            frame.origin_lat,
            frame.origin_lon,
            frame.bearing_rad,
            rings,
            crops,
            resolution_m,
            requested_depth,
            selected_depth,
            &tiles,
        )),
    };
    if header.srs.horizontal.as_deref().is_none_or(str::is_empty) {
        detail.dependency_digest = crate::engine::coverage_cache::stable_digest(&(
            detail.dependency_digest,
            crs,
            &header.srs.wkt,
        ));
    }
    if !detail.valid() {
        return Err(geometry::invalid_geometry("invalid EPT metric detail"));
    }
    let integrity = crate::engine::coverage_cache::stable_digest(&(
        &tiles,
        &detail,
        &budget_fallback,
        &asset_mirrors,
        1.0_f64,
    ));
    Ok(PlannedTiles {
        integrity,
        tiles,
        budget_fallback,
        detail,
        base_url,
        asset_mirrors,
        frame: *frame,
        rings: rings.to_vec(),
        crops: crops.to_vec(),
        crs,
        vertical_scale_m: 1.0,
    })
}

/// A tile the walk found, with the local-frame box it covers.
///
/// The box is carried out of the walk rather than recomputed later because
/// working it out needs the dataset header and CRS, which only the walk has in
/// hand. It is what lets a plan say which request wanted which tile.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PlannedTile {
    /// EPT node key, `depth-x-y-z`.
    pub key: String,
    /// `(min_x, max_x, min_y, max_y)` in the plan's local frame, metres.
    pub bounds: (f64, f64, f64, f64),
    /// Point count declared by the EPT hierarchy, before LAZ compression.
    pub points: u64,
}

/// The smallest box containing every planned area, for labelling only. For an empty slice the
/// result is the inverted `(MAX, MIN, MAX, MIN)` sentinel, so callers reject empty crops first.
fn union_of(crops: &[(f64, f64, f64, f64)]) -> (f64, f64, f64, f64) {
    crops.iter().fold(
        (f64::MAX, f64::MIN, f64::MAX, f64::MIN),
        |acc, &(min_x, max_x, min_y, max_y)| {
            (
                acc.0.min(min_x),
                acc.1.max(max_x),
                acc.2.min(min_y),
                acc.3.max(max_y),
            )
        },
    )
}

pub(crate) enum TileFetchProgress {
    Ready(String),
    Unavailable(SurfaceError),
    /// Flush throttled readiness while other transfers remain silent.
    Idle,
}

/// Receives completion messages on the owning worker, so slow peers cannot hold
/// back readiness. The finite channel bounds unconsumed outcomes.
fn stream_tile_results<T: Sync>(
    tiles: &[T],
    fetch: impl Fn(&T) -> SurfaceResult<String> + Sync + Send,
    mut report: impl FnMut(TileFetchProgress),
) -> SurfaceResult<usize> {
    let policy = crate::engine::download_tracker::current_download_policy();
    let task = crate::engine::download_tracker::current_task_cancellation();
    let abort = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::sync_channel(FETCH_BATCH);
        let abort = &abort;
        scope.spawn(move || {
            tiles.par_iter().for_each(|tile| {
                if abort.load(Ordering::Acquire) {
                    return;
                }
                let work = || {
                    crate::engine::download_tracker::with_download_policy(policy, || fetch(tile))
                };
                let result = if let Some(task) = task.clone() {
                    crate::engine::download_tracker::with_task_cancellation(task, work)
                } else {
                    work()
                };
                let _ = send.send(result);
            });
        });
        let mut ready = 0;
        let mut fatal = None;
        loop {
            let result = match receive.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok(result) => result,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    report(TileFetchProgress::Idle);
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };
            match result {
                Ok(key) => {
                    ready += 1;
                    report(TileFetchProgress::Ready(key));
                }
                Err(error) if super::report::fatal(&error) => {
                    abort.store(true, Ordering::Release);
                    fatal.get_or_insert(error);
                }
                Err(error) => report(TileFetchProgress::Unavailable(error)),
            }
        }
        fatal.map_or(Ok(ready), Err)
    })
}

#[cfg(test)]
mod prefetch_progress_tests {
    use super::*;

    #[test]
    fn idle_tick_flushes_pending_readiness_before_a_silent_peer_finishes() {
        let (acknowledge, received) = std::sync::mpsc::sync_channel(1);
        let received = std::sync::Mutex::new(received);
        let mut pending = false;
        let mut failed = false;
        let count = stream_tile_results(
            &[0, 1],
            |tile| {
                if *tile == 1
                    && received
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .is_err()
                {
                    return Err(SurfaceError::new(
                        SurfaceErrorCode::SurfaceIncomplete,
                        "pending readiness was never flushed",
                    ));
                }
                Ok(tile.to_string())
            },
            |event| match event {
                TileFetchProgress::Ready(key) if key == "0" => pending = true,
                TileFetchProgress::Idle if pending => {
                    pending = false;
                    acknowledge.send(()).unwrap();
                }
                TileFetchProgress::Unavailable(_) => failed = true,
                _ => {}
            },
        )
        .unwrap();
        assert!(!failed);
        assert_eq!(count, 2);
    }

    #[test]
    fn completed_peer_is_reported_before_the_slow_peer_finishes() {
        let (acknowledge, received) = std::sync::mpsc::sync_channel(1);
        let received = std::sync::Mutex::new(received);
        let mut failed = false;
        let count = stream_tile_results(
            &[0, 1],
            |tile| {
                if *tile == 1
                    && received
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .is_err()
                {
                    return Err(SurfaceError::new(
                        SurfaceErrorCode::SurfaceIncomplete,
                        "completed peer was hidden by a batch barrier",
                    ));
                }
                Ok(tile.to_string())
            },
            |event| match event {
                TileFetchProgress::Unavailable(_) => failed = true,
                TileFetchProgress::Ready(key) if key == "0" => {
                    acknowledge.send(()).unwrap();
                }
                _ => {}
            },
        )
        .unwrap();
        assert!(
            !failed,
            "a slow tile prevented completed readiness from being published"
        );
        assert_eq!(count, 2);
    }

    #[test]
    fn unavailable_tile_is_reported_without_crediting_it_as_ready() {
        let mut ready = Vec::new();
        let mut failures = Vec::new();
        let count = stream_tile_results(
            &[0, 1],
            |tile| {
                if *tile == 1 {
                    Err(SurfaceError::new(
                        SurfaceErrorCode::PdalFailed,
                        "missing tile",
                    ))
                } else {
                    Ok("ready".to_string())
                }
            },
            |event| match event {
                TileFetchProgress::Ready(key) => ready.push(key),
                TileFetchProgress::Unavailable(error) => failures.push(error),
                TileFetchProgress::Idle => {}
            },
        )
        .unwrap();
        assert_eq!(count, 1);
        assert_eq!(ready, ["ready"]);
        assert_eq!(failures.len(), 1);
    }
}

/// Downloads named tiles into the store without building anything from them.
///
/// The plan already knows which tiles are missing, so fetching them as one
/// phase gives a run a total it can report against and lets the whole download
/// be paused, resumed or refused as a unit. Every surface built afterwards
/// reads from disk, so the network cost of a run is paid here, once.
///
/// A tile that fails on its own is not fatal: an acquisition can stop part-way,
/// and the surface build behind this still checks it ended up with data. A
/// *refusal* — offline, or canceled — is fatal, because carrying on would
/// quietly build surfaces out of whatever happened to arrive.
///
/// Returns how many tiles arrived; `on_batch` receives each ready key immediately.
/// Blocking; worker threads only. This path reads the live header, unlike
/// `warm_planned_tiles_progress`.
pub fn warm_tiles(
    base_url: &str,
    keys: &[String],
    frame: &LocalFrame,
    bounds: crate::engine::terrain::RasterBounds,
    cancel: &AtomicBool,
    download_generation: Option<u64>,
    mut on_batch: impl FnMut(&[String]),
) -> SurfaceResult<usize> {
    frame.validate()?;
    if keys.iter().any(|key| EptNode::parse(key).is_none()) {
        return Err(geometry::invalid_geometry("invalid EPT dependency key"));
    }
    if keys.is_empty() {
        return Ok(0);
    }
    let asset_mirrors = super::mirrors::configured_for(base_url);
    let client = planning_client()?;
    let ept_url = format!("{base_url}ept.json");
    let header: EptHeader = fetch_dataset_document_with_mirrors(
        &client,
        base_url,
        "ept",
        &ept_url,
        bounds,
        cancel,
        asset_mirrors.as_deref(),
    )?;
    let crs = header.crs()?;

    // One progress entry for the whole phase rather than thousands of tiles.
    let batch_type = lidar_download_type(Some("prefetch"));
    let tracker = match download_generation {
        Some(generation) => super::net::TrackedBatch::new_for_generation(
            &batch_type,
            bounds,
            "1 m LiDAR grid",
            generation,
        ),
        None => super::net::TrackedBatch::new(&batch_type, bounds, "1 m LiDAR grid"),
    }
    .ok_or_else(super::net::refuse_start)?;

    stream_tile_results(
        keys,
        |key| {
            if cancel.load(Ordering::Acquire) || !tracker.is_active() {
                return Err(SurfaceError::canceled());
            }
            let tile_bounds = EptNode::parse(key)
                .map(|node| geographic_bounds(frame, node.local_bounds(&header, crs, frame)))
                .unwrap_or(bounds);
            fetch_tile_candidate(
                &client,
                base_url,
                key,
                tile_bounds,
                "1 m LiDAR grid",
                Some(tracker.as_ref()),
                TileFetchPolicy {
                    bypass_cache: false,
                    mirrors: asset_mirrors.as_deref(),
                    cancel: Some(cancel),
                    require_cache: true,
                },
            )
            .map(|_| key.clone())
        },
        |event| {
            if let TileFetchProgress::Ready(key) = event {
                on_batch(&[key]);
            }
        },
    )
}

/// Fetches frozen dependencies without consulting mutable header/hierarchy files.
///
/// Only tiles in both `keys` and the plan are fetched. Returns the count fetched and reports
/// each completion through `progress`. `generation` defaults to the caller's current download
/// generation, so a Cancel All after planning stops the fetch. Worker threads only.
pub(crate) fn warm_planned_tiles_progress(
    plan: &PlannedTiles,
    keys: &[String],
    cancel: &AtomicBool,
    generation: Option<u64>,
    mut progress: impl FnMut(TileFetchProgress),
) -> SurfaceResult<usize> {
    plan.validate_integrity()?;
    if keys.is_empty() {
        return Ok(0);
    }
    let client = planning_client()?;
    let bounds = geographic_bounds(&plan.frame, union_of(&plan.crops));
    let label = format!(
        "{:.1} m grid; ~{:.1} m EPT",
        plan.detail.requested_grid_spacing_m, plan.detail.selected_source_spacing_m
    );
    let generation =
        generation.unwrap_or_else(crate::engine::download_tracker::current_download_generation);
    let batch_type = lidar_download_type(Some("prefetch"));
    let tracker = super::net::current_transfer_batch()
        .or_else(|| {
            super::net::TrackedBatch::new_for_generation(&batch_type, bounds, &label, generation)
        })
        .ok_or_else(super::net::refuse_start)?;
    let wanted: HashSet<_> = keys.iter().collect();
    let tiles: Vec<_> = plan
        .tiles
        .iter()
        .filter(|tile| wanted.contains(&tile.key))
        .collect();
    stream_tile_results(
        &tiles,
        |tile| {
            if cancel.load(Ordering::Acquire) || !tracker.is_active() {
                return Err(SurfaceError::canceled());
            }
            fetch_tile_candidate(
                &client,
                &plan.base_url,
                &tile.key,
                geographic_bounds(&plan.frame, tile.bounds),
                &label,
                Some(tracker.as_ref()),
                TileFetchPolicy {
                    bypass_cache: false,
                    mirrors: plan.asset_mirrors.as_deref(),
                    cancel: Some(cancel),
                    require_cache: true,
                },
            )
            .map(|_| tile.key.clone())
        },
        |event| {
            match &event {
                TileFetchProgress::Unavailable(_) => {
                    tracker.activity("Tile unavailable; continuing remaining tiles")
                }
                TileFetchProgress::Ready(_) => {
                    tracker.activity("Tile saved; fetching remaining tiles")
                }
                TileFetchProgress::Idle => {}
            }
            progress(event);
        },
    )
}

/// Streams an EPT dataset over HTTP and extracts one DSM/DTM pair per crop.
///
/// The crops are the tiles the request was cut into, not its envelope. A long
/// diagonal link therefore downloads and rasterizes its corridor rather than the
/// far larger square that contains it.
///
/// Blocking; worker threads only. See [`build_surfaces_from_ept_url`] for the report variant.
pub fn extract_surfaces_from_ept_url(
    ept_url: &str,
    frame: &LocalFrame,
    resolution_m: f64,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    cancel: &AtomicBool,
) -> SurfaceResult<Vec<SurfacePair>> {
    build_surfaces_from_ept_url(ept_url, frame, resolution_m, rings, crops, cancel)
        .map(|build| build.pairs)
}

/// One native pass per candidate, and at most one online replacement of a
/// corrupt cached candidate. Nothing is ingested until its whole node succeeds.
pub fn build_surfaces_from_ept_url(
    ept_url: &str,
    frame: &LocalFrame,
    resolution_m: f64,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    cancel: &AtomicBool,
) -> SurfaceResult<SurfaceBuild> {
    build_surfaces_from_ept_url_for_generation(
        ept_url,
        frame,
        resolution_m,
        rings,
        crops,
        cancel,
        crate::engine::download_tracker::current_download_generation(),
    )
}

/// [`build_surfaces_from_ept_url`] pinned to a Cancel All `generation`; a stale one is
/// `Canceled` before any network work.
pub fn build_surfaces_from_ept_url_for_generation(
    ept_url: &str,
    frame: &LocalFrame,
    resolution_m: f64,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    cancel: &AtomicBool,
    generation: u64,
) -> SurfaceResult<SurfaceBuild> {
    if !crate::engine::download_tracker::is_cancel_generation_current(generation) {
        return Err(SurfaceError::canceled());
    }
    let plan = crate::engine::download_tracker::with_download_generation(generation, || {
        plan_tiles(ept_url, frame, rings, crops, resolution_m, cancel)
    })?;
    build_surfaces_from_plan(&plan, cancel, generation)
}

/// Builds surfaces from an already frozen plan, reading tiles from disk and fetching any that
/// are missing. Reserves build memory first, then gap-fills the pairs. A node that fails alone
/// is recorded in the report and its area marked as failed source; only fatal errors abort.
/// Blocking and CPU-heavy; worker threads only.
pub fn build_surfaces_from_plan(
    plan: &PlannedTiles,
    cancel: &AtomicBool,
    generation: u64,
) -> SurfaceResult<SurfaceBuild> {
    runtime::with_build_reservation(cancel, || {
        let build = runtime::install(cancel, || {
            build_surfaces_from_plan_inner(plan, cancel, generation)
        })?;
        runtime::finish_build(build, cancel)
    })
}

fn build_surfaces_from_plan_inner(
    plan: &PlannedTiles,
    cancel: &AtomicBool,
    generation: u64,
) -> SurfaceResult<SurfaceBuild> {
    plan.validate_integrity()?;
    if cancel.load(Ordering::Relaxed)
        || !crate::engine::download_tracker::current_task_active()
        || !crate::engine::download_tracker::is_cancel_generation_current(generation)
    {
        return Err(SurfaceError::canceled());
    }
    memory::WorkingSet::for_crops(&plan.crops, plan.detail.requested_grid_spacing_m)?.admit()?;
    let mut pairs = surface_pairs_for_crops(&plan.crops, plan.detail.requested_grid_spacing_m)?;
    let report = ingest_surfaces_from_plan(plan, cancel, generation, &mut pairs)?;
    Ok(SurfaceBuild { pairs, report })
}

/// Appends one frozen EPT selection to an acquisition's unfinished shared surfaces.
/// The caller finishes only after every intersecting tile/root has contributed.
fn ingest_surfaces_from_plan(
    plan: &PlannedTiles,
    cancel: &AtomicBool,
    generation: u64,
    pairs: &mut [SurfacePair],
) -> SurfaceResult<super::report::SurfaceBuildReport> {
    plan.validate_integrity()?;
    use super::report::{FailedNode, FailureStage, SurfaceBuildReport, fatal};
    let frame = &plan.frame;
    let rings = &plan.rings;
    let crops = &plan.crops;
    let crs = plan.crs;
    let resolution_m = plan.detail.requested_grid_spacing_m;
    let base_url = &plan.base_url;
    let check = || {
        if cancel.load(Ordering::Relaxed)
            || !crate::engine::download_tracker::current_task_active()
            || !crate::engine::download_tracker::is_cancel_generation_current(generation)
        {
            Err(SurfaceError::canceled())
        } else {
            Ok(())
        }
    };
    check()?;
    let mut report = SurfaceBuildReport::default();
    if crops.is_empty() {
        return Ok(report);
    }
    let working = memory::WorkingSet::for_crops(&plan.crops, plan.detail.requested_grid_spacing_m)?;
    let metadata = memory::add(
        plan.retained_bytes().saturating_mul(2),
        memory::mul(plan.tiles.len(), 2048)?,
    )?;
    memory::admit_bytes(memory::add(working.peak, metadata)?)?;
    let candidate_available =
        memory::available().saturating_sub(memory::add(working.ingest_held, metadata)?);
    let client = planning_client()?;
    let geo_bounds = geographic_bounds(frame, union_of(crops));
    let resolution_label = format!("{resolution_m:.1} m LiDAR grid");
    if let Some(fallback) = &plan.budget_fallback {
        report_budget_fallback(base_url, fallback);
    }
    report.selected_nodes = plan.tiles.len() as u64;
    report
        .failed_nodes
        .try_reserve_exact(plan.tiles.len())
        .map_err(|error| SurfaceError::new(SurfaceErrorCode::SurfaceTooLarge, error.to_string()))?;
    let mut journal = memory::NodeJournal::new(pairs)?;
    let batch_type = lidar_download_type(Some("batch"));
    let batch_tracker = super::net::TrackedBatch::new_for_generation(
        &batch_type,
        geo_bounds,
        &resolution_label,
        generation,
    );
    let _batch_leases =
        super::cache::lease_tiles(base_url, plan.tiles.iter().map(|tile| tile.key.as_str()));
    // Independent readers share the configured CPU pool and remaining memory.
    // Fewer than two admitted readers keeps the streaming journal path.
    let workers = runtime::current_config().workers;
    let mut pending = std::collections::VecDeque::new();
    // Parallel staging is byte-bounded separately from the retained journal.
    // Large nodes keep the original chunk/journal path without partial commits.
    for (number, tile) in plan.tiles.iter().enumerate() {
        check()?;
        let mut staged_corruption = false;
        // `pending` holds outcomes of the current wave for the tiles that follow this one.
        let slots = compiler::cpu::decode_wave_width(
            workers,
            candidate_available,
            plan.tiles.len() - number,
        );
        if slots >= 2 && pending.is_empty() {
            let end = number + slots;
            pending.extend(compiler::cpu::decode_wave(compiler::cpu::DecodeWave {
                plan,
                tiles: &plan.tiles[number..end],
                pairs,
                client: &client,
                batch: batch_tracker.as_deref(),
                allowance: candidate_available / slots as u64,
                cancel,
                generation,
            })?);
        }
        if let Some(outcome) = pending.pop_front() {
            match outcome {
                compiler::cpu::NodeOutcome::Complete {
                    aggregate,
                    recovered,
                } => {
                    check()?;
                    let accepted = aggregate.accepted;
                    aggregate.commit_cancellable(pairs, cancel)?;
                    check()?;
                    report.decoded_nodes += 1;
                    report.empty_nodes += u64::from(accepted == 0);
                    report.accepted_points = report.accepted_points.saturating_add(accepted);
                    report.recovered_nodes += u64::from(recovered);
                    report.cache_corruptions += u64::from(recovered);
                    continue;
                }
                compiler::cpu::NodeOutcome::Failed(failure, corrupted) => {
                    report.cache_corruptions += u64::from(corrupted);
                    for pair in pairs.iter_mut() {
                        pair.mark_failed_region(tile.bounds, cancel)?;
                    }
                    report.failed_nodes.push(failure);
                    continue;
                }
                compiler::cpu::NodeOutcome::Sequential { corrupted } => {
                    staged_corruption = corrupted;
                    report.cache_corruptions += u64::from(corrupted);
                }
            }
        }
        let key = &tile.key;
        let bounds = tile.bounds;
        let tile_bounds = geographic_bounds(frame, bounds);
        let _lease = super::cache::lease_tile(base_url, key);
        let mut cached_corruption = staged_corruption;
        for attempt in 1..=2 {
            check()?;
            let mut stage = FailureStage::Fetch;
            let mut candidate_identity = None;
            let mut cached = false;
            journal.begin(pairs);
            let pending_bytes = pending.len() as u64 * compiler::cpu::AGGREGATE_BYTES;
            let result: SurfaceResult<u64> =
                memory::with_available(candidate_available.saturating_sub(pending_bytes), || {
                    let read = compiler::span(compiler::BuildStage::Read, 0, 1);
                    let candidate = fetch_tile_candidate(
                        &client,
                        base_url,
                        key,
                        tile_bounds,
                        &resolution_label,
                        batch_tracker.as_deref(),
                        TileFetchPolicy {
                            bypass_cache: attempt == 2,
                            mirrors: plan.asset_mirrors.as_deref(),
                            cancel: Some(cancel),
                            require_cache: false,
                        },
                    )?;
                    drop(read);
                    cached = candidate.cached;
                    candidate_identity = Some(candidate.identity);
                    check()?;
                    stage = FailureStage::Reader;
                    let native_available =
                        memory::available().saturating_sub(candidate.bytes.capacity() as u64);
                    let mut reader = memory::with_available(native_available, || {
                        native::reader_cancellable(std::io::Cursor::new(candidate.bytes), cancel)
                    })?;
                    stage = FailureStage::Decode;
                    let points = decode_point_chunks_scaled(
                        &mut reader,
                        DecodeArea {
                            frame,
                            crs,
                            rings,
                            crops,
                        },
                        plan.vertical_scale_m,
                        cancel,
                        |chunk| journal.ingest(pairs, chunk, cancel),
                    )?;
                    check()?;
                    Ok(points)
                });
            journal.finish(pairs, result.is_ok());
            check()?;
            match result {
                Ok(points) => {
                    report.decoded_nodes += 1;
                    report.empty_nodes += u64::from(points == 0);
                    report.accepted_points = report.accepted_points.saturating_add(points);
                    report.recovered_nodes += u64::from(cached_corruption);
                    break;
                }
                Err(error) if fatal(&error) => {
                    return Err(if cached_corruption {
                        SurfaceError::new(
                            error.code,
                            format!(
                                "replacement of corrupt cached node {key} refused: {}",
                                error.detail
                            ),
                        )
                    } else {
                        error
                    });
                }
                Err(error) => {
                    if stage != FailureStage::Fetch {
                        if let Some(identity) = candidate_identity {
                            super::cache::invalidate_tile(base_url, key, identity);
                        }
                        if cached && attempt == 1 {
                            report.cache_corruptions += 1;
                            cached_corruption = true;
                            continue;
                        }
                    }
                    report.failed_nodes.push(FailedNode {
                        key: key.clone(),
                        bounds: [bounds.0, bounds.1, bounds.2, bounds.3],
                        stage,
                        error,
                        cached_candidate: cached || cached_corruption,
                        attempts: attempt,
                    });
                    for pair in pairs.iter_mut() {
                        pair.mark_failed_region(bounds, cancel)?;
                    }
                    break;
                }
            }
        }
    }
    drop(journal);
    check()?;
    Ok(report)
}

// ---------------------------------------------------------------------------
// GeoTIFF output
// ---------------------------------------------------------------------------

/// TIFF tag 33550. Three doubles: x, y, and z pixel size.
const TAG_MODEL_PIXEL_SCALE: u16 = 33_550;
/// TIFF tag 33922. Six doubles: raster (i, j, k) tied to model (x, y, z).
const TAG_MODEL_TIEPOINT: u16 = 33_922;

/// Writes the extracted surface raster to a Float32 single-band GeoTIFF.
///
/// The tiepoint and pixel-scale tags are load-bearing, not decorative:
/// `read_raster` recovers the raster's local-frame origin from them. Without
/// them every reloaded surface silently anchors at the frame origin instead of
/// its own corner, and samples are drawn from the wrong place on the ground.
///
/// Encoded into memory and stored through the terrain blob writer rather than
/// streamed to the file. A `Gray32Float` TIFF is raw `width * height * 4` bytes
/// — exactly the shuffle-then-zstd case measured at roughly half — and a DSM
/// crop is the same shape of data as the elevation tiles that path already
/// covers. Uncompressed, these were the largest thing in the cache by a wide
/// margin: 87 GB of surfaces cut from 34 GB of point clouds.
pub fn write_geotiff(path: &Path, raster: &SurfaceRaster) -> SurfaceResult<()> {
    let encoding = compiler::span(
        compiler::BuildStage::EncodeCompress,
        0,
        raster.data.len() as u64,
    );
    use tiff::encoder::{TiffEncoder, colortype};
    use tiff::tags::Tag;

    // Sized up front: the encoder grows this by reallocating otherwise, and a
    // 2560x2560 crop is 25 MB of samples plus a small header.
    let mut encoded = encoding::TiffBuffer::new(raster.data.len(), 4)?;
    let mut encoder = TiffEncoder::new(&mut encoded).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not initialize TIFF encoder: {error}"),
        )
    })?;
    let mut image = encoder
        .new_image::<colortype::Gray32Float>(raster.width as u32, raster.height as u32)
        .map_err(|error| {
            SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                format!("could not create TIFF image header: {error}"),
            )
        })?;

    let tag_error = |error: tiff::TiffError| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not write GeoTIFF georeferencing: {error}"),
        )
    };
    image
        .rows_per_strip(raster.height as u32)
        .map_err(tag_error)?;
    image
        .encoder()
        .write_tag(
            Tag::Unknown(TAG_MODEL_PIXEL_SCALE),
            &[raster.resolution_m, raster.resolution_m, 0.0][..],
        )
        .map_err(tag_error)?;
    // SurfaceRaster retains crop corners, including after decimation. The
    // reader shifts inward by half the *stored* cell size to recover centers.
    image
        .encoder()
        .write_tag(
            Tag::Unknown(TAG_MODEL_TIEPOINT),
            &[0.0, 0.0, 0.0, raster.min_x, raster.max_y, 0.0][..],
        )
        .map_err(tag_error)?;

    image.write_data(&raster.data).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not write GeoTIFF data: {error}"),
        )
    })?;

    drop(encoding);
    store_encoded(path, encoded.into_inner())
}

/// Writes an obstruction raster to a Gray8 single-band GeoTIFF.
///
/// The georeferencing is written exactly as [`write_geotiff`] does, because
/// `read_obstruction_raster` recovers the origin the same way. The difference
/// is the sample type: one byte per cell rather than four, which together with
/// dropping the second raster is what takes this store from eight bytes a pixel
/// to one.
pub fn write_obstruction_geotiff(
    path: &Path,
    raster: &geometry::ObstructionRaster,
) -> SurfaceResult<()> {
    write_u8_geotiff(
        path,
        raster.width,
        raster.height,
        raster.origin_x,
        raster.origin_y,
        raster.resolution_m,
        &raster.levels,
    )
}

/// Stores a diagnostic return-density plane beside its obstruction plane.
pub fn write_density_geotiff(path: &Path, raster: &geometry::DensityRaster) -> SurfaceResult<()> {
    write_u8_geotiff(
        path,
        raster.width,
        raster.height,
        raster.origin_x,
        raster.origin_y,
        raster.resolution_m,
        &raster.percent,
    )
}

/// The shared encode behind every byte-per-cell surface plane.
///
/// `origin_x`/`origin_y` address the *center* of cell (0, 0), matching how both
/// rasters index; the tiepoint written out is shifted back by half a cell to
/// the corner GeoTIFF expects.
fn write_u8_geotiff(
    path: &Path,
    width: usize,
    height: usize,
    origin_x: f64,
    origin_y: f64,
    resolution_m: f64,
    samples: &[u8],
) -> SurfaceResult<()> {
    let encoding = compiler::span(
        compiler::BuildStage::EncodeCompress,
        0,
        samples.len() as u64,
    );
    use tiff::encoder::{TiffEncoder, colortype};
    use tiff::tags::Tag;

    let mut encoded = encoding::TiffBuffer::new(samples.len(), 1)?;
    let mut encoder = TiffEncoder::new(&mut encoded).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not initialize TIFF encoder: {error}"),
        )
    })?;
    let mut image = encoder
        .new_image::<colortype::Gray8>(width as u32, height as u32)
        .map_err(|error| {
            SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                format!("could not create TIFF image header: {error}"),
            )
        })?;

    let tag_error = |error: tiff::TiffError| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not write GeoTIFF georeferencing: {error}"),
        )
    };
    image.rows_per_strip(height as u32).map_err(tag_error)?;
    image
        .encoder()
        .write_tag(
            Tag::Unknown(TAG_MODEL_PIXEL_SCALE),
            &[resolution_m, resolution_m, 0.0][..],
        )
        .map_err(tag_error)?;
    // This raster indexes cell centers, so the tiepoint shifts out by half a
    // cell to address the upper-left pixel's corner, as GeoTIFF requires.
    let half = resolution_m / 2.0;
    image
        .encoder()
        .write_tag(
            Tag::Unknown(TAG_MODEL_TIEPOINT),
            &[0.0, 0.0, 0.0, origin_x - half, origin_y + half, 0.0][..],
        )
        .map_err(tag_error)?;

    image.write_data(samples).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not write GeoTIFF data: {error}"),
        )
    })?;

    drop(encoding);
    store_encoded(path, encoded.into_inner())
}

/// Stores an encoded TIFF through the terrain blob writer and counts the bytes against the
/// disk-cache write tally.
fn store_encoded(path: &Path, bytes: Vec<u8>) -> SurfaceResult<()> {
    encoding::write_blob(path, &bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn raster_memory_local_snapshot_seals_allocation_metadata_before_native_reader() {
        use std::io::{Seek, SeekFrom, Write};
        let file = tempfile::NamedTempFile::with_suffix(".las").unwrap();
        let bytes = native_las_returns(&[native_return(0.0, 2), native_return(6.0, 6)]);
        std::fs::write(file.path(), &bytes).unwrap();
        let path = file.path().to_owned();
        native::AFTER_VALIDATION.with(|hook| {
            hook.replace(Some(Box::new(move || {
                let mut original = std::fs::OpenOptions::new().write(true).open(path).unwrap();
                // Change an actual allocation-driving VLR count after the
                // prevalidation, before las::Reader re-reads the LAS header.
                original.seek(SeekFrom::Start(100)).unwrap();
                original.write_all(&100_u32.to_le_bytes()).unwrap();
                original.flush().unwrap();
            })));
        });
        let build = build_surfaces_from_laz(
            file.path(),
            &LocalFrame::centered(0.0, 0.0),
            Some(SourceCrs::WebMercator),
            1.0,
            &[vec![(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]],
            &[(0.0, 8.0, 0.0, 8.0)],
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(build.report.accepted_points, 2);
        assert_eq!(build.pairs[0].dsm.data[0], 6.0);
        let changed = std::fs::read(file.path()).unwrap();
        assert_eq!(&changed[100..104], &100_u32.to_le_bytes());
        assert!(native::reader(std::io::Cursor::new(changed)).is_err());
    }

    #[test]
    fn raster_memory_small_local_source_succeeds_with_256_mib() {
        let file = tempfile::NamedTempFile::with_suffix(".las").unwrap();
        std::fs::write(file.path(), native_las_returns(&[native_return(0.0, 2)])).unwrap();
        let build = memory::with_available(256 * 1024 * 1024, || {
            build_surfaces_from_laz(
                file.path(),
                &LocalFrame::centered(0.0, 0.0),
                Some(SourceCrs::WebMercator),
                1.0,
                &[vec![(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]],
                &[(0.0, 8.0, 0.0, 8.0)],
                &AtomicBool::new(false),
            )
        })
        .unwrap();
        assert_eq!(build.report.accepted_points, 1);
    }

    #[test]
    fn cpu_finish_honors_native_cancel_flag() {
        let pair = surface_pairs_for_crops(&[(0.0, 8.0, 0.0, 8.0)], 1.0)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            pair.finish_cpu_cancellable(&AtomicBool::new(true))
                .err()
                .unwrap()
                .code,
            SurfaceErrorCode::Canceled
        );
    }

    #[test]
    fn raster_memory_small_ept_source_succeeds_with_256_mib() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let base = "http://127.0.0.1:9/low-memory/";
        let body = native_las_returns(&[native_return(0.0, 2)]);
        seed_ept(base, &[("0-0-0-0", &body)]);
        let frame = LocalFrame::centered(0.0, 0.0);
        let rings = [vec![(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]];
        let cancel = AtomicBool::new(false);
        let plan = plan_tiles(
            &format!("{base}ept.json"),
            &frame,
            &rings,
            &[(0.0, 8.0, 0.0, 8.0)],
            1.0,
            &cancel,
        )
        .unwrap();
        let result = memory::with_available(256 * 1024 * 1024, || {
            build_surfaces_from_plan(
                &plan,
                &cancel,
                crate::engine::download_tracker::cancel_all_generation(),
            )
        });
        assert_eq!(result.unwrap().report.accepted_points, 1);
        let working = memory::WorkingSet::for_crops(&plan.crops, 1.0).unwrap();
        let metadata = plan.retained_bytes() * 2 + plan.tiles.len() as u64 * 2048;
        let exact = working.peak + metadata + body.len() as u64;
        let refused = memory::with_available(exact - 1, || {
            build_surfaces_from_plan(
                &plan,
                &cancel,
                crate::engine::download_tracker::cancel_all_generation(),
            )
        })
        .err()
        .unwrap();
        assert_eq!(refused.code, SurfaceErrorCode::SurfaceTooLarge);
        // Memory refusal is fatal, not corrupt data: preserve the candidate
        // and do not download a replacement or publish partial source support.
        assert_eq!(
            super::super::cache::read_tile(base, "0-0-0-0")
                .unwrap()
                .unwrap()
                .bytes,
            body
        );
        assert_eq!(
            memory::with_available(exact, || {
                build_surfaces_from_plan(
                    &plan,
                    &cancel,
                    crate::engine::download_tracker::cancel_all_generation(),
                )
            })
            .unwrap()
            .report
            .accepted_points,
            1
        );
    }

    #[test]
    fn raster_memory_rejected_stream_cancellation_does_not_wait_for_a_full_chunk() {
        use std::io::{Read, Seek};
        use std::sync::Arc;
        struct CancelRead {
            bytes: std::io::Cursor<Vec<u8>>,
            cancel: Arc<AtomicBool>,
            trigger: u64,
        }
        impl Read for CancelRead {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let count = self.bytes.read(out)?;
                if self.bytes.position() >= self.trigger {
                    self.cancel.store(true, Ordering::Relaxed);
                }
                Ok(count)
            }
        }
        impl Seek for CancelRead {
            fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
                self.bytes.seek(to)
            }
        }
        let mut rejected = native_return(0.0, 2);
        rejected.is_withheld = true;
        let bytes = native_las_returns(&vec![rejected; 10_000]);
        let header = las::raw::Header::read_from(bytes.as_slice()).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut reader = Reader::new(CancelRead {
            bytes: std::io::Cursor::new(bytes),
            cancel: cancel.clone(),
            trigger: u64::from(header.offset_to_point_data)
                + 2000 * u64::from(header.point_data_record_length),
        })
        .unwrap();
        let frame = LocalFrame::centered(0.0, 0.0);
        let result = decode_point_chunks(
            &mut reader,
            DecodeArea {
                frame: &frame,
                crs: SourceCrs::WebMercator,
                rings: &[],
                crops: &[],
            },
            &cancel,
            |_| panic!("withheld returns must not reach ingestion"),
        );
        assert_eq!(result.unwrap_err().code, SurfaceErrorCode::Canceled);
        assert!(reader.seek(10_000).is_ok());
    }

    #[test]
    fn raster_memory_native_small_clouds_and_saturated_tallies_are_chunk_independent() {
        let frame = LocalFrame::centered(0.0, 0.0);
        let crops = [(0.0, 8.0, 0.0, 8.0)];
        let rings = vec![vec![(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]];
        for classified in [false, true] {
            for count in [17, 65_537] {
                let mut returns = vec![native_return(12.0, 6); count];
                returns[0] = native_return(0.0, if classified { 2 } else { 6 });
                returns[1] = native_return(0.0, 9);
                let bytes = native_returns(&returns, true);
                let mut expected = None;
                for chunk in [2, 7, 64, 4096] {
                    let mut pairs = surface_pairs_for_crops(&crops, 1.0).unwrap();
                    let mut reader = native::reader(std::io::Cursor::new(bytes.clone())).unwrap();
                    TEST_CHUNK_POINTS.with(|size| size.set(chunk));
                    let result = decode_point_chunks(
                        &mut reader,
                        DecodeArea {
                            frame: &frame,
                            crs: SourceCrs::WebMercator,
                            rings: &rings,
                            crops: &crops,
                        },
                        &AtomicBool::new(false),
                        |points| {
                            ingest_into_tiles(&mut pairs, points);
                            Ok(())
                        },
                    );
                    TEST_CHUNK_POINTS.with(|size| size.set(memory::CHUNK_POINTS));
                    assert_eq!(result.unwrap(), count as u64);
                    let pair = pairs.pop().unwrap().finish().unwrap();
                    assert_eq!(pair.occupancy.total[0], count.min(u16::MAX as usize) as u16);
                    let actual = (
                        pair.dsm.data.clone(),
                        pair.dtm.data.clone(),
                        pair.support.cells.clone(),
                        pair.occupancy.total.clone(),
                        pair.occupancy.bare.clone(),
                        pair.density().percent,
                        pair.obstruction().levels,
                    );
                    if let Some(expected) = &expected {
                        assert_eq!(&actual, expected);
                    } else {
                        expected = Some(actual);
                    }
                }
            }
        }
    }

    #[test]
    fn raster_memory_native_chunks_preserve_all_planes_across_crop_resets() {
        let mut returns = Vec::new();
        for index in 0..10_003 {
            let mut point = native_return(
                (index % 31) as f64 + 80.0,
                if index == 10_002 { 2 } else { 6 },
            );
            point.x = if index % 3 == 0 { 20.5 } else { 4.5 };
            point.is_synthetic = index % 7 == 0;
            point.is_overlap = index % 11 == 0;
            returns.push(point);
        }
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("many.laz");
        std::fs::write(&path, native_returns(&returns, true)).unwrap();
        let frame = LocalFrame::centered(0.0, 0.0);
        let rings = vec![vec![
            (0.0, 0.0),
            (28.0, 0.0),
            (28.0, 8.0),
            (0.0, 8.0),
            (0.0, 0.0),
        ]];
        let crops = [
            (0.0, 8.0, 0.0, 8.0),
            (4.0, 12.0, 0.0, 8.0),
            (20.0, 28.0, 0.0, 8.0),
        ];
        let mut expected = None;
        for chunk in [4096, 1, 2, 7, 64, 513] {
            TEST_CHUNK_POINTS.with(|size| size.set(chunk));
            let build = build_surfaces_from_laz(
                &path,
                &frame,
                Some(SourceCrs::WebMercator),
                1.0,
                &rings,
                &crops,
                &AtomicBool::new(false),
            );
            TEST_CHUNK_POINTS.with(|size| size.set(memory::CHUNK_POINTS));
            let build = build.unwrap();
            assert_eq!(build.report.accepted_points, 10_003);
            let actual: Vec<_> = build
                .pairs
                .iter()
                .map(|p| {
                    (
                        p.dsm.data.clone(),
                        p.dtm.data.clone(),
                        p.occupancy.total.clone(),
                        p.occupancy.bare.clone(),
                        p.support.cells.clone(),
                        p.obstruction().levels,
                        p.density().percent,
                    )
                })
                .collect();
            if let Some(expected) = &expected {
                assert_eq!(&actual, expected, "chunk size {chunk}");
            } else {
                expected = Some(actual);
            }
        }
    }

    #[test]
    fn raster_memory_late_decode_failure_rolls_back_every_crop_and_counter() {
        let frame = LocalFrame::centered(0.0, 0.0);
        let rings = vec![vec![
            (0.0, 0.0),
            (28.0, 0.0),
            (28.0, 8.0),
            (0.0, 8.0),
            (0.0, 0.0),
        ]];
        let crops = [(0.0, 8.0, 0.0, 8.0), (20.0, 28.0, 0.0, 8.0)];
        let mut pairs = surface_pairs_for_crops(&crops, 1.0).unwrap();
        ingest_into_tiles(
            &mut pairs,
            &[
                DecodedPoint {
                    x: 0.5,
                    y: 7.5,
                    z: 100.0,
                    class: 1,
                },
                DecodedPoint {
                    x: 20.5,
                    y: 7.5,
                    z: 90.0,
                    class: 1,
                },
            ],
        );
        let before: Vec<_> = pairs
            .iter()
            .map(|p| {
                (
                    p.dsm.data.clone(),
                    p.dtm.data.clone(),
                    p.occupancy.total.clone(),
                    p.occupancy.bare.clone(),
                    p.support.cells.clone(),
                    p.has_classified_ground,
                )
            })
            .collect();
        let mut returns = vec![native_return(-20.0, 2); 8193];
        returns[8192].x = 20.5;
        let mut bytes = native_las_returns(&returns);
        bytes.truncate(bytes.len() - 5);
        // Exercise the actual streaming error after two consumed chunks. The
        // production metadata pass catches this simple truncation even earlier.
        let mut reader = Reader::new(std::io::Cursor::new(bytes)).unwrap();
        let mut journal = memory::NodeJournal::new(&pairs).unwrap();
        journal.begin(&pairs);
        let mut consumed = 0;
        let cancel = AtomicBool::new(false);
        let result = decode_point_chunks(
            &mut reader,
            DecodeArea {
                frame: &frame,
                crs: SourceCrs::WebMercator,
                rings: &rings,
                crops: &crops,
            },
            &cancel,
            |chunk| {
                consumed += chunk.len();
                journal.ingest(&mut pairs, chunk, &cancel)
            },
        );
        assert_eq!(consumed, 8192);
        assert!(result.is_err());
        journal.finish(&mut pairs, false);
        let after: Vec<_> = pairs
            .iter()
            .map(|p| {
                (
                    p.dsm.data.clone(),
                    p.dtm.data.clone(),
                    p.occupancy.total.clone(),
                    p.occupancy.bare.clone(),
                    p.support.cells.clone(),
                    p.has_classified_ground,
                )
            })
            .collect();
        assert_eq!(before, after);
        // Reusing the cleared journal commits a successful replacement exactly once.
        journal.begin(&pairs);
        journal
            .ingest(
                &mut pairs,
                &[DecodedPoint {
                    x: 0.5,
                    y: 7.5,
                    z: 80.0,
                    class: 2,
                }],
                &cancel,
            )
            .unwrap();
        journal.finish(&mut pairs, true);
        assert!(pairs.iter().all(|p| p.has_classified_ground));
        assert_eq!(pairs[0].occupancy.total[0], 2);
        assert!(pairs[1].dtm.data.iter().all(|&z| z == NODATA));
    }

    #[test]
    fn raster_memory_native_chunk_and_layer_claims_are_preflighted() {
        let bytes = native_returns(&[native_return(1.0, 2)], true);
        let header = las::raw::Header::read_from(bytes.as_slice()).unwrap();
        let point = header.offset_to_point_data as usize;
        let table = i64::from_le_bytes(bytes[point..point + 8].try_into().unwrap()) as usize;
        let mut forged = bytes.clone();
        forged[table + 4..table + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            native::reader(std::io::Cursor::new(forged))
                .err()
                .unwrap()
                .code,
            SurfaceErrorCode::SurfaceTooLarge
        );
        let mut forged = bytes;
        let first_layer = point + 8 + header.point_data_record_length as usize + 4;
        forged[first_layer..first_layer + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            native::reader(std::io::Cursor::new(forged))
                .err()
                .unwrap()
                .code,
            SurfaceErrorCode::SurfaceTooLarge
        );
    }
    use super::*;

    #[test]
    fn raster_memory_ground_block_uses_the_crop_corner_tiepoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ground.tif");
        let mut source = SurfaceRaster::new(0.0, 8.0, 0.0, 8.0, 1.0);
        source.data.fill(100.0);
        write_geotiff(&path, &source.decimated()).unwrap();
        let bytes = crate::engine::terrain::blob::read(&path).unwrap();
        let mut decoder = tiff::decoder::Decoder::new(std::io::Cursor::new(bytes)).unwrap();
        assert_eq!(
            decoder
                .get_tag_f64_vec(tiff::tags::Tag::ModelTiepointTag)
                .unwrap(),
            [0.0, 0.0, 0.0, 0.0, 8.0, 0.0]
        );
        assert_eq!(
            decoder
                .get_tag_f64_vec(tiff::tags::Tag::ModelPixelScaleTag)
                .unwrap(),
            [8.0, 8.0, 0.0]
        );
        let ground = geometry::read_raster(&path, 8.0).unwrap();
        assert_eq!((ground.origin_x, ground.origin_y), (4.0, 4.0));
        let (column, row) = ground.cell_at(6.0, 2.0).expect("inside the crop");
        assert_eq!(ground.get(column, row), Some(100.0));
    }

    #[test]
    fn raster_memory_partial_ground_blocks_preserve_rf_registration() {
        let directory = tempfile::tempdir().unwrap();
        let mut pair = SurfacePair::new((0.0, 10.0, 0.0, 9.0), 1.0);
        for row in 0..9 {
            for col in 0..10 {
                let height = 100.0 + (col / 8 + 2 * (row / 8)) as f32 * 10.0;
                pair.dtm.set(col, row, height);
                pair.dsm.set(col, row, height + 12.0);
            }
        }
        pair.dtm.set(8, 8, NODATA);
        pair.dsm.set(8, 8, NODATA);
        let gnd_path = directory.path().join("ground.tif");
        let obs_path = directory.path().join("height.tif");
        let obstruction = pair.obstruction();
        write_geotiff(&gnd_path, &pair.dtm.decimated()).unwrap();
        write_obstruction_geotiff(&obs_path, &obstruction).unwrap();
        let ground = geometry::read_raster(&gnd_path, 8.0).unwrap();
        let reloaded = geometry::read_obstruction_raster(&obs_path, 1.0).unwrap();
        assert_eq!((ground.origin_x, ground.origin_y), (4.0, 5.0));
        assert_eq!(ground.values, [100.0, 110.0, 120.0, 130.0]);
        assert_eq!(reloaded.levels, obstruction.levels);
        for (x, y, expected) in [
            (6.0, 3.0, 100.0),
            (9.5, 3.0, 110.0),
            (6.0, 0.5, 120.0),
            (9.5, 0.5, 130.0),
        ] {
            let (col, row) = ground.cell_at(x, y).expect("partial edge block");
            assert_eq!(ground.get(col, row), Some(expected));
            let (col, row) = reloaded.cell_at(x, y).unwrap();
            assert_eq!(reloaded.get(col, row), Some(12.0));
        }
    }

    #[test]
    fn raster_memory_native_decode_does_not_retain_the_whole_cloud() {
        let returns: Vec<_> = (0..20_001)
            .map(|i| native_return((i % 11) as f64, if i == 20_000 { 2 } else { 6 }))
            .collect();
        let file = tempfile::NamedTempFile::with_suffix(".las").unwrap();
        std::fs::write(file.path(), native_las_returns(&returns)).unwrap();
        DECODED_POINT_HIGH_WATER.with(|mark| mark.set(0));
        let build = build_surfaces_from_laz(
            file.path(),
            &LocalFrame::centered(0.0, 0.0),
            Some(SourceCrs::WebMercator),
            1.0,
            &[vec![(0.0, 8.0), (8.0, 8.0), (8.0, 0.0), (0.0, 0.0)]],
            &[(0.0, 8.0, 0.0, 8.0)],
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(build.report.accepted_points, 20_001);
        assert_eq!(build.pairs[0].occupancy.total[0], 20_001);
        assert!(
            DECODED_POINT_HIGH_WATER.with(|mark| mark.get()) <= 4096,
            "whole native cloud retained"
        );
    }

    #[test]
    fn raster_memory_refuses_full_working_set_before_allocating_planes() {
        TEST_WORKING_LIMIT.with(|limit| limit.set(Some(1024 * 1024)));
        let result = surface_pairs_for_crops(&[(0.0, 512.0, 0.0, 512.0)], 1.0);
        TEST_WORKING_LIMIT.with(|limit| limit.set(None));
        assert_eq!(
            result.err().map(|error| error.code),
            Some(SurfaceErrorCode::SurfaceTooLarge)
        );
    }

    #[test]
    fn raster_memory_exact_admission_boundary_and_combined_crops() {
        let crop = (0.0, 8.0, 0.0, 8.0);
        let required = memory::WorkingSet::for_crops(&[crop], 1.0).unwrap();
        assert!(
            memory::with_available(required.peak, || surface_pairs_for_crops(&[crop], 1.0)).is_ok()
        );
        assert_eq!(
            memory::with_available(required.peak - 1, || surface_pairs_for_crops(&[crop], 1.0))
                .err()
                .unwrap()
                .code,
            SurfaceErrorCode::SurfaceTooLarge
        );
        assert_eq!(
            memory::with_available(required.peak, || surface_pairs_for_crops(
                &[crop, crop],
                1.0
            ))
            .err()
            .unwrap()
            .code,
            SurfaceErrorCode::SurfaceTooLarge
        );
        assert!(memory::WorkingSet::for_crops(&[(0.0, f64::MAX, 0.0, f64::MAX)], 1.0).is_err());
        // Native file opening must not happen when admission has already failed.
        let result = memory::with_available(required.peak - 1, || {
            build_surfaces_from_laz(
                Path::new("absent-admission-fixture.las"),
                &LocalFrame::centered(0.0, 0.0),
                Some(SourceCrs::WebMercator),
                1.0,
                &[vec![(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]],
                &[crop],
                &AtomicBool::new(false),
            )
        });
        assert_eq!(
            result.err().unwrap().code,
            SurfaceErrorCode::SurfaceTooLarge
        );
    }

    #[test]
    fn raster_memory_forged_native_metadata_is_refused_before_reader_allocation() {
        let mut evlr = native_las_returns(&[native_return(0.0, 2)]);
        let end = evlr.len() as u64;
        evlr[235..243].copy_from_slice(&end.to_le_bytes());
        evlr[243..247].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            native::reader(std::io::Cursor::new(evlr))
                .err()
                .unwrap()
                .code,
            SurfaceErrorCode::SurfaceTooLarge
        );
        for (offset, vlrs) in [(64 * 1024 * 1024, 0), (227, u32::MAX)] {
            let header = las::raw::Header {
                offset_to_point_data: offset,
                number_of_variable_length_records: vlrs,
                number_of_point_records: 1,
                ..Default::default()
            };
            let mut bytes = Vec::new();
            header.write_to(&mut bytes).unwrap();
            let file = tempfile::NamedTempFile::with_suffix(".las").unwrap();
            std::fs::write(file.path(), bytes).unwrap();
            let result = build_surfaces_from_laz(
                file.path(),
                &LocalFrame::centered(0.0, 0.0),
                Some(SourceCrs::WebMercator),
                1.0,
                &[vec![(0.0, 8.0), (8.0, 8.0), (8.0, 0.0), (0.0, 0.0)]],
                &[(0.0, 8.0, 0.0, 8.0)],
                &AtomicBool::new(false),
            );
            assert_eq!(
                result.err().map(|error| error.code),
                Some(SurfaceErrorCode::SurfaceTooLarge)
            );
        }
    }

    #[test]
    fn native_builder_preserves_scoped_generation_before_any_input_work() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let old = crate::engine::download_tracker::cancel_all_generation().wrapping_sub(1);
        crate::engine::download_tracker::with_download_generation(old, || {
            let result = build_surfaces_from_ept_url(
                "http://127.0.0.1:9/ept.json",
                &LocalFrame::centered(0.0, 0.0),
                1.0,
                &[],
                &[],
                &AtomicBool::new(false),
            );
            // The former recapture returned a successful empty build here.
            // Stale work must be refused even before crop/header processing.
            assert_eq!(result.err().unwrap().code, SurfaceErrorCode::Canceled);
        });
    }

    struct NodeServer {
        base: String,
        requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        stop: std::sync::Arc<AtomicBool>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl NodeServer {
        fn new(body: Vec<u8>) -> Self {
            let length = body.len() as u64;
            Self::with_length(body, length)
        }

        fn with_length(body: Vec<u8>, length: u64) -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base = format!("http://{}/", listener.local_addr().unwrap());
            let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let worker = {
                let requests = requests.clone();
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                stream.set_nonblocking(false).unwrap();
                                stream
                                    .set_read_timeout(Some(std::time::Duration::from_secs(1)))
                                    .unwrap();
                                stream
                                    .set_write_timeout(Some(std::time::Duration::from_secs(1)))
                                    .unwrap();
                                let mut request = Vec::new();
                                let mut byte = [0];
                                while request.len() < 8192 && !request.ends_with(b"\r\n\r\n") {
                                    if stream.read(&mut byte).unwrap_or(0) == 0 {
                                        break;
                                    }
                                    request.push(byte[0]);
                                }
                                if !request.ends_with(b"\r\n\r\n") {
                                    continue;
                                }
                                requests.fetch_add(1, Ordering::Relaxed);
                                let _ = write!(
                                    stream,
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    length
                                );
                                let _ = stream.write_all(&body);
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(std::time::Duration::from_millis(2))
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            Self {
                base,
                requests,
                stop,
                worker: Some(worker),
            }
        }
    }

    impl Drop for NodeServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.worker.take().unwrap().join().unwrap();
        }
    }

    #[test]
    fn dataset_metadata_refetches_a_malformed_cached_document() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let good = NodeServer::new(br#"{"0-0-0-0":42}"#.to_vec());
        let path = super::super::cache::dataset_document_path(&good.base, "ept").unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"<html>outage</html>").unwrap();
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .unwrap();
        let result: std::collections::BTreeMap<String, u64> = fetch_dataset_document(
            &client,
            &good.base,
            "ept",
            &format!("{}ept.json", good.base),
            super::super::net::world_bounds(),
        )
        .unwrap();
        assert_eq!(result.get("0-0-0-0"), Some(&42));
        assert_eq!(good.requests.load(Ordering::Relaxed), 1);
        assert_eq!(std::fs::read(path).unwrap(), br#"{"0-0-0-0":42}"#);
    }

    #[test]
    fn dataset_metadata_retries_bad_success_responses_before_cache_admission() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let malformed = NodeServer::new(b"<html>outage</html>".to_vec());
        let wrong_type = NodeServer::new(br#"{"0-0-0-0":"not-a-count"}"#.to_vec());
        let good = NodeServer::new(br#"{"0-0-0-0":42}"#.to_vec());
        let canonical = "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/fixture/";
        let urls = [&malformed.base, &wrong_type.base, &good.base]
            .map(|base| format!("{base}ept-hierarchy/0-0-0-0.json"));
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .unwrap();
        let path = super::super::cache::dataset_document_path(canonical, "0-0-0-0").unwrap();
        let result: std::collections::BTreeMap<String, u64> = fetch_dataset_document_urls(
            &client,
            canonical,
            "0-0-0-0",
            &urls,
            super::super::net::world_bounds(),
        )
        .unwrap();
        assert_eq!(result.get("0-0-0-0"), Some(&42));
        assert_eq!(malformed.requests.load(Ordering::Relaxed), 1);
        assert_eq!(wrong_type.requests.load(Ordering::Relaxed), 1);
        assert_eq!(good.requests.load(Ordering::Relaxed), 1);
        assert_eq!(std::fs::read(&path).unwrap(), br#"{"0-0-0-0":42}"#);

        let cached: std::collections::BTreeMap<String, u64> = fetch_dataset_document_urls(
            &client,
            canonical,
            "0-0-0-0",
            &[],
            super::super::net::world_bounds(),
        )
        .unwrap();
        assert_eq!(cached.get("0-0-0-0"), Some(&42));
        assert_eq!(good.requests.load(Ordering::Relaxed), 1);

        std::fs::remove_file(&path).unwrap();
        let invalid = &urls[..2];
        assert!(
            fetch_dataset_document_urls::<std::collections::BTreeMap<String, u64>>(
                &client,
                canonical,
                "0-0-0-0",
                invalid,
                super::super::net::world_bounds(),
            )
            .is_err()
        );
        assert!(
            !path.exists(),
            "failed metadata must never enter the canonical cache"
        );
    }

    fn seed_ept(base: &str, nodes: &[(&str, &[u8])]) {
        let header = super::super::cache::dataset_document_path(base, "ept").unwrap();
        std::fs::create_dir_all(header.parent().unwrap()).unwrap();
        std::fs::write(header, br#"{"bounds":[-16,-16,-16,16,16,16],"points":4,"span":16,"srs":{"authority":"EPSG","horizontal":"3857"}}"#).unwrap();
        let entries: std::collections::BTreeMap<_, _> =
            nodes.iter().map(|(key, _)| (*key, 2)).collect();
        let hierarchy = super::super::cache::dataset_document_path(base, "0-0-0-0").unwrap();
        std::fs::write(hierarchy, serde_json::to_vec(&entries).unwrap()).unwrap();
        for (key, bytes) in nodes {
            std::fs::write(super::super::cache::tile_path(base, key).unwrap(), bytes).unwrap();
        }
    }

    #[test]
    fn metric_plan_geographic_detail_and_invalid_spacing() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let base = "http://127.0.0.1:9/metric/";
        seed_ept(
            base,
            &[("0-0-0-0", b"candidate"), ("6-32-32-0", b"candidate")],
        );
        std::fs::write(super::super::cache::dataset_document_path(base, "ept").unwrap(),
            br#"{"bounds":[-0.005,-0.005,0,0.005,0.005,1],"points":4,"span":16,"srs":{"horizontal":"4326"}}"#).unwrap();
        let frame = LocalFrame::centered(0.0, 0.0);
        let rings = vec![vec![
            (-10.0, -10.0),
            (10.0, -10.0),
            (10.0, 10.0),
            (-10.0, 10.0),
            (-10.0, -10.0),
        ]];
        let crops = [(-10.0, 10.0, -10.0, 10.0)];
        let selected = plan_tiles(
            &format!("{base}ept.json"),
            &frame,
            &rings,
            &crops,
            1.0,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(
            selected.tiles.iter().any(|tile| tile.key == "6-32-32-0"),
            "geographic metres must select the populated fine node"
        );
        assert!(
            plan_tiles(
                &format!("{base}ept.json"),
                &frame,
                &rings,
                &crops,
                0.0,
                &AtomicBool::new(false)
            )
            .is_err()
        );
    }

    #[test]
    fn metric_plan_rejects_zero_span_before_hierarchy() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let base = "http://127.0.0.1:9/invalid/";
        seed_ept(base, &[("0-0-0-0", b"candidate")]);
        std::fs::write(
            super::super::cache::dataset_document_path(base, "ept").unwrap(),
            br#"{"bounds":[-16,-16,-16,16,16,16],"points":4,"span":0,"srs":{"horizontal":"3857"}}"#,
        )
        .unwrap();
        let result = plan_tiles(
            &format!("{base}ept.json"),
            &LocalFrame::centered(0.0, 0.0),
            &[vec![
                (-10.0, -10.0),
                (10.0, -10.0),
                (10.0, 10.0),
                (-10.0, 10.0),
                (-10.0, -10.0),
            ]],
            &[(-10.0, 10.0, -10.0, 10.0)],
            1.0,
            &AtomicBool::new(false),
        );
        assert!(
            result.is_err(),
            "zero span is invalid metadata, not a one-voxel cube"
        );
    }

    #[test]
    fn metric_plan_mercator_latitude_rotation_and_resolution() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let base = "http://127.0.0.1:9/latitude/";
        seed_ept(base, &[("0-0-0-0", b"candidate")]);
        let ring = vec![
            (-10.0, -10.0),
            (10.0, -10.0),
            (10.0, 10.0),
            (-10.0, 10.0),
            (-10.0, -10.0),
        ];
        for lat in [0.0_f64, 45.0, 60.0] {
            let y = WGS84_A
                * (std::f64::consts::FRAC_PI_4 + lat.to_radians() / 2.0)
                    .tan()
                    .ln();
            let header = serde_json::json!({"bounds":[-16384.0,y-16384.0,-16384.0,16384.0,y+16384.0,16384.0],"points":1,"span":128,"srs":{"horizontal":"3857"}});
            std::fs::write(
                super::super::cache::dataset_document_path(base, "ept").unwrap(),
                serde_json::to_vec(&header).unwrap(),
            )
            .unwrap();
            let mut previous = 0;
            for spacing in [4.0, 2.0, 1.0, 0.5] {
                let plan = plan_tiles(
                    &format!("{base}ept.json"),
                    &LocalFrame::centered(lat, 0.0),
                    std::slice::from_ref(&ring),
                    &[(-10.0, 10.0, -10.0, 10.0)],
                    spacing,
                    &AtomicBool::new(false),
                )
                .unwrap();
                assert!(plan.detail.requested_depth >= previous);
                previous = plan.detail.requested_depth;
                assert!(plan.detail.requested_source_spacing_m <= spacing);
                assert!(plan.detail.requested_source_spacing_m > spacing / 2.0);
                let rotated = plan_tiles(
                    &format!("{base}ept.json"),
                    &LocalFrame::aligned(lat, 0.0, 0.78),
                    std::slice::from_ref(&ring),
                    &[(-10.0, 10.0, -10.0, 10.0)],
                    spacing,
                    &AtomicBool::new(false),
                )
                .unwrap();
                assert_eq!(plan.detail.requested_depth, rotated.detail.requested_depth);
                assert_eq!(
                    plan.detail.selected_source_spacing_m,
                    rotated.detail.selected_source_spacing_m
                );
                if spacing == 1.0 {
                    assert_eq!(plan.detail.requested_depth, if lat == 60.0 { 7 } else { 8 });
                }
            }
        }
    }

    #[test]
    fn metric_plan_executes_frozen_metadata_and_preserves_native_report() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let server = NodeServer::new(b"metadata must not be fetched".to_vec());
        let body = native_las_returns(&[native_return(0.0, 2), native_return(6.0, 6)]);
        seed_ept(&server.base, &[("1-1-1-0", &body)]);
        let plan = plan_tiles(
            &format!("{}ept.json", server.base),
            &LocalFrame::centered(0.0, 0.0),
            &[vec![
                (-16.0, -16.0),
                (16.0, -16.0),
                (16.0, 16.0),
                (-16.0, 16.0),
                (-16.0, -16.0),
            ]],
            &[(-16.0, 16.0, -16.0, 16.0)],
            1.0,
            &AtomicBool::new(false),
        )
        .unwrap();
        for key in ["ept", "0-0-0-0"] {
            std::fs::write(
                super::super::cache::dataset_document_path(&server.base, key).unwrap(),
                b"changed metadata",
            )
            .unwrap();
        }
        let build = build_surfaces_from_plan(
            &plan,
            &AtomicBool::new(false),
            crate::engine::download_tracker::current_download_generation(),
        )
        .unwrap();
        assert_eq!(build.report.selected_nodes, 1);
        assert_eq!(build.report.decoded_nodes, 1);
        assert!(build.report.failed_nodes.is_empty());
        assert_eq!(build.pairs[0].obstruction().get(16, 8), Some(6.0));
        assert_eq!(server.requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn metric_plan_untrusted_input_refuses_before_metadata_or_native_io() {
        let cancel = AtomicBool::new(false);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e300] {
            let error = plan_tiles(
                "http://127.0.0.1:9/",
                &LocalFrame::centered(0.0, bad),
                &[],
                &[],
                1.0,
                &cancel,
            )
            .unwrap_err();
            assert_eq!(error.code, SurfaceErrorCode::SurfaceIncomplete);
        }
        for spacing in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                build_surfaces_from_laz(
                    Path::new("does-not-exist.las"),
                    &LocalFrame::centered(0.0, 0.0),
                    None,
                    spacing,
                    &[],
                    &[],
                    &cancel
                )
                .err()
                .unwrap()
                .code,
                SurfaceErrorCode::SurfaceIncomplete
            );
        }
        for bounds in [
            [0.0, 0.0, 0.0, f64::INFINITY, 1.0, 1.0],
            [1.0, 0.0, 0.0, 0.0, 1.0, 1.0],
            [1e300, 0.0, 0.0, 1e301, 1.0, 1.0],
        ] {
            let header = EptHeader {
                bounds,
                points: 1,
                span: 128,
                srs: EptSrs {
                    authority: None,
                    horizontal: Some("3857".into()),
                    wkt: None,
                },
            };
            assert!(header.crs().is_err());
        }
    }

    #[test]
    fn metric_plan_utm_both_hemispheres_and_equivalent_ground_extents() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let base = "http://127.0.0.1:9/equivalent/";
        seed_ept(base, &[("0-0-0-0", b"candidate")]);
        let rings = vec![vec![
            (-10.0, -10.0),
            (10.0, -10.0),
            (10.0, 10.0),
            (-10.0, 10.0),
            (-10.0, -10.0),
        ]];
        let crops = [(-10.0, 10.0, -10.0, 10.0)];
        for (epsg, y) in [(32631u32, 4_000_000.0), (32731, 6_000_000.0)] {
            let crs = SourceCrs::from_epsg(epsg).unwrap();
            let (lat, lon) = crs.to_wgs84(500_000.0, y);
            let frame = LocalFrame::centered(lat, lon);
            let native = serde_json::json!({"bounds":[499000.0,y-1000.0,0.0,501000.0,y+1000.0,2000.0],"span":128,"points":1,"srs":{"horizontal":epsg.to_string()}});
            std::fs::write(
                super::super::cache::dataset_document_path(base, "ept").unwrap(),
                serde_json::to_vec(&native).unwrap(),
            )
            .unwrap();
            let utm = plan_tiles(
                &format!("{base}ept.json"),
                &frame,
                &rings,
                &crops,
                1.0,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(utm.detail.selected_depth, 4);
            assert!((0.95..1.0).contains(&utm.detail.selected_source_spacing_m));
            let degrees = 2000.0 / (6_371_008.8 * std::f64::consts::PI / 180.0);
            let geographic = serde_json::json!({"bounds":[lon-degrees/2.0,lat-degrees/2.0,0.0,lon+degrees/2.0,lat+degrees/2.0,degrees],"span":128,"points":1,"srs":{"horizontal":"4326"}});
            std::fs::write(
                super::super::cache::dataset_document_path(base, "ept").unwrap(),
                serde_json::to_vec(&geographic).unwrap(),
            )
            .unwrap();
            let wgs = plan_tiles(
                &format!("{base}ept.json"),
                &frame,
                &rings,
                &crops,
                1.0,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(utm.detail.selected_depth, wgs.detail.selected_depth);
            assert!(
                (utm.detail.selected_source_spacing_m - wgs.detail.selected_source_spacing_m).abs()
                    < 0.01
            );
            assert_eq!(utm.detail.deepest_populated_depth, Some(0));
            assert!(utm.detail.finest_populated_spacing_m.unwrap() > 15.0);
        }
    }

    #[test]
    fn metric_plan_prefetch_two_datasets_credits_only_qualified_arrivals() {
        use super::super::plan::{DatasetPlan, RequestTiles, TilePlan};
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let body = native_las_returns(&[native_return(0.0, 2), native_return(6.0, 6)]);
        let servers = [NodeServer::new(body.clone()), NodeServer::new(body.clone())];
        let mut tiles = TilePlan::default();
        for server in &servers {
            seed_ept(&server.base, &[("0-0-0-0", &body)]);
            let selected = plan_tiles(
                &format!("{}ept.json", server.base),
                &LocalFrame::centered(0.0, 0.0),
                &[vec![
                    (-16.0, -16.0),
                    (16.0, -16.0),
                    (16.0, 16.0),
                    (-16.0, 16.0),
                    (-16.0, -16.0),
                ]],
                &[(-16.0, 16.0, -16.0, 16.0)],
                1.0,
                &AtomicBool::new(false),
            )
            .unwrap();
            std::fs::remove_file(super::super::cache::tile_path(&server.base, "0-0-0-0").unwrap())
                .unwrap();
            for document in ["ept", "0-0-0-0"] {
                std::fs::write(
                    super::super::cache::dataset_document_path(&server.base, document).unwrap(),
                    b"changed metadata",
                )
                .unwrap();
            }
            tiles.executions.push(std::sync::Arc::new(selected));
            tiles.datasets.push(DatasetPlan {
                id: server.base.clone(),
                base_url: server.base.clone(),
                cached: 0,
                missing: vec!["0-0-0-0".into()],
            });
            tiles.per_request.push(RequestTiles {
                cached: 0,
                missing: vec![format!("{}ept-data/0-0-0-0.laz", server.base)],
            });
        }
        let mut observations = Vec::new();
        super::super::plan::prefetch(
            &tiles,
            &std::sync::Arc::new(AtomicBool::new(false)),
            |progress| {
                observations.push((
                    progress.done,
                    tiles
                        .per_request
                        .iter()
                        .map(|share| share.fraction_ready(&progress.arrived))
                        .collect::<Vec<_>>(),
                ));
            },
        )
        .unwrap();
        assert!(
            observations
                .iter()
                .any(|(_, fractions)| fractions == &[1.0, 0.0]),
            "first dataset's root cannot credit the second"
        );
        assert_eq!(observations.last().unwrap().1, vec![1.0, 1.0]);
        assert!(
            servers
                .iter()
                .all(|server| server.requests.load(Ordering::Relaxed) == 1),
            "prefetch must not re-read metadata"
        );
    }

    #[test]
    fn metric_plan_modified_public_summary_cannot_execute_under_old_identity() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let server = NodeServer::new(b"must not fetch modified plan".to_vec());
        seed_ept(&server.base, &[("0-0-0-0", b"candidate")]);
        let plan = plan_tiles(
            &format!("{}ept.json", server.base),
            &LocalFrame::centered(0.0, 0.0),
            &[vec![
                (-16.0, -16.0),
                (16.0, -16.0),
                (16.0, 16.0),
                (-16.0, 16.0),
                (-16.0, -16.0),
            ]],
            &[(-16.0, 16.0, -16.0, 16.0)],
            1.0,
            &AtomicBool::new(false),
        )
        .unwrap();
        for mutation in 0..3 {
            let mut changed = plan.clone();
            match mutation {
                0 => changed.tiles.clear(),
                1 => changed.detail.requested_grid_spacing_m = 2.0,
                _ => changed.tiles[0].key = "1-1-1-0".into(),
            }
            let error = build_surfaces_from_plan(
                &changed,
                &AtomicBool::new(false),
                crate::engine::download_tracker::current_download_generation(),
            )
            .err()
            .unwrap();
            assert_eq!(error.code, SurfaceErrorCode::SurfaceIncomplete);
            assert!(
                warm_planned_tiles_progress(&changed, &[], &AtomicBool::new(false), None, |_| {})
                    .is_err()
            );
        }
        assert_eq!(server.requests.load(Ordering::Relaxed), 0);
    }

    fn extract_fixture(base: &str) -> SurfaceResult<Vec<SurfacePair>> {
        build_fixture(base).map(|build| build.pairs)
    }

    fn build_fixture(base: &str) -> SurfaceResult<SurfaceBuild> {
        build_surfaces_from_ept_url(
            &format!("{base}ept.json"),
            &LocalFrame::centered(0.0, 0.0),
            1.0,
            &[vec![
                (-16.0, 16.0),
                (16.0, 16.0),
                (16.0, -16.0),
                (-16.0, -16.0),
                (-16.0, 16.0),
            ]],
            &[(-16.0, 16.0, -16.0, 16.0)],
            &AtomicBool::new(false),
        )
    }

    #[test]
    fn corrupt_cached_node_recovers_from_one_native_replacement() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let body = native_returns(&[native_return(0.0, 2), native_return(6.0, 6)], true);
        let server = NodeServer::new(body.clone());
        seed_ept(&server.base, &[("1-1-1-0", b"nonempty corrupt candidate")]);
        let pairs = extract_fixture(&server.base).expect("corrupt cached node must recover");
        assert_eq!(pairs[0].obstruction().get(16, 8), Some(6.0));
        assert_eq!(server.requests.load(Ordering::Relaxed), 1);
        assert_eq!(
            std::fs::read(super::super::cache::tile_path(&server.base, "1-1-1-0").unwrap())
                .unwrap(),
            body
        );
        assert!(extract_fixture(&server.base).is_ok());
        assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn corrupt_node_holes_and_their_donors_are_not_usable_coverage() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let good = native_las_returns(&[native_return(0.0, 2), native_return(6.0, 6)]);
        let server = NodeServer::new(b"still corrupt".to_vec());
        seed_ept(&server.base, &[("1-1-1-0", &good), ("1-0-1-0", b"corrupt")]);
        let build = build_fixture(&server.base).expect("good node survives neighbor failure");
        assert_eq!(build.report.failed_nodes.len(), 1);
        assert_eq!(build.report.failed_nodes[0].key, "1-0-1-0");
        assert_eq!(build.report.failed_nodes[0].attempts, 2);
        assert_eq!(build.report.decoded_nodes, 1);
        let pairs = build.pairs;
        assert!(
            pairs[0].support().get(14, 8).unwrap().failure_flags()
                & geometry::CellSupport::FAILED_SOURCE
                != 0
        );
        assert_eq!(server.requests.load(Ordering::Relaxed), 1);
        assert!(
            !super::super::cache::tile_path(&server.base, "1-0-1-0")
                .unwrap()
                .exists()
        );
    }

    struct RestoreDownloads(crate::engine::download_tracker::DownloadControlState);
    impl Drop for RestoreDownloads {
        fn drop(&mut self) {
            use crate::engine::download_tracker::{self, DownloadControlState};
            download_tracker::set_offline(self.0 == DownloadControlState::Offline);
            if self.0 == DownloadControlState::Paused {
                download_tracker::pause_all();
            }
        }
    }

    #[test]
    fn corrupt_cached_node_offline_is_an_explicit_fatal_refusal() {
        use crate::engine::download_tracker;
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let _downloads = RestoreDownloads(download_tracker::control_state());
        let server = NodeServer::new(Vec::new());
        seed_ept(&server.base, &[("1-1-1-0", b"corrupt cached input")]);
        download_tracker::set_offline(true);
        let error = build_fixture(&server.base)
            .err()
            .expect("offline recovery cannot succeed");
        assert_eq!(error.code, SurfaceErrorCode::DownloadsOffline);
        assert!(error.detail.contains("corrupt cached node 1-1-1-0"));
        assert_eq!(server.requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn valid_empty_nodes_are_successful_and_never_retried() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let empty = native_las_returns(&[]);
        let mut rejected = native_return(99.0, 2);
        rejected.is_withheld = true;
        let filtered = native_las_returns(&[rejected]);
        let server = NodeServer::new(b"must not fetch".to_vec());
        seed_ept(&server.base, &[("1-1-1-0", &empty), ("1-0-1-0", &filtered)]);
        let build = build_fixture(&server.base).unwrap();
        assert_eq!(build.report.decoded_nodes, 2);
        assert_eq!(build.report.empty_nodes, 2);
        assert_eq!(build.report.accepted_points, 0);
        assert!(build.report.failed_nodes.is_empty());
        assert_eq!(server.requests.load(Ordering::Relaxed), 0);
        assert!(
            build.pairs[0]
                .support()
                .cells
                .iter()
                .all(|cell| cell.failure_flags() == 0)
        );
    }

    #[test]
    fn truncated_node_never_commits_earlier_returns_or_classification() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        // Failed input begins with a class-2 return below the valid minimum.
        // If even that first record committed, it would reset all candidate DTMs.
        let good = native_las_returns(&[native_return(20.0, 1)]);
        let mut corrupt = native_las_returns(&[native_return(-50.0, 2), native_return(90.0, 6)]);
        corrupt.truncate(corrupt.len() - 10);
        let server = NodeServer::new(corrupt.clone());
        seed_ept(&server.base, &[("1-1-1-0", &good), ("1-0-1-0", &corrupt)]);
        let build = build_fixture(&server.base).unwrap();
        assert_eq!(build.report.failed_nodes.len(), 1);
        let pair = &build.pairs[0];
        assert!(!pair.has_classified_ground);
        assert_eq!(pair.dsm.get(16, 8), 20.0);
        assert_eq!(pair.dtm.get(16, 8), 20.0);
        assert_eq!(pair.occupancy.total[8 * 32 + 16], 1);
        assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn canceled_origin_generation_cannot_retry_or_invalidate_a_cached_candidate() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let server = NodeServer::new(Vec::new());
        seed_ept(&server.base, &[("1-1-1-0", b"corrupt candidate")]);
        let generation = crate::engine::download_tracker::cancel_all_generation().wrapping_sub(1);
        let result = build_surfaces_from_ept_url_for_generation(
            &format!("{}ept.json", server.base),
            &LocalFrame::centered(0.0, 0.0),
            1.0,
            &[],
            &[(-16.0, 16.0, -16.0, 16.0)],
            &AtomicBool::new(false),
            generation,
        );
        assert_eq!(result.err().unwrap().code, SurfaceErrorCode::Canceled);
        assert_eq!(server.requests.load(Ordering::Relaxed), 0);
        assert_eq!(
            std::fs::read(super::super::cache::tile_path(&server.base, "1-1-1-0").unwrap())
                .unwrap(),
            b"corrupt candidate"
        );
    }

    #[test]
    fn oversized_replacement_is_fatal_instead_of_a_partial_empty_node() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let good = native_las_returns(&[native_return(0.0, 2), native_return(6.0, 6)]);
        let server =
            NodeServer::with_length(Vec::new(), super::super::cache::MAX_TILE_BYTES as u64 + 1);
        seed_ept(&server.base, &[("1-1-1-0", &good), ("1-0-1-0", b"corrupt")]);
        let error = build_fixture(&server.base)
            .err()
            .expect("oversized source is fatal");
        assert_eq!(error.code, SurfaceErrorCode::SurfaceTooLarge);
        assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    }

    fn native_las_returns(points: &[las::Point]) -> Vec<u8> {
        native_returns(points, false)
    }
    fn native_returns(points: &[las::Point], compressed: bool) -> Vec<u8> {
        let mut builder = las::Builder::from((1, 4));
        builder.point_format = las::point::Format::new(6).expect("LAS 1.4 point format");
        builder.point_format.is_compressed = compressed;
        let mut writer = las::Writer::new(
            std::io::Cursor::new(Vec::new()),
            builder.into_header().expect("LAS header"),
        )
        .expect("LAS writer");
        for point in points {
            writer.write_point(point.clone()).expect("LAS return");
        }
        writer.into_inner().expect("finished LAS").into_inner()
    }

    fn native_return(z: f64, class: u8) -> las::Point {
        las::Point {
            x: 0.5,
            y: 7.5,
            z,
            classification: las::point::Classification::new(class).expect("LAS classification"),
            gps_time: Some(0.0),
            return_number: 1,
            number_of_returns: 1,
            ..las::Point::default()
        }
    }

    #[test]
    fn support_native_roof_only_zero_is_an_estimate_not_observed_ground() {
        let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
        ingest_native_las(
            &mut pairs,
            native_las_returns(&[native_return(20.0, 1)]),
            SourceCrs::WebMercator,
        );
        let pair = pairs.pop().unwrap().finish().expect("finish surface");
        assert_eq!(pair.obstruction().get(0, 0), Some(0.0));
        let support = pair.support().get(0, 0).unwrap();
        assert_eq!(
            support.ground_method(),
            geometry::GroundMethod::MinimumReturnObserved
        );
        assert_eq!(support.surface_method(), geometry::SurfaceMethod::Observed);
        assert_eq!((support.surface_returns, support.ground_returns), (1, 1));
        assert_eq!(support.ground_distance_m(), Some(0.0));
        let filled = pair.support().get(1, 0).unwrap();
        assert_eq!(
            filled.ground_method(),
            geometry::GroundMethod::MinimumReturnFocal
        );
        assert_eq!(filled.surface_method(), geometry::SurfaceMethod::Focal);
        assert_eq!((filled.surface_returns, filled.ground_returns), (0, 0));
        assert_eq!(filled.ground_distance_m(), Some(1.0));
    }

    #[test]
    fn support_native_classified_zero_remains_observed() {
        let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
        let mut rejected = native_return(-20.0, 2);
        rejected.is_withheld = true;
        ingest_native_las(
            &mut pairs,
            native_las_returns(&[native_return(0.0, 2), rejected, native_return(100.0, 18)]),
            SourceCrs::WebMercator,
        );
        let pair = pairs.pop().unwrap().finish().expect("finish surface");
        assert_eq!(pair.obstruction().get(0, 0), Some(0.0));
        let support = pair.support().get(0, 0).unwrap();
        assert_eq!(
            support.ground_method(),
            geometry::GroundMethod::ClassifiedObserved
        );
        assert_eq!(
            (
                support.surface_returns,
                support.ground_returns,
                support.ground_donor_cells
            ),
            (1, 1, 1)
        );
        assert_eq!(support.ground_distance_m(), Some(0.0));
        assert_eq!(support.surface_distance_m(), Some(0.0));
    }

    #[test]
    fn support_classification_reset_clears_candidates_in_disjoint_crops_but_keeps_failures() {
        let mut pairs = vec![
            SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0),
            SurfacePair::new((10.0, 12.0, 0.0, 2.0), 1.0),
        ];
        ingest_into_tiles(&mut pairs, &[point(0.5, 1.5, 20.0, false)]);
        pairs[0].support.cells[0].mark_failed_source();
        pairs[0].support.cells[1].mark_failed_source();
        // Also exercise both flags surviving a reset after provisional fill.
        let provisional = pairs.remove(0).finish().unwrap();
        pairs.insert(0, provisional);
        ingest_into_tiles(&mut pairs, &[point(10.5, 1.5, 0.0, true)]);
        let cleared = pairs[0].support().get(0, 0).unwrap();
        assert_eq!(pairs[0].dtm.get(0, 0), NODATA);
        assert_eq!(cleared.ground_method(), geometry::GroundMethod::Missing);
        assert_eq!(cleared.ground_returns, 0);
        assert_eq!(cleared.ground_distance_m(), None);
        assert_eq!(cleared.surface_method(), geometry::SurfaceMethod::Observed);
        assert_eq!(cleared.surface_returns, 1);
        assert_eq!(
            cleared.failure_flags(),
            geometry::CellSupport::FAILED_SOURCE
        );
        let cleared_inference = pairs[0].support().get(1, 0).unwrap();
        assert_eq!(
            cleared_inference.ground_method(),
            geometry::GroundMethod::Missing
        );
        assert_eq!(cleared_inference.ground_returns, 0);
        assert_eq!(cleared_inference.ground_distance_m(), None);
        assert_eq!(
            cleared_inference.surface_method(),
            geometry::SurfaceMethod::Focal
        );
        assert_eq!(
            cleared_inference.failure_flags(),
            geometry::CellSupport::FAILED_SOURCE | geometry::CellSupport::FAILED_DONOR
        );
        assert_eq!(
            pairs[1].support().get(0, 0).unwrap().ground_method(),
            geometry::GroundMethod::ClassifiedObserved
        );
    }

    #[test]
    fn support_bounded_building_interpolation_keeps_inherited_classified_evidence() {
        let mut pairs = vec![SurfacePair::new((0.0, 41.0, 0.0, 41.0), 1.0)];
        let mut points = Vec::new();
        for row in 0..41 {
            points.push(point(0.5, 40.5 - row as f64, 100.0, true));
            points.push(point(40.5, 40.5 - row as f64, 140.0, true));
            for col in 1..40 {
                points.push(point(col as f64 + 0.5, 40.5 - row as f64, 132.0, false));
            }
        }
        ingest_into_tiles(&mut pairs, &points);
        let pair = pairs.pop().unwrap().finish().expect("finish surface");
        assert_eq!(pair.dtm.get(20, 20), 120.0);
        assert_eq!(pair.obstruction().get(20, 20), Some(12.0));
        let center = pair.support().get(20, 20).unwrap();
        assert_eq!(
            center.ground_method(),
            geometry::GroundMethod::ClassifiedBracketed
        );
        assert_eq!(center.surface_method(), geometry::SurfaceMethod::Observed);
        assert_eq!(center.ground_returns, 0);
        assert_eq!(center.ground_donor_cells, 2);
        assert!((20.0..50.0).contains(&center.ground_distance_m().unwrap()));
        let focal = pair.support().get(12, 20).unwrap();
        assert_eq!(
            focal.ground_method(),
            geometry::GroundMethod::ClassifiedFocal
        );
        assert!(focal.ground_distance_m().unwrap() >= 12.0);
    }

    #[test]
    fn support_sparse_ground_does_not_promote_missing_cells_or_return_counts() {
        let mut pairs = vec![SurfacePair::new((0.0, 41.0, 0.0, 41.0), 1.0)];
        ingest_into_tiles(
            &mut pairs,
            &[point(0.5, 40.5, 0.0, true), point(30.5, 10.5, 20.0, false)],
        );
        let pair = pairs.pop().unwrap().finish().expect("finish surface");
        let far = pair.support().get(30, 30).unwrap();
        assert_eq!(far.ground_method(), geometry::GroundMethod::Missing);
        assert_eq!(far.ground_distance_m(), None);
        assert_eq!(far.surface_method(), geometry::SurfaceMethod::Observed);
        assert_eq!(pair.obstruction().get(30, 30), None);
        let near = pair.support().get(12, 0).unwrap();
        assert_eq!(
            near.ground_method(),
            geometry::GroundMethod::ClassifiedFocal
        );
        assert_eq!(near.ground_returns, 0);
        assert!(near.ground_distance_m().unwrap() >= 12.0);
    }

    #[test]
    fn support_filling_propagates_failed_donors_and_retains_failed_targets() {
        let mut pairs = vec![SurfacePair::new((0.0, 20.0, 0.0, 2.0), 1.0)];
        ingest_into_tiles(&mut pairs, &[point(0.5, 1.5, 0.0, true)]);
        pairs[0].support.cells[0].mark_failed_source();
        pairs[0].support.cells[1].mark_failed_source();
        let pair = pairs.pop().unwrap().finish().expect("finish surface");
        let target = pair.support().get(1, 0).unwrap();
        assert_eq!(
            target.failure_flags(),
            geometry::CellSupport::FAILED_SOURCE | geometry::CellSupport::FAILED_DONOR
        );
        let downstream = pair.support().get(12, 0).unwrap();
        assert_eq!(
            downstream.ground_method(),
            geometry::GroundMethod::ClassifiedFocal
        );
        assert_eq!(
            downstream.failure_flags(),
            geometry::CellSupport::FAILED_DONOR
        );
        assert_eq!(downstream.ground_returns, 0);
    }

    #[test]
    fn support_directional_inference_does_not_move_the_failed_region() {
        let mut pairs = vec![SurfacePair::new((0.0, 41.0, 0.0, 1.0), 1.0)];
        ingest_into_tiles(
            &mut pairs,
            &[
                point(0.5, 0.5, 100.0, true),
                point(40.5, 0.5, 140.0, true),
                point(20.5, 0.5, 132.0, false),
            ],
        );
        pairs[0].support.cells[0].mark_failed_source();
        pairs[0].support.cells[19].mark_failed_source();
        let pair = pairs.pop().unwrap().finish().unwrap();
        let center = pair.support().get(20, 0).unwrap();
        assert_eq!(
            center.ground_method(),
            geometry::GroundMethod::ClassifiedBracketed
        );
        assert_eq!(center.failure_flags(), geometry::CellSupport::FAILED_DONOR);
        assert_eq!(
            pair.support().get(19, 0).unwrap().failure_flags(),
            geometry::CellSupport::FAILED_SOURCE | geometry::CellSupport::FAILED_DONOR
        );
        assert_eq!(pair.obstruction().get(20, 0), Some(12.0));
    }

    #[test]
    fn support_counts_saturate_and_independent_acquisitions_keep_their_methods() {
        let mut unclassified = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
        ingest_into_tiles(&mut unclassified, &vec![point(0.5, 1.5, 20.0, false); 300]);
        let mut classified = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
        ingest_into_tiles(&mut classified, &vec![point(0.5, 1.5, 0.0, true); 300]);
        for (pairs, method) in [
            (unclassified, geometry::GroundMethod::MinimumReturnObserved),
            (classified, geometry::GroundMethod::ClassifiedObserved),
        ] {
            let cell = pairs[0].support().get(0, 0).unwrap();
            assert_eq!(cell.ground_method(), method);
            assert_eq!((cell.surface_returns, cell.ground_returns), (255, 255));
            assert_eq!(pairs[0].occupancy.total[0], 300);
        }
    }

    #[test]
    fn support_native_reconstruction_survives_sidecar_reopening() {
        let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
        ingest_native_las(
            &mut pairs,
            native_las_returns(&[native_return(0.0, 2), native_return(12.0, 6)]),
            SourceCrs::WebMercator,
        );
        pairs[0].support.cells[0].mark_failed_source();
        let pair = pairs.pop().unwrap().finish().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("support.sup");
        geometry::write_support_raster(&path, pair.support()).unwrap();
        let restored = geometry::read_support_raster(&path, &pair.obstruction()).unwrap();
        assert_eq!(&restored, pair.support());
        assert_eq!(
            restored.cells[0].failure_flags(),
            geometry::CellSupport::FAILED_SOURCE
        );
        assert_eq!(
            restored.cells[1].failure_flags(),
            geometry::CellSupport::FAILED_DONOR
        );
    }

    /// Raw LAS preserves sub-millimeter Z differences that the default fixture
    /// writer would round away before the raster's Float32 conversion sees them.
    fn sentinel_and_neighbor_native_las(z_record: i32, class: u8, neighbor_class: u8) -> Vec<u8> {
        let header = las::raw::Header {
            number_of_point_records: 2,
            number_of_points_by_return: [2, 0, 0, 0, 0],
            x_scale_factor: 1.0,
            y_scale_factor: 1.0,
            z_scale_factor: 0.0001,
            x_offset: 0.5,
            y_offset: 7.5,
            ..las::raw::Header::default()
        };
        let mut bytes = Vec::new();
        header.write_to(&mut bytes).unwrap();
        for point in [
            las::raw::Point {
                z: z_record,
                flags: las::raw::point::Flags::TwoByte(9, class),
                ..las::raw::Point::default()
            },
            las::raw::Point {
                x: 1,
                z: 100_000,
                flags: las::raw::point::Flags::TwoByte(9, neighbor_class),
                ..las::raw::Point::default()
            },
        ] {
            point
                .write_to(&mut bytes, &las::point::Format::new(0).unwrap())
                .unwrap();
        }
        bytes
    }

    fn verify_sentinel_native_roundtrip(
        class: u8,
        inferred: geometry::GroundMethod,
        observed: geometry::GroundMethod,
    ) {
        for z_record in [-99_990_000, -99_989_996, -99_990_004] {
            let bytes = sentinel_and_neighbor_native_las(z_record, class, class);
            let mut reader = Reader::new(std::io::Cursor::new(bytes.clone())).unwrap();
            let source_z = reader.points().next().unwrap().unwrap().z;
            assert_eq!(source_z as f32, NODATA);
            if z_record != -99_990_000 {
                assert_ne!(source_z, f64::from(NODATA));
            }
            let directory = tempfile::tempdir().unwrap();
            let source = directory.path().join("sentinel.las");
            std::fs::write(&source, bytes).unwrap();
            let pair = extract_surfaces_from_laz(
                &source,
                &LocalFrame::centered(0.0, 0.0),
                Some(SourceCrs::WebMercator),
                1.0,
                &[vec![(0.0, 8.0), (2.0, 8.0), (2.0, 7.0), (0.0, 7.0)]],
                &[(0.0, 2.0, 7.0, 8.0)],
            )
            .unwrap()
            .pop()
            .unwrap();
            let sidecar = directory.path().join("support.sup");
            geometry::write_support_raster(&sidecar, pair.support())
                .expect("finished native cloud must have self-consistent evidence");
            let restored = geometry::read_support_raster(&sidecar, &pair.obstruction()).unwrap();
            assert_eq!(&restored, pair.support());
            assert_eq!(pair.dsm.data, vec![10.0, 10.0]);
            assert_eq!(pair.dtm.data, vec![10.0, 10.0]);
            assert_eq!(pair.obstruction().levels, vec![0, 0]);
            assert_eq!(pair.occupancy.total, vec![0, 1]);
            let filled = restored.get(0, 0).unwrap();
            assert_eq!(filled.ground_method(), inferred);
            assert_eq!(filled.surface_method(), geometry::SurfaceMethod::Focal);
            assert_eq!((filled.surface_returns, filled.ground_returns), (0, 0));
            assert_eq!(filled.ground_distance_m(), Some(1.0));
            let direct = restored.get(1, 0).unwrap();
            assert_eq!(direct.ground_method(), observed);
            assert_eq!(direct.surface_method(), geometry::SurfaceMethod::Observed);
            assert_eq!((direct.surface_returns, direct.ground_returns), (1, 1));
            assert_eq!(direct.ground_distance_m(), Some(0.0));
        }
    }

    #[test]
    fn support_native_sentinel_classified_cells_finish_and_roundtrip() {
        verify_sentinel_native_roundtrip(
            2,
            geometry::GroundMethod::ClassifiedFocal,
            geometry::GroundMethod::ClassifiedObserved,
        );
    }

    #[test]
    fn support_native_sentinel_unclassified_cells_finish_and_roundtrip() {
        verify_sentinel_native_roundtrip(
            1,
            geometry::GroundMethod::MinimumReturnFocal,
            geometry::GroundMethod::MinimumReturnObserved,
        );
    }

    #[test]
    fn support_native_sentinel_adjacent_representable_values_remain_observed() {
        for (z_record, expected) in [
            (-99_989_990, f32::from_bits(NODATA.to_bits() - 1)),
            (-99_990_010, f32::from_bits(NODATA.to_bits() + 1)),
        ] {
            let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
            ingest_native_las(
                &mut pairs,
                sentinel_and_neighbor_native_las(z_record, 2, 2),
                SourceCrs::WebMercator,
            );
            let pair = pairs.pop().unwrap().finish().unwrap();
            let directory = tempfile::tempdir().unwrap();
            let sidecar = directory.path().join("support.sup");
            geometry::write_support_raster(&sidecar, pair.support()).unwrap();
            let restored = geometry::read_support_raster(&sidecar, &pair.obstruction()).unwrap();
            assert_eq!(pair.dsm.get(0, 0), expected);
            assert_eq!(pair.dtm.get(0, 0), expected);
            assert_eq!(pair.dtm.get(1, 0), 10.0);
            assert_eq!(pair.obstruction().get(0, 0), Some(0.0));
            assert_eq!(
                restored.cells[0].ground_method(),
                geometry::GroundMethod::ClassifiedObserved
            );
            assert_eq!(
                restored.cells[0].surface_method(),
                geometry::SurfaceMethod::Observed
            );
            assert_eq!(
                (
                    restored.cells[0].surface_returns,
                    restored.cells[0].ground_returns
                ),
                (1, 1)
            );
        }
    }

    #[test]
    fn support_native_sentinel_class2_cannot_reset_valid_minimum_candidates() {
        for z_record in [-99_990_000, -99_989_996, -99_990_004] {
            let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
            ingest_native_las(
                &mut pairs,
                native_las_returns(&[native_return(20.0, 1)]),
                SourceCrs::WebMercator,
            );
            ingest_native_las(
                &mut pairs,
                sentinel_and_neighbor_native_las(z_record, 2, 1),
                SourceCrs::WebMercator,
            );
            let pair = pairs.pop().unwrap().finish().unwrap();
            let directory = tempfile::tempdir().unwrap();
            let sidecar = directory.path().join("support.sup");
            geometry::write_support_raster(&sidecar, pair.support()).unwrap();
            let restored = geometry::read_support_raster(&sidecar, &pair.obstruction()).unwrap();
            assert!(
                !pair.has_classified_ground,
                "unrepresentable class-2 elevation cannot establish classified ground"
            );
            assert_eq!(pair.dsm.get(0, 0), 20.0);
            assert_eq!(pair.dtm.get(0, 0), 20.0);
            assert_eq!(pair.dtm.get(1, 0), 10.0);
            assert_eq!(pair.obstruction().get(0, 0), Some(0.0));
            assert_eq!(
                restored.cells[0].ground_method(),
                geometry::GroundMethod::MinimumReturnObserved
            );
            assert_eq!(pair.occupancy.total[0], 1);
            assert_eq!(pair.occupancy.bare[0], 0);
        }
    }

    fn ingest_native_las(pairs: &mut [SurfacePair], bytes: Vec<u8>, crs: SourceCrs) {
        let mut reader = Reader::new(std::io::Cursor::new(bytes)).expect("native LAS reader");
        let points = decode_points(
            &mut reader,
            &LocalFrame::centered(0.0, 0.0),
            crs,
            &[vec![(0.0, 8.0), (8.0, 8.0), (8.0, 0.0), (0.0, 0.0)]],
            &[(0.0, 8.0, 0.0, 8.0)],
        )
        .expect("decode native LAS returns");
        ingest_into_tiles(pairs, &points);
    }

    #[test]
    fn native_las_withheld_returns_cannot_raise_the_surface_or_lower_ground() {
        for (z, class) in [(100.0, 6), (-100.0, GROUND_CLASS)] {
            let mut withheld = native_return(z, class);
            withheld.is_withheld = true;
            let bytes = native_las_returns(&[
                native_return(0.0, GROUND_CLASS),
                native_return(6.0, 6),
                withheld,
            ]);
            let file = tempfile::NamedTempFile::with_suffix(".las").expect("LAS fixture");
            std::fs::write(file.path(), bytes).expect("write LAS fixture");
            let pairs = extract_surfaces_from_laz(
                file.path(),
                &LocalFrame::centered(0.0, 0.0),
                Some(SourceCrs::WebMercator),
                1.0,
                &[vec![(0.0, 8.0), (8.0, 8.0), (8.0, 0.0), (0.0, 0.0)]],
                &[(0.0, 8.0, 0.0, 8.0)],
            )
            .expect("reconstruct native LAS fixture");
            assert_eq!(pairs[0].dsm.get(0, 0), 6.0, "withheld class {class}");
            assert_eq!(pairs[0].dtm.get(0, 0), 0.0, "withheld class {class}");
            assert_eq!(pairs[0].obstruction().get(0, 0), Some(6.0));
            assert_eq!(pairs[0].occupancy.total[0], 2);
            assert_eq!(pairs[0].occupancy.bare[0], 1);
            assert_eq!(pairs[0].density().get(0, 0), Some(50));
        }
    }

    #[test]
    fn native_las_keeps_synthetic_and_overlap_returns_but_filters_noise() {
        let mut synthetic = native_return(6.0, 6);
        synthetic.is_synthetic = true;
        let mut overlap = native_return(9.0, 6);
        overlap.is_overlap = true;
        let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
        ingest_native_las(
            &mut pairs,
            native_las_returns(&[
                native_return(0.0, GROUND_CLASS),
                synthetic,
                overlap,
                native_return(-100.0, 7),
                native_return(100.0, 18),
            ]),
            SourceCrs::WebMercator,
        );
        assert_eq!(pairs[0].dsm.get(0, 0), 9.0);
        assert_eq!(pairs[0].dtm.get(0, 0), 0.0);
        assert_eq!(pairs[0].occupancy.total[0], 3);
        assert_eq!(pairs[0].occupancy.bare[0], 1);
        assert_eq!(pairs[0].density().get(0, 0), Some(67));
    }

    /// The normal LAS writer refuses malformed coordinates. Encode raw LAS
    /// records so the reader still exercises the actual scale/offset decoding.
    fn malformed_native_las(axis: usize, scale: f64, offset: f64, coordinate: i32) -> Vec<u8> {
        let mut header = las::raw::Header {
            number_of_point_records: 1,
            number_of_points_by_return: [1, 0, 0, 0, 0],
            x_scale_factor: 1.0,
            y_scale_factor: 1.0,
            z_scale_factor: 1.0,
            x_offset: 0.5,
            y_offset: 7.5,
            ..las::raw::Header::default()
        };
        let mut point = las::raw::Point {
            flags: las::raw::point::Flags::TwoByte(9, 2),
            ..las::raw::Point::default()
        };
        match axis {
            0 => {
                header.x_scale_factor = scale;
                header.x_offset = offset;
                point.x = coordinate;
            }
            1 => {
                header.y_scale_factor = scale;
                header.y_offset = offset;
                point.y = coordinate;
            }
            2 => {
                header.z_scale_factor = scale;
                header.z_offset = offset;
                point.z = coordinate;
            }
            _ => panic!("fixture axis"),
        }
        let mut bytes = Vec::new();
        header.write_to(&mut bytes).expect("raw LAS header");
        point
            .write_to(&mut bytes, &las::point::Format::new(0).expect("format 0"))
            .expect("raw LAS point");
        bytes
    }

    #[test]
    fn native_las_invalid_elevations_do_not_affect_extrema_or_return_counts() {
        for z in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e39, -1e39] {
            let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
            ingest_native_las(
                &mut pairs,
                malformed_native_las(2, 1.0, z, 0),
                SourceCrs::WebMercator,
            );
            assert_eq!(pairs[0].occupancy.total[0], 0, "invalid Z {z}");
            assert!(!pairs[0].has_classified_ground, "invalid Z {z}");
            ingest_native_las(
                &mut pairs,
                native_las_returns(&[native_return(0.0, GROUND_CLASS), native_return(6.0, 6)]),
                SourceCrs::WebMercator,
            );
            let pair = pairs
                .pop()
                .expect("surface pair")
                .finish()
                .expect("finish surface");
            assert_eq!(pair.dsm.get(0, 0), 6.0, "after invalid Z {z}");
            assert_eq!(pair.dtm.get(0, 0), 0.0, "after invalid Z {z}");
            assert_eq!(pair.obstruction().get(0, 0), Some(6.0));
            assert_eq!(pair.density().get(0, 0), Some(50));
        }
    }

    #[test]
    fn native_las_mercator_overflow_cannot_invent_returns_at_the_poles() {
        for (northing, latitude) in [(1e300, 90.0), (-1e300, -90.0)] {
            let mut reader = Reader::new(std::io::Cursor::new(malformed_native_las(
                1, 1.0, northing, 0,
            )))
            .expect("native LAS reader");
            let crop = (-4.0, 4.0, -4.0, 4.0);
            let points = decode_points(
                &mut reader,
                &LocalFrame::centered(latitude, 0.0),
                SourceCrs::WebMercator,
                &[vec![(-4.0, 4.0), (4.0, 4.0), (4.0, -4.0), (-4.0, -4.0)]],
                &[crop],
            )
            .expect("decode native LAS returns");
            let mut pairs = vec![SurfacePair::new(crop, 1.0)];
            ingest_into_tiles(&mut pairs, &points);
            assert!(pairs[0].occupancy.total.iter().all(|count| *count == 0));
            assert_eq!(pairs[0].dsm.filled_cells(), 0);
        }
    }

    #[test]
    fn native_las_valid_returns_after_coordinate_overflow_remain_usable() {
        let mut bytes = malformed_native_las(0, f64::MAX, 0.5, 2);
        let mut header =
            las::raw::Header::read_from(std::io::Cursor::new(&bytes)).expect("raw LAS header");
        header.number_of_point_records = 2;
        header.number_of_points_by_return[0] = 2;
        header
            .write_to(std::io::Cursor::new(&mut bytes))
            .expect("second return count");
        // x=0 restores a valid 0.5 m easting under the same scale/offset that
        // overflowed the first return. Both are decoded in the same stream.
        las::raw::Point {
            flags: las::raw::point::Flags::TwoByte(9, 2),
            ..las::raw::Point::default()
        }
        .write_to(&mut bytes, &las::point::Format::new(0).expect("format 0"))
        .expect("later valid LAS return");
        let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
        ingest_native_las(&mut pairs, bytes, SourceCrs::WebMercator);
        ingest_native_las(
            &mut pairs,
            native_las_returns(&[native_return(6.0, 6)]),
            SourceCrs::WebMercator,
        );
        assert_eq!(pairs[0].dtm.get(0, 0), 0.0);
        assert_eq!(pairs[0].obstruction().get(0, 0), Some(6.0));
        assert_eq!(pairs[0].occupancy.total[0], 2);
        assert_eq!(pairs[0].density().get(0, 0), Some(50));
    }

    #[test]
    fn native_las_invalid_horizontal_coordinates_cannot_hang_or_populate_a_crop() {
        const CHILD_ENV: &str = "RIDGECAST_TEST_INVALID_LAS_COORDINATES";
        if std::env::var_os(CHILD_ENV).is_none() {
            // Malformed longitudes used to hang in iterative wrapping. Keep
            // the regression bounded even if that failure is reintroduced.
            let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "engine::lidar::surface::tests::native_las_invalid_horizontal_coordinates_cannot_hang_or_populate_a_crop",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .spawn()
                .expect("coordinate regression subprocess");
            let started = std::time::Instant::now();
            loop {
                if let Some(status) = child.try_wait().expect("coordinate subprocess status") {
                    assert!(status.success(), "invalid coordinate regression failed");
                    return;
                }
                if started.elapsed() > std::time::Duration::from_secs(10) {
                    child.kill().expect("terminate hung coordinate regression");
                    child.wait().expect("reap coordinate regression");
                    panic!("invalid LAS coordinates must not hang reconstruction");
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }

        for (crs, axis, value) in [
            (SourceCrs::Wgs84, 0, 1e300),
            (SourceCrs::Wgs84, 0, 360.0),
            (SourceCrs::Wgs84, 1, 360.0),
            (SourceCrs::WebMercator, 0, 1e300),
            (
                SourceCrs::Utm {
                    zone: 31,
                    north: true,
                },
                0,
                1e300,
            ),
            (
                SourceCrs::Utm {
                    zone: 31,
                    north: true,
                },
                1,
                1e300,
            ),
        ] {
            let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
            ingest_native_las(&mut pairs, malformed_native_las(axis, 1.0, value, 0), crs);
            assert!(pairs[0].occupancy.total.iter().all(|count| *count == 0));
            ingest_native_las(
                &mut pairs,
                native_las_returns(&[native_return(0.0, GROUND_CLASS), native_return(6.0, 6)]),
                SourceCrs::WebMercator,
            );
            assert_eq!(pairs[0].obstruction().get(0, 0), Some(6.0));
            assert_eq!(pairs[0].density().get(0, 0), Some(50));
        }
        for axis in 0..2 {
            for (scale, offset, coordinate) in [
                (1.0, f64::NAN, 0),
                (1.0, f64::INFINITY, 0),
                (1.0, f64::NEG_INFINITY, 0),
                (f64::MAX, 0.0, 2),
            ] {
                let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
                ingest_native_las(
                    &mut pairs,
                    malformed_native_las(axis, scale, offset, coordinate),
                    SourceCrs::WebMercator,
                );
                assert!(pairs[0].occupancy.total.iter().all(|count| *count == 0));
            }
        }
    }

    #[test]
    fn canceled_cached_las_decode_refuses_valid_input_and_restores_other_work() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("survey.las");
        {
            let mut writer = las::Writer::from_path(&path, las::Header::default()).unwrap();
            for _ in 0..8192 {
                writer
                    .write_point(las::Point {
                        x: 0.,
                        y: 0.,
                        z: 10.,
                        ..Default::default()
                    })
                    .unwrap();
            }
        }
        let frame = LocalFrame::centered(0., 0.);
        let crops = [(-1., 1., -1., 1.)];
        let rings = [vec![(-1., -1.), (1., -1.), (1., 1.), (-1., 1.)]];
        let decode = || {
            let mut reader = Reader::from_path(&path).unwrap();
            decode_points(&mut reader, &frame, SourceCrs::Wgs84, &rings, &crops)
        };
        assert_eq!(decode().unwrap().len(), 8192);
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        crate::engine::download_tracker::with_task_cancellation(flag.clone(), || {
            let captured = crate::engine::download_tracker::current_task_cancellation();
            flag.store(0, Ordering::Relaxed);
            assert_eq!(decode().err().unwrap().code, SurfaceErrorCode::Canceled);
            let result = rayon::join(
                || {
                    crate::engine::download_tracker::with_captured_task_cancellation(
                        captured.clone(),
                        decode,
                    )
                },
                || {
                    crate::engine::download_tracker::with_captured_task_cancellation(
                        captured.clone(),
                        decode,
                    )
                },
            );
            assert_eq!(result.0.err().unwrap().code, SurfaceErrorCode::Canceled);
            assert_eq!(result.1.err().unwrap().code, SurfaceErrorCode::Canceled);
        });
        assert_eq!(decode().unwrap().len(), 8192);
    }

    #[test]
    fn invalid_and_oversized_crops_fail_before_allocation() {
        let Err(invalid) = surface_pairs_for_crops(&[(0.0, f64::INFINITY, 0.0, 1.0)], 1.0) else {
            panic!("non-finite bounds must be rejected");
        };
        assert_eq!(invalid.code, SurfaceErrorCode::SurfaceIncomplete);

        let Err(oversized) = surface_pairs_for_crops(&[(0.0, 100_000.0, 0.0, 100_000.0)], 1.0)
        else {
            panic!("an unbounded raster must be refused, not allocated");
        };
        assert_eq!(oversized.code, SurfaceErrorCode::SurfaceTooLarge);
    }

    #[test]
    fn a_pair_is_stored_as_the_height_between_its_two_surfaces() {
        // The subtraction the read path used to do on every sample now happens
        // once, here, and only the difference is kept.
        let mut pair = SurfacePair::new((0.0, 4.0, 0.0, 4.0), 1.0);
        for col in 0..pair.dsm.width {
            for row in 0..pair.dsm.height {
                pair.dsm.set(col, row, 112.0);
                pair.dtm.set(col, row, 100.0);
            }
        }
        // One cell where the ground is known but nothing stands on it, and one
        // where the surface returned nothing at all.
        pair.dsm.set(0, 0, 100.0);
        pair.dsm.set(1, 0, NODATA);

        let obstruction = pair.obstruction();
        assert_eq!(obstruction.get(2, 2), Some(12.0));
        assert_eq!(obstruction.get(0, 0), Some(0.0), "measured open ground");
        assert_eq!(obstruction.get(1, 0), None, "no surface return");

        // A DSM return below the ground beneath it is an artefact, not a pit.
        let mut sunken = SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0);
        sunken.dsm.set(0, 0, 99.5);
        sunken.dtm.set(0, 0, 100.0);
        assert_eq!(sunken.obstruction().get(0, 0), Some(0.0));
    }

    /// One decoded return for the ingest tests. `ground` picks the ASPRS class
    /// so a test states whether the return reached bare earth, not what number
    /// that class happens to be.
    fn point(x: f64, y: f64, z: f64, ground: bool) -> DecodedPoint {
        DecodedPoint {
            x,
            y,
            z,
            class: if ground { GROUND_CLASS } else { 1 },
        }
    }

    /// One decoded return with an explicit ASPRS class, for the density tests.
    fn classified(x: f64, y: f64, z: f64, class: u8) -> DecodedPoint {
        DecodedPoint { x, y, z, class }
    }

    /// Repeats a return `count` times, which is how a density is built up.
    fn returns(count: usize, x: f64, y: f64, z: f64, class: u8) -> Vec<DecodedPoint> {
        vec![classified(x, y, z, class); count]
    }

    #[test]
    fn return_ratio_is_stored_independently_from_height() {
        // Four cells with identical height possibilities but different return
        // classifications. This checks storage, not pulse penetration.
        let mut pairs = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
        let mut points = Vec::new();
        // Cell (0, 0): nine returns aloft and one ground return.
        points.extend(returns(9, 0.5, 1.5, 20.0, 5));
        points.extend(returns(1, 0.5, 1.5, 0.0, GROUND_CLASS));
        // Cell (1, 0): open ground — everything reaches bare earth.
        points.extend(returns(10, 1.5, 1.5, 0.0, GROUND_CLASS));
        // Cell (0, 1): a single wire at the same height as the conifer, over
        // grass. Just as tall, almost nothing there.
        points.extend(returns(1, 0.5, 0.5, 20.0, 5));
        points.extend(returns(19, 0.5, 0.5, 0.0, GROUND_CLASS));
        // Cell (1, 1): water. A return off a lake met no clutter.
        points.extend(returns(5, 1.5, 0.5, 0.0, WATER_CLASS));
        ingest_into_tiles(&mut pairs, &points);

        let density = pairs[0].density();
        assert_eq!(density.get(0, 0), Some(90), "non-bare return share");
        assert_eq!(density.get(1, 0), Some(0), "open ground");
        assert_eq!(density.get(0, 1), Some(5), "a single wire");
        assert_eq!(density.get(1, 1), Some(0), "open water is not clutter");

        // The height plane cannot distinguish the two return distributions,
        // which is why the diagnostic plane is stored independently.
        let obstruction = pairs[0].obstruction();
        assert_eq!(obstruction.get(0, 0), obstruction.get(0, 1));
    }

    #[test]
    fn an_unclassified_acquisition_reports_no_density_at_all() {
        // An acquisition that never labelled a bare surface cannot supply the
        // diagnostic ratio and must report no data.
        let mut pairs = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
        ingest_into_tiles(&mut pairs, &returns(8, 0.5, 1.5, 20.0, 1));

        let density = pairs[0].density();
        assert_eq!(density.get(0, 0), None);
        assert!(
            density
                .percent
                .iter()
                .all(|p| *p == geometry::DENSITY_NODATA),
            "an unclassified crop yields no measured density anywhere"
        );
    }

    #[test]
    fn a_cell_nothing_was_measured_in_has_no_density() {
        // Distinct from a stored zero: an empty cell has no diagnostic value.
        let mut pairs = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
        ingest_into_tiles(&mut pairs, &returns(4, 0.5, 1.5, 0.0, GROUND_CLASS));

        let density = pairs[0].density();
        assert_eq!(density.get(0, 0), Some(0), "measured, and open");
        assert_eq!(density.get(1, 1), None, "never measured");
    }

    #[test]
    fn a_density_raster_survives_the_geotiff_round_trip() {
        let directory = std::env::temp_dir().join(format!(
            "ridgecast-density-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&directory).expect("test directory");
        let path = directory.join("den-0-0.tif");

        let mut pairs = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
        let mut points = returns(3, 0.5, 1.5, 20.0, 5);
        points.extend(returns(1, 0.5, 1.5, 0.0, GROUND_CLASS));
        ingest_into_tiles(&mut pairs, &points);
        let written = pairs[0].density();

        write_density_geotiff(&path, &written).expect("write");
        let read = geometry::read_density_raster(&path, 1.0).expect("read");

        assert_eq!(read.width, written.width);
        assert_eq!(read.height, written.height);
        assert_eq!(read.percent, written.percent);
        assert!((read.origin_x - written.origin_x).abs() < 1e-6);
        assert!((read.origin_y - written.origin_y).abs() < 1e-6);
        assert_eq!(read.get(0, 0), Some(75));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn unclassified_returns_supply_a_minimum_ground_fallback() {
        let mut pairs = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
        ingest_into_tiles(
            &mut pairs,
            &[point(0.5, 1.5, 112.0, false), point(0.5, 1.5, 100.0, false)],
        );

        assert_eq!(pairs[0].obstruction().get(0, 0), Some(12.0));
    }

    #[test]
    fn classified_ground_discards_earlier_unclassified_candidates() {
        let mut pairs = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
        ingest_into_tiles(&mut pairs, &[point(1.5, 1.5, 90.0, false)]);
        ingest_into_tiles(&mut pairs, &[point(0.5, 1.5, 100.0, true)]);

        assert_eq!(pairs[0].dtm.get(1, 0), NODATA);
        assert_eq!(pairs[0].dtm.get(0, 0), 100.0);
    }

    #[test]
    fn the_stored_height_keeps_everything_the_clamp_would_have_kept() {
        use super::super::geometry::{
            OBSTRUCTION_CEILING_M, OBSTRUCTION_STEP_M, dequantize_obstruction, quantize_obstruction,
        };
        // `class_aware_surface_height` clamps at 150 m to keep tall trees and
        // high-rise structures while rejecting impossible spikes. The byte has
        // to reach at least that far or the quantisation, not the clamp, would
        // be deciding what counts as a building.
        const { assert!(OBSTRUCTION_CEILING_M >= 150.0) };
        for height in [0.0, 0.6, 3.0, 12.0, 30.0, 149.4] {
            let round_tripped =
                dequantize_obstruction(quantize_obstruction(height)).expect("a measured height");
            assert!(
                (round_tripped - height).abs() <= OBSTRUCTION_STEP_M / 2.0,
                "{height} m came back as {round_tripped} m"
            );
        }
        // Above the ceiling it saturates rather than wrapping into the sentinel.
        let saturated =
            dequantize_obstruction(quantize_obstruction(400.0)).expect("saturation is a height");
        assert_eq!(saturated, OBSTRUCTION_CEILING_M);
        // Open ground and "nothing measured" must stay distinguishable.
        assert_eq!(dequantize_obstruction(quantize_obstruction(0.0)), Some(0.0));
        assert_eq!(
            dequantize_obstruction(super::super::geometry::OBSTRUCTION_NODATA),
            None
        );
    }

    #[test]
    fn decimating_the_ground_averages_the_block_it_stands_for() {
        use super::super::geometry::GROUND_DECIMATION as STEP;
        let mut ground = SurfaceRaster::new(0.0, STEP as f64 * 2.0, 0.0, STEP as f64 * 2.0, 1.0);
        // One block of a constant slope, one block with a single ditch in it,
        // and one block with nothing measured at all.
        for col in 0..ground.width {
            for row in 0..ground.height {
                ground.set(col, row, 100.0);
            }
        }
        ground.set(0, 0, 100.0 - (STEP * STEP) as f32);
        for col in STEP..ground.width {
            for row in 0..STEP {
                ground.set(col, row, NODATA);
            }
        }

        let decimated = ground.decimated();
        assert_eq!(decimated.width, 2);
        assert_eq!(decimated.height, 2);
        assert_eq!(decimated.resolution_m, STEP as f64);
        // The ditch is averaged across its block rather than becoming its value.
        assert!(
            (decimated.get(0, 0) - 99.0).abs() < 1e-3,
            "{}",
            decimated.get(0, 0)
        );
        // A block with no measured cell stays unmeasured.
        assert_eq!(decimated.get(1, 0), NODATA);
        // The corner is unchanged, so the decimated grid still starts where the
        // crop does.
        assert_eq!(decimated.min_x, ground.min_x);
        assert_eq!(decimated.max_y, ground.max_y);
    }

    #[test]
    fn an_obstruction_raster_survives_the_geotiff_round_trip() {
        let directory = std::env::temp_dir().join(format!(
            "ridgecast-obstruction-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&directory).expect("test directory should be created");
        let path = directory.join("obs-0-0.tif");

        let mut pair = SurfacePair::new((-16.0, 16.0, -16.0, 16.0), 1.0);
        for col in 0..pair.dsm.width {
            for row in 0..pair.dsm.height {
                pair.dtm.set(col, row, 50.0);
                pair.dsm.set(col, row, 50.0 + (col % 13) as f32 * 0.6);
            }
        }
        pair.dsm.set(3, 4, NODATA);
        let written = pair.obstruction();
        write_obstruction_geotiff(&path, &written)
            .expect("an obstruction raster should be written");

        let stored = std::fs::read(&path).expect("the file should exist");
        assert!(
            crate::engine::terrain::blob::is_compressed(&stored),
            "a byte raster this regular must be worth wrapping"
        );

        let read = super::super::geometry::read_obstruction_raster(&path, 1.0)
            .expect("a stored obstruction raster should decode");
        assert_eq!(read.width, written.width);
        assert_eq!(read.height, written.height);
        assert_eq!(
            read.levels, written.levels,
            "levels must round-trip exactly"
        );
        assert!((read.resolution_m - 1.0).abs() < 1e-9);
        // Georeferencing is what lets a reloaded surface land on the same
        // ground it was cut from.
        assert!((read.origin_x - written.origin_x).abs() < 1e-6);
        assert!((read.origin_y - written.origin_y).abs() < 1e-6);
        assert_eq!(read.get(3, 4), None, "the unmeasured cell stays unmeasured");

        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn a_surface_raster_survives_being_stored_compressed() {
        // Written through the blob writer and read back through the blob
        // reader, including the georeferencing tags: `read_raster` recovers the
        // local-frame origin from them, and a surface that loses them anchors
        // at the wrong place on the ground rather than failing outright.
        let directory = std::env::temp_dir().join(format!(
            "ridgecast-surface-blob-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&directory).expect("test directory should be created");
        let path = directory.join("dsm-0-0.tif");

        let mut raster = SurfaceRaster::new(0.0, 64.0, 0.0, 64.0, 1.0);
        for (index, value) in raster.data.iter_mut().enumerate() {
            // Smoothly varying, like real ground: a constant raster would
            // compress no matter how the bytes were laid out and prove nothing.
            *value = (index as f32) * 0.25;
        }
        raster.min_x = -32.0;
        raster.max_y = 32.0;
        write_geotiff(&path, &raster).expect("a surface raster should be written");

        let stored = std::fs::read(&path).expect("the file should exist");
        assert!(
            crate::engine::terrain::blob::is_compressed(&stored),
            "a float raster this regular must be worth wrapping"
        );
        assert!(
            (stored.len() as f64) < (raster.data.len() * 4) as f64 * 0.9,
            "stored {} bytes for {} samples",
            stored.len(),
            raster.data.len()
        );

        let read = super::super::geometry::read_raster(&path, 1.0)
            .expect("a compressed surface raster should decode");
        assert_eq!(read.width, raster.width);
        assert_eq!(read.height, raster.height);
        assert_eq!(read.values, raster.data, "samples must round-trip exactly");
        assert!((read.resolution_m - 1.0).abs() < 1e-9);
        // Half a cell out from the stored corner, matching the write path.
        assert!(
            (read.origin_x - (raster.min_x + raster.resolution_m / 2.0)).abs() < 1e-6,
            "{}",
            read.origin_x
        );
        assert!(
            (read.origin_y - (raster.max_y - raster.resolution_m / 2.0)).abs() < 1e-6,
            "{}",
            read.origin_y
        );

        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn a_surface_written_by_an_older_build_still_reads() {
        // Uncompressed rasters are already on disk everywhere. The wrapper is
        // detected from the file's own bytes, so a plain TIFF must decode with
        // no migration and no second extension to thread through the paths.
        let directory = std::env::temp_dir().join(format!(
            "ridgecast-surface-legacy-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&directory).expect("test directory should be created");
        let compressed = directory.join("new.tif");
        let plain = directory.join("old.tif");

        let mut raster = SurfaceRaster::new(0.0, 32.0, 0.0, 32.0, 1.0);
        for (index, value) in raster.data.iter_mut().enumerate() {
            *value = (index % 17) as f32;
        }
        write_geotiff(&compressed, &raster).expect("a surface raster should be written");

        // The same TIFF stored verbatim, as every build before compression did.
        let unwrapped =
            crate::engine::terrain::blob::read(&compressed).expect("the raster should unwrap");
        std::fs::write(&plain, &unwrapped).expect("the legacy file should be written");
        assert!(!crate::engine::terrain::blob::is_compressed(&unwrapped));

        let read = super::super::geometry::read_raster(&plain, 1.0)
            .expect("an uncompressed surface raster must still decode");
        assert_eq!(read.values, raster.data);

        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn a_cached_tile_is_served_without_touching_the_network() {
        // The whole point of the store: the second crop over the same ground
        // must not re-fetch. Proved by pointing the client at an address that
        // cannot resolve — if anything reaches the network this fails.
        let root = std::env::temp_dir().join(format!(
            "ridgecast-tilecache-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = std::fs::remove_dir_all(&root);
        super::super::cache::configure(&root);

        let base = "https://invalid.invalid/dataset/";
        let path = super::super::cache::tile_path(base, "4-2-3-1").expect("valid key");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("tile dir");
        std::fs::write(&path, b"cached tile bytes").expect("seed the tile");

        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_millis(250))
            .build()
            .expect("client");
        let bytes = fetch_tile(
            &client,
            base,
            "4-2-3-1",
            crate::engine::terrain::RasterBounds {
                west: 0.0,
                south: 0.0,
                east: 0.0,
                north: 0.0,
            },
            "1 m",
            None,
        )
        .expect("the cached tile is returned");
        assert_eq!(bytes, b"cached tile bytes");

        // An empty file is treated as a miss rather than trusted as a tile with
        // no points, so a truncated write cannot poison the store forever.
        std::fs::write(&path, b"").expect("truncate");
        assert!(
            fetch_tile(
                &client,
                base,
                "4-2-3-1",
                crate::engine::terrain::RasterBounds {
                    west: 0.0,
                    south: 0.0,
                    east: 0.0,
                    north: 0.0
                },
                "1 m",
                None,
            )
            .is_err(),
            "an empty cached tile should fall through to the network"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    fn king_county_header() -> EptHeader {
        // Real USGS 3DEP WA_KingCo_1_2021 geometry: a ~109 km cube in EPSG:3857
        // with span 128.
        EptHeader {
            bounds: [
                -13_660_166.0,
                5_968_012.0,
                -55_203.0,
                -13_550_808.0,
                6_077_370.0,
                54_155.0,
            ],
            points: 1,
            span: 128,
            srs: EptSrs {
                authority: Some("EPSG".to_string()),
                horizontal: Some("3857".to_string()),
                wkt: None,
            },
        }
    }

    #[test]
    fn raster_binning_correctly_updates_max_and_min() {
        let mut raster = SurfaceRaster::new(-10.0, 10.0, -10.0, 10.0, 1.0);

        // DSM mode: max height
        raster.update_point(0.5, 0.5, 10.0, Surface::Dsm);
        raster.update_point(0.5, 0.5, 25.0, Surface::Dsm);
        raster.update_point(0.5, 0.5, 15.0, Surface::Dsm);

        let val = raster.get(10, 9); // col 10 (0..1), row 9 (0..1)
        assert_eq!(val, 25.0);

        // DTM mode: min height
        let mut dtm_raster = SurfaceRaster::new(-10.0, 10.0, -10.0, 10.0, 1.0);
        dtm_raster.update_point(0.5, 0.5, 25.0, Surface::Dtm);
        dtm_raster.update_point(0.5, 0.5, 10.0, Surface::Dtm);
        dtm_raster.update_point(0.5, 0.5, 15.0, Surface::Dtm);

        let dtm_val = dtm_raster.get(10, 9);
        assert_eq!(dtm_val, 10.0);
    }

    #[test]
    fn raster_gap_filling_fills_empty_cells() {
        let mut raster = SurfaceRaster::new(-5.0, 5.0, -5.0, 5.0, 1.0);
        raster.set(0, 0, 10.0);
        raster.set(2, 0, 20.0);
        assert_eq!(raster.get(1, 0), NODATA);

        raster.fill_gaps(1, 1).expect("fill test raster");
        assert_eq!(raster.get(1, 0), 15.0);
    }

    #[test]
    fn repeated_passes_close_a_void_wider_than_the_window() {
        let mut raster = SurfaceRaster::new(0.0, 9.0, 0.0, 1.0, 1.0);
        raster.set(0, 0, 10.0);
        raster.set(8, 0, 10.0);
        // One radius-1 pass cannot reach the middle of a seven-cell void.
        let mut single = raster.clone();
        single.fill_gaps(1, 1).expect("fill test raster");
        assert_eq!(single.get(4, 0), NODATA);

        raster.fill_gaps(1, 4).expect("fill test raster");
        assert_ne!(raster.get(4, 0), NODATA);
    }

    #[test]
    fn directional_interpolation_crosses_a_large_building_footprint() {
        let mut raster = SurfaceRaster::new(0.0, 41.0, 0.0, 41.0, 1.0);
        for row in 0..41 {
            for column in 0..41 {
                raster.set(column, row, 100.0 + column as f32 * 0.2 + row as f32 * 0.1);
            }
        }
        for row in 5..36 {
            for column in 5..36 {
                raster.set(column, row, NODATA);
            }
        }

        raster
            .interpolate_enclosed_gaps(40)
            .expect("fill test raster");

        assert!((raster.get(20, 20) - 106.0).abs() < 1e-4);
        assert_eq!(raster.get(10, 10), 103.0);
    }

    #[test]
    fn directional_interpolation_does_not_cross_an_unbounded_or_oversized_gap() {
        let mut oversized = SurfaceRaster::new(0.0, 20.0, 0.0, 1.0, 1.0);
        oversized.set(0, 0, 10.0);
        oversized.set(19, 0, 20.0);
        oversized
            .interpolate_enclosed_gaps(10)
            .expect("fill test raster");
        assert_eq!(oversized.get(10, 0), NODATA);

        let mut open = SurfaceRaster::new(0.0, 5.0, 0.0, 5.0, 1.0);
        open.set(4, 2, 10.0);
        open.interpolate_enclosed_gaps(10)
            .expect("fill test raster");
        assert_eq!(open.get(2, 2), NODATA);
    }

    #[test]
    fn web_mercator_inverse_matches_a_known_point() {
        // EPSG:3857 coordinates of 47.348 N, 122.216 W.
        let (lat, lon) = SourceCrs::WebMercator.to_wgs84(-13_605_022.9, 5_999_062.7);
        assert!((lon - -122.216).abs() < 0.001, "longitude was {lon}");
        assert!((lat - 47.348).abs() < 0.001, "latitude was {lat}");
    }

    #[test]
    fn utm_inverse_matches_a_published_reference() {
        // UTM 10N easting/northing of downtown Seattle.
        let (lat, lon) = SourceCrs::Utm {
            zone: 10,
            north: true,
        }
        .to_wgs84(550_200.0, 5_272_650.0);
        assert!((lat - 47.6062).abs() < 0.002, "latitude was {lat}");
        assert!((lon - -122.3321).abs() < 0.002, "longitude was {lon}");
    }

    #[test]
    fn epsg_codes_map_to_supported_projections() {
        assert_eq!(SourceCrs::from_epsg(3857), Some(SourceCrs::WebMercator));
        assert_eq!(SourceCrs::from_epsg(4326), Some(SourceCrs::Wgs84));
        assert_eq!(
            SourceCrs::from_epsg(32_610),
            Some(SourceCrs::Utm {
                zone: 10,
                north: true
            })
        );
        assert_eq!(
            SourceCrs::from_epsg(32_755),
            Some(SourceCrs::Utm {
                zone: 55,
                north: false
            })
        );
        assert_eq!(SourceCrs::from_epsg(2926), Some(SourceCrs::Epsg(2926)));
    }

    #[test]
    fn an_unsupported_crs_is_a_hard_error() {
        let mut header = king_county_header();
        header.srs.horizontal = Some("999999".to_string());
        assert!(header.crs().is_err());

        assert_eq!(
            king_county_header().crs().ok(),
            Some(SourceCrs::WebMercator)
        );
    }

    #[test]
    fn node_extent_comes_from_the_cube_not_the_span() {
        let header = king_county_header();
        assert!((header.cube_size() - 109_358.0).abs() < 1.0);

        let frame = LocalFrame::centered(47.36, -122.03);
        let root = EptNode {
            depth: 0,
            x: 0,
            y: 0,
            z: 0,
        };
        let (min_x, max_x, _, _) = root.local_bounds(&header, SourceCrs::WebMercator, &frame);
        // Reading `span` as a distance would make the root node 128 m wide.
        assert!(
            max_x - min_x > 50_000.0,
            "root node spanned only {} m",
            max_x - min_x
        );
    }

    #[test]
    fn only_nodes_overlapping_the_crop_are_selected() {
        let header = king_county_header();
        let frame = LocalFrame::centered(47.36, -122.03);
        let crop = (-1_000.0, 1_000.0, -1_000.0, 1_000.0);
        let rings = vec![vec![
            (crop.0, crop.2),
            (crop.1, crop.2),
            (crop.1, crop.3),
            (crop.0, crop.3),
            (crop.0, crop.2),
        ]];

        // At depth 6 the cube is split 64 ways; at most a handful of those
        // ~1.7 km nodes can touch a 2 km crop centered on the frame origin.
        let overlapping = (0..64)
            .flat_map(|x| {
                (0..64).map(move |y| EptNode {
                    depth: 6,
                    x,
                    y,
                    z: 0,
                })
            })
            .filter(|node| node.overlaps_any(&header, SourceCrs::WebMercator, &frame, &rings))
            .count();
        assert!(
            (1..=9).contains(&overlapping),
            "{overlapping} depth-6 nodes overlapped a 2 km crop"
        );
    }

    #[test]
    fn diagonal_corridor_excludes_nodes_its_envelope_would_select() {
        let corridor = vec![
            (-1_000.0, -1_100.0),
            (1_100.0, 1_000.0),
            (1_000.0, 1_100.0),
            (-1_100.0, -1_000.0),
            (-1_000.0, -1_100.0),
        ];
        let node_bounds = (-1_100.0, -900.0, 900.0, 1_100.0);

        // The node touches the corridor's enclosing box but not its buffered
        // line. Selecting by the envelope would download this EPT payload.
        assert!(node_bounds.0 <= 1_100.0 && node_bounds.1 >= -1_100.0);
        assert!(node_bounds.2 <= 1_100.0 && node_bounds.3 >= -1_100.0);
        assert!(!geometry::ring_meets_box(&corridor, node_bounds));
    }

    #[test]
    fn fetch_depth_resolves_the_requested_ground_resolution() {
        let header = king_county_header();
        // 109,358 m cube / (128 voxels * 1 m) -> depth 10 resolves 1 m.
        assert_eq!(
            header.depth_for_resolution(
                1.0,
                SourceCrs::WebMercator,
                &LocalFrame::centered(47.36, -122.03)
            ),
            10
        );
        // A coarser target needs fewer levels, so fewer requests.
        assert!(
            header.depth_for_resolution(
                5.0,
                SourceCrs::WebMercator,
                &LocalFrame::centered(47.36, -122.03)
            ) < header.depth_for_resolution(
                1.0,
                SourceCrs::WebMercator,
                &LocalFrame::centered(47.36, -122.03)
            )
        );
    }

    #[test]
    fn hierarchy_keys_round_trip() {
        let node = EptNode::parse("6-10-16-32").expect("valid key");
        assert_eq!((node.depth, node.x, node.y, node.z), (6, 10, 16, 32));
        assert_eq!(node.key(), "6-10-16-32");
        assert!(EptNode::parse("6-10-16").is_none());
        assert!(EptNode::parse("6-10-16-32-1").is_none());
    }

    #[test]
    fn hierarchy_pages_use_signed_counts() {
        // The real WA_KingCo_1_2021 root page carries 1,837 of these. Parsing
        // the page as unsigned fails outright and yields no nodes at all.
        let page: HashMap<String, i64> =
            serde_json::from_str(r#"{"0-0-0-0": 7600, "6-10-16-32": -1}"#).expect("signed parse");
        assert_eq!(page.get("6-10-16-32"), Some(&-1));
        assert!(serde_json::from_str::<HashMap<String, u64>>(r#"{"6-10-16-32": -1}"#).is_err());
    }

    #[test]
    fn georeferencing_survives_the_geotiff_round_trip() {
        let directory = std::env::temp_dir().join(format!(
            "ridgecast-geotiff-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let path = directory.join("dsm.tif");

        let mut raster = SurfaceRaster::new(-400.0, -200.0, 150.0, 300.0, 2.0);
        raster.set(0, 0, 42.0);
        write_geotiff(&path, &raster).expect("write");

        let reloaded = super::super::geometry::read_raster(&path, 2.0).expect("read");
        assert_eq!(reloaded.width, raster.width);
        assert_eq!(reloaded.height, raster.height);
        assert_eq!(reloaded.resolution_m, 2.0);
        assert!(
            (reloaded.origin_x - (raster.min_x + raster.resolution_m / 2.0)).abs() < 1e-6,
            "origin_x was {} not {}",
            reloaded.origin_x,
            raster.min_x
        );
        assert!(
            (reloaded.origin_y - (raster.max_y - raster.resolution_m / 2.0)).abs() < 1e-6,
            "origin_y was {} not {}",
            reloaded.origin_y,
            raster.max_y
        );
        // The upper-left sample must be readable at the coordinate it was
        // written at, which is exactly what the missing tags used to break.
        assert_eq!(
            reloaded.cell_at(
                raster.min_x + raster.resolution_m / 2.0,
                raster.max_y - raster.resolution_m / 2.0
            ),
            Some((0usize, 0usize))
        );
        assert_eq!(reloaded.get(0, 0), Some(42.0));
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// End-to-end against the live USGS 3DEP bucket. Ignored by default so the
    /// suite stays offline; run with `--ignored` to re-verify the whole chain
    /// after touching hierarchy paging, CRS handling, or node bounds.
    #[test]
    #[ignore = "requires network access to the USGS 3DEP public EPT bucket"]
    fn a_real_3dep_acquisition_produces_a_populated_surface() {
        // A 300 m suburban crop inside the WA_KingCo_1_2021 acquisition.
        let frame = LocalFrame::centered(47.361_071_3, -122.035_659_9);
        let crop = (-150.0, 150.0, -150.0, 150.0);
        let pairs = extract_surfaces_from_ept_url(
            "https://s3-us-west-2.amazonaws.com/usgs-lidar-public/WA_KingCo_1_2021/ept.json",
            &frame,
            1.0,
            &[vec![
                (crop.0, crop.2),
                (crop.1, crop.2),
                (crop.1, crop.3),
                (crop.0, crop.3),
                (crop.0, crop.2),
            ]],
            &[crop],
            &AtomicBool::new(false),
        )
        .expect("the acquisition must resolve");
        // A crop this small is well under the tiling threshold, so it must come
        // back as exactly one raster.
        assert_eq!(pairs.len(), 1);
        let pair = &pairs[0];

        let cells = pair.dsm.width * pair.dsm.height;
        assert_eq!(cells, 300 * 300);
        // The whole point: the raster must actually contain LiDAR. Before the
        // hierarchy and CRS fixes this was uniformly NODATA.
        assert!(
            pair.dsm.filled_cells() * 10 > cells * 9,
            "DSM filled only {} of {cells} cells",
            pair.dsm.filled_cells()
        );
        assert!(
            pair.dtm.filled_cells() * 10 > cells * 9,
            "DTM filled only {} of {cells} cells",
            pair.dtm.filled_cells()
        );

        // The crop sits roughly 10–140 m above the ellipsoid. The surface
        // model must reach at least the bare-earth elevation in each cell.
        let mut checked = 0usize;
        for row in 0..pair.dsm.height {
            for col in 0..pair.dsm.width {
                let (dsm, dtm) = (pair.dsm.get(col, row), pair.dtm.get(col, row));
                if dsm == NODATA || dtm == NODATA {
                    continue;
                }
                assert!(
                    (-20.0..300.0).contains(&dsm),
                    "implausible DSM elevation {dsm} at {col},{row}"
                );
                assert!(
                    dsm >= dtm - 1.0,
                    "surface {dsm} fell below ground {dtm} at {col},{row}"
                );
                checked += 1;
            }
        }
        assert!(checked > 0, "no cell had both a DSM and a DTM sample");

        // Suburbia has buildings and trees, so some cells must stand clearly
        // above bare earth; an all-zero difference would mean the DSM had
        // silently collapsed onto the DTM.
        let tallest = (0..pair.dsm.height)
            .flat_map(|row| (0..pair.dsm.width).map(move |col| (col, row)))
            .filter_map(|(col, row)| {
                let (dsm, dtm) = (pair.dsm.get(col, row), pair.dtm.get(col, row));
                (dsm != NODATA && dtm != NODATA).then_some(dsm - dtm)
            })
            .fold(f32::MIN, f32::max);
        assert!(tallest > 3.0, "tallest obstruction was only {tallest} m");
        println!(
            "DSM {}/{} cells, DTM {}/{} cells, tallest obstruction {tallest:.1} m",
            pair.dsm.filled_cells(),
            cells,
            pair.dtm.filled_cells(),
            cells
        );
    }

    #[test]
    fn tight_cache_with_overlapping_consumers_avoids_repeat_downloads_and_releases_leases() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::engine::disk_cache::clear_leases_for_test();
        let scratch = tempfile::tempdir().unwrap();
        let _root = super::super::cache::TestRootRestore::replace(scratch.path());
        let base = "http://127.0.0.1:9/overlapping/";
        let body = native_las_returns(&[native_return(0.0, 2), native_return(5.0, 6)]);
        seed_ept(base, &[("0-0-0-0", &body)]);

        let frame = LocalFrame::centered(0.0, 0.0);
        let rings = [vec![(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]];
        let cancel = AtomicBool::new(false);
        let plan = plan_tiles(
            &format!("{base}ept.json"),
            &frame,
            &rings,
            &[(0.0, 8.0, 0.0, 8.0)],
            1.0,
            &cancel,
        )
        .unwrap();

        assert_eq!(crate::engine::disk_cache::active_lease_count(), 0);

        // First consumer executes build_surfaces_from_plan
        let build1 = build_surfaces_from_plan(
            &plan,
            &cancel,
            crate::engine::download_tracker::cancel_all_generation(),
        )
        .unwrap();
        assert_eq!(build1.report.accepted_points, 2);

        // After completion, all leases are released
        assert_eq!(crate::engine::disk_cache::active_lease_count(), 0);

        // Acquire an explicit lease representing an active consumer holding the tile
        let tile_path = super::super::cache::tile_path(base, "0-0-0-0").unwrap();
        let lease = crate::engine::disk_cache::CacheLease::acquire(&tile_path);
        assert!(crate::engine::disk_cache::is_leased(&tile_path));
        assert_eq!(crate::engine::disk_cache::active_lease_count(), 1);

        // An overlapping second consumer builds from the same plan
        let build2 = build_surfaces_from_plan(
            &plan,
            &cancel,
            crate::engine::download_tracker::cancel_all_generation(),
        )
        .unwrap();
        assert_eq!(build2.report.accepted_points, 2);

        // Overlapping consumer finished; the explicit lease is still held
        assert!(crate::engine::disk_cache::is_leased(&tile_path));
        assert_eq!(crate::engine::disk_cache::active_lease_count(), 1);

        // Eviction / trimming attempted under tight storage capacity will not evict the leased tile
        let _ = crate::engine::disk_cache::admit_category_storage(
            crate::engine::disk_cache::CacheCategory::PointClouds,
            1,
        );
        // Leased tile definitely still exists
        assert!(tile_path.exists());
        assert!(crate::engine::disk_cache::is_leased(&tile_path));

        // When the final consumer releases the lease
        drop(lease);
        assert!(!crate::engine::disk_cache::is_leased(&tile_path));
        assert_eq!(crate::engine::disk_cache::active_lease_count(), 0);
    }

    #[test]
    fn decimation_and_obstruction_respect_cancellation() {
        let raster = SurfaceRaster::new(0.0, 100.0, 0.0, 100.0, 1.0);
        let cancel = AtomicBool::new(true);
        let decimated_err = raster.try_decimated_cancellable(&cancel);
        assert!(
            decimated_err.is_err(),
            "decimation should cancel immediately when token is set"
        );

        let pair = SurfacePair::try_new((0.0, 100.0, 0.0, 100.0), 1.0).unwrap();
        let obstruction_err = pair.try_obstruction_cancellable(&cancel);
        assert!(
            obstruction_err.is_err(),
            "obstruction should cancel immediately when token is set"
        );

        // When cancel is false, they should succeed
        let not_canceled = AtomicBool::new(false);
        assert!(raster.try_decimated_cancellable(&not_canceled).is_ok());
        assert!(pair.try_obstruction_cancellable(&not_canceled).is_ok());
    }
}
