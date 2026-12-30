//! Land-cover sources and cache management.
//!
//! This module provides the `LandCoverManager` which handles downloading, caching,
//! and querying NLCD, registered categorical crops, and automatic cover tiles.
//!
//! ## Data Source
//! MRLC NLCD takes precedence in the contiguous US, Alaska and Hawaii.
//! Registered crops follow, then ESA WorldCover and the Canadian and
//! Greenland high-Arctic fallbacks.
//!
//! ## Implementation Note
//! The TIFF decoder is pure Rust. Automatic tiles cover one degree and retain
//! their original classes alongside mapped RF categories.

use crate::engine::terrain::RasterBounds;
use directories::ProjectDirs;
use lru::LruCache;
use rayon::prelude::*;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

mod canada_auto;
mod classification;
mod modis_auto;
mod nlcd;
mod worldcover_auto;

pub use classification::{
    CLCPLUS_MAPPING_VERSION, CategoricalSample, LandCoverClass, LandCoverConfig, LandCoverProvider,
    WORLDCOVER_MAPPING_VERSION, clcplus_crosswalk, worldcover_crosswalk,
};
use classification::{categorical_crosswalk, categorical_mapping_version, categorical_provider};
#[cfg(test)]
use nlcd::{NLCD_LEGEND_COLORS, nlcd_reservation_size, regrid_regional_nlcd};
use nlcd::{NlcdSource, is_nlcd_tile_id};

/// Remove a corrupt managed crop only if it is still corrupt after acquiring
/// the publication lock. Another manager may have replaced it in the interim.
fn remove_invalid_automatic_crop(path: &std::path::Path, valid: impl Fn() -> bool) {
    if crate::offline_verification::inspecting() {
        return;
    }
    if path.exists() && !valid() {
        let _guard = crate::engine::disk_cache::mutation_guard(path);
        if !valid() && std::fs::remove_file(path).is_ok() {
            crate::engine::disk_cache::note_file_removed(path);
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub use worldcover_auto::write_test_crop;

pub(crate) const AUTOMATIC_CACHE_TILES: u64 = 8;
static NLCD_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct FailedLandCoverTiles(LruCache<String, Instant>);

impl FailedLandCoverTiles {
    fn new() -> Self {
        Self(LruCache::new(NonZeroUsize::new(8192).unwrap()))
    }

    fn contains(&self, id: &str) -> bool {
        self.0.peek(id).is_some_and(|until| *until > Instant::now())
    }

    fn insert(&mut self, id: String) {
        self.defer(id, Duration::from_secs(30));
    }

    fn defer(&mut self, id: String, delay: Duration) {
        self.0.put(id, Instant::now() + delay);
    }

    fn remove(&mut self, id: &str) {
        self.0.pop(id);
    }
}

/// Metadata and fully decoded pixel array for an NLCD 1x1 degree tile.
pub struct LandCoverTile {
    pub id: String, // e.g., "nlcd_n47_w123"
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
    pub width: u32,
    pub height: u32,
    /// The fully uncompressed raster data.
    /// A 30m 1x1 degree tile is ~13MB, making in-memory lookups instantaneous.
    pub data: Vec<u8>,
}

/// Immutable cache-only view for worker sampling. NLCD precedes registered
/// categorical rasters, whose order is their registration priority.
pub struct LoadedLandCoverSnapshot {
    nlcd: HashMap<(i32, i32), Arc<LandCoverTile>>,
    global: Vec<Arc<LandCoverTile>>,
    automatic: HashMap<(i32, i32), [Option<Arc<LandCoverTile>>; 3]>,
}

impl LoadedLandCoverSnapshot {
    pub(crate) fn tile_at(&self, lat: f64, lon: f64) -> Option<&Arc<LandCoverTile>> {
        let id = (lat.floor() as i32, lon.floor() as i32);
        let valid = |tile: &&Arc<LandCoverTile>| tile.valid_class_at(lat, lon);
        self.nlcd
            .get(&id)
            .filter(valid)
            .or_else(|| {
                self.global
                    .iter()
                    .filter(|tile| tile.contains_registered_pixel(lat, lon))
                    .find(valid)
            })
            .or_else(|| {
                self.automatic
                    .get(&id)?
                    .iter()
                    .zip([
                        worldcover_auto::valid_point(lat, lon),
                        canada_auto::valid_point(lat, lon),
                        modis_auto::valid_point(lat, lon),
                    ])
                    .filter_map(|(tile, in_range)| tile.as_ref().filter(|_| in_range))
                    .find(valid)
            })
    }

    pub fn sample(&self, lat: f64, lon: f64) -> u8 {
        self.tile_at(lat, lon)
            .map_or(0, |tile| tile.get_pixel(lat, lon))
    }

    pub(crate) fn generate_class_profile(
        &self,
        start: (f64, f64),
        end: (f64, f64),
        points: usize,
        cancel_flag: Option<&AtomicU64>,
        active_version: u64,
    ) -> Vec<u8> {
        let (lat1, lon1) = start;
        let (lat2, lon2) = end;
        let mut profile = Vec::with_capacity(points);
        if points == 0 {
            return profile;
        }
        let longitude_delta = (lon2 - lon1 + 180.0).rem_euclid(360.0) - 180.0;
        for i in 0..points {
            if i.is_multiple_of(10)
                && cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed) != active_version)
            {
                return Vec::new();
            }
            let t = i as f64 / (points.max(2) - 1) as f64;
            let lat = lat1 + (lat2 - lat1) * t;
            let lon_interp = lon1 + longitude_delta * t;
            let lon = if (-180.0..180.0).contains(&lon_interp) {
                lon_interp
            } else {
                (lon_interp + 180.0).rem_euclid(360.0) - 180.0
            };
            profile.push(self.sample(lat, lon));
        }
        profile
    }

    fn insert_automatic(&mut self, tile: Arc<LandCoverTile>) {
        let source = if tile.id.starts_with("worldcover_") {
            0
        } else if tile.id.starts_with("canada2020_") {
            1
        } else {
            2
        };
        let cell = (tile.min_lat as i32, tile.min_lon as i32);
        self.automatic.entry(cell).or_default()[source] = Some(tile);
    }
}

impl LandCoverTile {
    /// Inclusive bounds test in WGS84 degrees.
    pub fn contains(&self, lat: f64, lon: f64) -> bool {
        lat >= self.min_lat && lat <= self.max_lat && lon >= self.min_lon && lon <= self.max_lon
    }

    fn contains_registered_pixel(&self, lat: f64, lon: f64) -> bool {
        lon >= self.min_lon && lon < self.max_lon && lat > self.min_lat && lat <= self.max_lat
    }

    fn valid_class_at(&self, lat: f64, lon: f64) -> bool {
        LandCoverClass::from_value(self.get_pixel(lat, lon)) != LandCoverClass::NoData
    }

    /// Provider class value of the cell containing the point; 0 outside the tile.
    fn get_raw_pixel(&self, lat: f64, lon: f64) -> u8 {
        if !self.contains(lat, lon) || self.data.is_empty() {
            return 0;
        }

        // Percentage mapping across the bounding box.
        // Assuming WGS84 native bounding box and north-up raster orientation.
        let x_pct = (lon - self.min_lon) / (self.max_lon - self.min_lon);
        let y_pct = (self.max_lat - lat) / (self.max_lat - self.min_lat); // Y is top-down

        let col = (x_pct * self.width as f64).floor() as u32;
        let row = (y_pct * self.height as f64).floor() as u32;

        // Clamp to prevent out-of-bounds indexing at exact edges
        let safe_col = col.min(self.width.saturating_sub(1));
        let safe_row = row.min(self.height.saturating_sub(1));

        let idx = (safe_row * self.width + safe_col) as usize;

        if idx < self.data.len() {
            self.data[idx]
        } else {
            0
        }
    }

    /// RF class for the point. NLCD 32 (unconsolidated shore) uses the same
    /// clutter assumptions as barren land while its raw value remains available.
    pub fn get_pixel(&self, lat: f64, lon: f64) -> u8 {
        match self.get_raw_pixel(lat, lon) {
            32 => 31,
            other => other,
        }
    }

    /// Computes the fractional water coverage [0.0, 1.0] at a given geographic point
    /// using bilinear interpolation of the surrounding cells. Returns None if the point
    /// is outside the tile or if all surrounding cells contain NoData.
    pub fn water_coverage(&self, lat: f64, lon: f64) -> Option<f64> {
        if !self.contains(lat, lon) || self.data.is_empty() || self.width == 0 || self.height == 0 {
            return None;
        }

        let x_pct = (lon - self.min_lon) / (self.max_lon - self.min_lon);
        let y_pct = (self.max_lat - lat) / (self.max_lat - self.min_lat);

        // Clamp the coordinate before finding neighbours; clamping just the
        // lower index incorrectly blends the next cell into the outer edge.
        let continuous_x = (x_pct * self.width as f64 - 0.5).clamp(0.0, self.width as f64 - 1.0);
        let continuous_y = (y_pct * self.height as f64 - 0.5).clamp(0.0, self.height as f64 - 1.0);

        let col0 = (continuous_x.floor() as i64).clamp(0, self.width as i64 - 1) as usize;
        let col1 = (col0 + 1).min(self.width as usize - 1);
        let row0 = (continuous_y.floor() as i64).clamp(0, self.height as i64 - 1) as usize;
        let row1 = (row0 + 1).min(self.height as usize - 1);

        let fx = (continuous_x - continuous_x.floor()).clamp(0.0, 1.0);
        let fy = (continuous_y - continuous_y.floor()).clamp(0.0, 1.0);

        let get = |r: usize, c: usize| -> Option<f64> {
            let idx = r * self.width as usize + c;
            let val = self.data.get(idx).copied()?;
            if val == 0 {
                None
            } else if LandCoverClass::from_value(val) == LandCoverClass::OpenWater {
                Some(1.0)
            } else {
                Some(0.0)
            }
        };

        let c00 = get(row0, col0);
        let c10 = get(row0, col1);
        let c01 = get(row1, col0);
        let c11 = get(row1, col1);

        let corners = [
            (c00, (1.0 - fx) * (1.0 - fy)),
            (c10, fx * (1.0 - fy)),
            (c01, (1.0 - fx) * fy),
            (c11, fx * fy),
        ];

        let mut sum = 0.0;
        let mut total_weight = 0.0;
        for (val, weight) in corners {
            if let Some(w) = val {
                sum += w * weight;
                total_weight += weight;
            }
        }

        if total_weight > 0.0 {
            Some(sum / total_weight)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy)]
struct PlanePoint {
    x: f64,
    y: f64,
}

/// 2D cross product (z component) of two vectors from the origin.
fn cross(a: PlanePoint, b: PlanePoint) -> f64 {
    a.x * b.y - a.y * b.x
}

/// Signed area contributed by one polygon edge inside a circle centered at the
/// origin. Splitting at the edge/circle intersections makes each sub-edge
/// either a triangle (inside) or a circular sector (outside).
fn circle_edge_area(a: PlanePoint, b: PlanePoint, radius_m: f64) -> f64 {
    if radius_m <= 0.0 {
        return 0.0;
    }
    let d = PlanePoint {
        x: b.x - a.x,
        y: b.y - a.y,
    };
    let aa = d.x * d.x + d.y * d.y;
    let bb = 2.0 * (a.x * d.x + a.y * d.y);
    let cc = a.x * a.x + a.y * a.y - radius_m * radius_m;
    let mut cuts = vec![0.0, 1.0];
    if aa > 0.0 {
        let discriminant = bb * bb - 4.0 * aa * cc;
        if discriminant > 0.0 {
            let root = discriminant.sqrt();
            for t in [(-bb - root) / (2.0 * aa), (-bb + root) / (2.0 * aa)] {
                if t > 0.0 && t < 1.0 {
                    cuts.push(t);
                }
            }
        }
    }
    cuts.sort_by(|left, right| left.total_cmp(right));
    cuts.windows(2)
        .map(|window| {
            let point = |t: f64| PlanePoint {
                x: a.x + d.x * t,
                y: a.y + d.y * t,
            };
            let u = point(window[0]);
            let v = point(window[1]);
            let midpoint = point((window[0] + window[1]) * 0.5);
            if midpoint.x * midpoint.x + midpoint.y * midpoint.y <= radius_m * radius_m {
                cross(u, v) * 0.5
            } else {
                radius_m * radius_m * cross(u, v).atan2(u.x * v.x + u.y * v.y) * 0.5
            }
        })
        .sum()
}

/// Area in m^2 of the overlap between an origin-centered circle and the rectangle
/// `(x0, y0)-(x1, y1)` (meters), by summing signed per-edge contributions. Capped at the
/// rectangle's own area to absorb rounding.
fn circle_rectangle_intersection_area_m2(x0: f64, y0: f64, x1: f64, y1: f64, radius_m: f64) -> f64 {
    let corners = [
        PlanePoint { x: x0, y: y0 },
        PlanePoint { x: x1, y: y0 },
        PlanePoint { x: x1, y: y1 },
        PlanePoint { x: x0, y: y1 },
    ];
    let area: f64 = (0..4)
        .map(|index| circle_edge_area(corners[index], corners[(index + 1) % 4], radius_m))
        .sum();
    area.abs().min((x1 - x0).abs() * (y1 - y0).abs())
}

/// A snapshot of registered local categorical (WorldCover-style) sources with their decoded
/// tiles and rasters.
#[derive(Default)]
pub struct PreparedWorldCover {
    sources: Vec<crate::engine::local_raster::LocalRasterSource>,
    tiles: Vec<Arc<LandCoverTile>>,
    rasters: crate::engine::local_raster::LocalRasterStore,
}

type NlcdGapCache = Arc<RwLock<HashMap<String, (std::sync::Weak<LandCoverTile>, bool)>>>;
type CropLoader = fn(&std::path::Path, i32, i32) -> Option<worldcover_auto::AutomaticTile>;

/// Manages the loading, caching, and querying of land-cover data.
pub struct LandCoverManager {
    worldcover_publication: std::sync::Mutex<()>,
    worldcover_revision: std::sync::atomic::AtomicU64,
    global_sources: RwLock<Vec<crate::engine::local_raster::LocalRasterSource>>,
    global_rasters: crate::engine::local_raster::LocalRasterStore,
    global_tiles: RwLock<Vec<Arc<LandCoverTile>>>,
    automatic_tiles: Arc<RwLock<LruCache<String, Arc<worldcover_auto::AutomaticTile>>>>,
    automatic_generation: Arc<AtomicU64>,
    automatic_epoch: Arc<AtomicU64>,
    automatic_clear_revision: Arc<AtomicU64>,
    crop_sync_active: Arc<AtomicBool>,
    nlcd_gaps: NlcdGapCache,
    cache_dir: PathBuf,
    water_indices: Arc<std::sync::Mutex<super::site_water::WaterIndexCache>>,
    tiles: Arc<RwLock<LruCache<String, Arc<LandCoverTile>>>>,
    /// Advances whenever a decoded tile becomes available to cache-only map rendering.
    data_revision: Arc<AtomicUsize>,
    active_downloads: Arc<AtomicUsize>,
    active_decodes: Arc<AtomicUsize>,
    coverage_prefetch_active: Arc<AtomicBool>,
    in_flight_downloads: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    failed_tiles: Arc<RwLock<FailedLandCoverTiles>>,
    pub download_attempts: AtomicUsize,
}

/// Owns a single background pass, including its queued time.
/// Dropping on completion, cancellation or unwinding always reopens admission.
struct CoveragePrefetchClaim(Arc<AtomicBool>);

impl CoveragePrefetchClaim {
    fn try_start(active: &Arc<AtomicBool>) -> Option<Self> {
        active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .ok()
            .map(|_| Self(active.clone()))
    }
}

impl Drop for CoveragePrefetchClaim {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn coverage_prefetch_keys(
    points: &[(f64, f64, f64)],
    canceled: &dyn Fn() -> bool,
) -> std::collections::HashSet<(i32, i32)> {
    let mut keys = std::collections::HashSet::new();
    for &(lat, lon, radius_m) in points {
        if canceled() {
            return Default::default();
        }
        if !lat.is_finite()
            || !lon.is_finite()
            || !radius_m.is_finite()
            || !(-90.0..=90.0).contains(&lat)
            || !(-180.0..=180.0).contains(&lon)
            || radius_m < 0.0
        {
            continue;
        }
        let dlat = radius_m / 111_320.0;
        let dlon = radius_m / (111_320.0 * lat.to_radians().cos().abs().max(0.1));
        // Bound the candidate enumeration to the WorldCover product latitude
        // range and one wrapped revolution even for an extreme finite radius.
        let span = dlon.min(180.0);
        let kx0 = (lon - span).floor().max(-360.0) as i32;
        let kx1 = (lon + span).floor().min(359.0) as i32;
        let ky0 = (lat - dlat).floor().max(-60.0) as i32;
        let ky1 = (lat + dlat).floor().min(84.0) as i32;
        for kx in kx0..=kx1 {
            for ky in ky0..=ky1 {
                if canceled() {
                    return Default::default();
                }
                let nearest_lat = lat.clamp(ky as f64, (ky + 1) as f64);
                let nearest_lon = lon.clamp(kx as f64, (kx + 1) as f64);
                if crate::engine::terrain::haversine_distance_m(lat, lon, nearest_lat, nearest_lon)
                    > radius_m
                {
                    continue;
                }
                keys.insert(((kx + 180).rem_euclid(360) - 180, ky));
            }
        }
        if keys.len() == 360 * 145 {
            break;
        }
    }
    keys
}

/// One-degree cells touched by the shortest longitude/latitude line used for
/// categorical profile sampling. Include both sides of near-corner crossings
/// rather than relying on a fixed sample spacing.
fn path_cells(a: (f64, f64), b: (f64, f64)) -> Vec<(i32, i32)> {
    if ![a.0, a.1, b.0, b.1].iter().all(|value| value.is_finite())
        || !(-90.0..=90.0).contains(&a.0)
        || !(-90.0..=90.0).contains(&b.0)
        || !(-180.0..=180.0).contains(&a.1)
        || !(-180.0..=180.0).contains(&b.1)
    {
        return Vec::new();
    }
    let delta_lat = b.0 - a.0;
    let delta_lon = (b.1 - a.1 + 180.0).rem_euclid(360.0) - 180.0;
    let mut crossings = vec![0.0, 1.0];
    for (origin, delta) in [(a.0, delta_lat), (a.1, delta_lon)] {
        if delta == 0.0 {
            continue;
        }
        let end = origin + delta;
        for boundary in (origin.min(end).floor() as i32 + 1)..=(origin.max(end).ceil() as i32 - 1) {
            let t = (boundary as f64 - origin) / delta;
            if t > 0.0 && t < 1.0 {
                crossings.push(t);
            }
        }
    }
    crossings.sort_by(f64::total_cmp);
    crossings.dedup_by(|a, b| *a == *b);
    let mut cells = std::collections::HashSet::new();
    let mut insert = |t: f64| {
        let lat = a.0 + delta_lat * t;
        let lon = (a.1 + delta_lon * t + 180.0).rem_euclid(360.0) - 180.0;
        if worldcover_auto::valid_point(lat, lon)
            || canada_auto::valid_point(lat, lon)
            || modis_auto::valid_point(lat, lon)
            || LandCoverManager::nlcd_applies(lat, lon)
        {
            cells.insert((lon.floor() as i32, lat.floor() as i32));
        }
    };
    for &t in &crossings {
        insert(t);
    }
    for pair in crossings.windows(2) {
        insert(pair[0] + (pair[1] - pair[0]) * 0.5);
    }
    let mut result: Vec<_> = cells.into_iter().collect();
    result.sort_unstable();
    result
}

impl LandCoverManager {
    /// Prepare every categorical degree crossed by an explicit link on its
    /// worker. Missing source coverage fails open; cancellation stops further
    /// cells and is propagated into automatic WorldCover range reads.
    pub(crate) fn prepare_link_path(
        &self,
        a: (f64, f64),
        b: (f64, f64),
        cancel: &Arc<AtomicBool>,
    ) -> bool {
        for (lon, lat) in path_cells(a, b) {
            if cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
            {
                return false;
            }
            if !self.coverage_cell_ready((lon, lat)) {
                self.fetch_tile_for_point_cancellable(
                    lat as f64 + 0.5,
                    lon as f64 + 0.5,
                    Some(cancel),
                );
            }
        }
        !cancel.load(Ordering::Relaxed) && crate::engine::download_tracker::current_task_active()
    }

    /// Creates a manager caching under `cache_dir_override` or the per-user cache `landcover`
    /// directory. Creating the directory is best effort. Starts empty; tiles load on demand.
    pub fn new(cache_dir_override: Option<PathBuf>) -> Self {
        let cache_dir = cache_dir_override.unwrap_or_else(|| {
            let proj_dirs = ProjectDirs::from("com", "ridgecast", "ridgecast")
                .map(|directories| directories.cache_dir().to_path_buf())
                .unwrap_or_else(|| std::env::temp_dir().join("ridgecast"));
            proj_dirs.join("landcover")
        });
        std::fs::create_dir_all(&cache_dir).unwrap_or_default();

        Self {
            worldcover_publication: std::sync::Mutex::new(()),
            worldcover_revision: std::sync::atomic::AtomicU64::new(0),
            global_sources: RwLock::new(Vec::new()),
            global_rasters: crate::engine::local_raster::LocalRasterStore::default(),
            global_tiles: RwLock::new(Vec::new()),
            automatic_tiles: Arc::new(RwLock::new(LruCache::new(
                NonZeroUsize::new(AUTOMATIC_CACHE_TILES as usize).unwrap(),
            ))),
            automatic_generation: Arc::new(AtomicU64::new(
                crate::engine::disk_cache::land_cover_crop_generation(),
            )),
            automatic_epoch: Arc::new(AtomicU64::new(
                crate::engine::disk_cache::land_cover_crop_epoch(),
            )),
            crop_sync_active: Arc::new(AtomicBool::new(false)),
            automatic_clear_revision: Arc::new(AtomicU64::new(
                crate::engine::disk_cache::clear_revision(
                    crate::engine::disk_cache::CacheCategory::LandCover,
                ),
            )),
            nlcd_gaps: Arc::new(RwLock::new(HashMap::new())),
            cache_dir,
            water_indices: Arc::new(std::sync::Mutex::new(Default::default())),
            // A decoded NLCD degree tile is about 13 MiB. Retain a useful
            // working set without letting long map pans consume RAM forever.
            tiles: Arc::new(RwLock::new(LruCache::new(NonZeroUsize::new(32).unwrap()))),
            data_revision: Arc::new(AtomicUsize::new(0)),
            active_downloads: Arc::new(AtomicUsize::new(0)),
            active_decodes: Arc::new(AtomicUsize::new(0)),
            coverage_prefetch_active: Arc::new(AtomicBool::new(false)),
            in_flight_downloads: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            failed_tiles: Arc::new(RwLock::new(FailedLandCoverTiles::new())),
            download_attempts: AtomicUsize::new(0),
        }
    }

    /// Worker-only registration; original provider classes remain in the source raster.
    pub fn configure_worldcover(
        &self,
        sources: &[crate::engine::local_raster::LocalRasterSource],
        control: &crate::export_job::ExportControl,
    ) -> Result<(), String> {
        self.apply_worldcover(Self::prepare_worldcover(sources, control)?)
    }
    /// Decode and map on a worker; publication can wait for an immutable UI stamp.
    pub fn prepare_worldcover(
        sources: &[crate::engine::local_raster::LocalRasterSource],
        control: &crate::export_job::ExportControl,
    ) -> Result<PreparedWorldCover, String> {
        Self::prepare_crops(sources, control, None)
    }

    /// Inspection can use a lower-priority crop or automatic provider when a
    /// cached crop disappeared. Normal registration remains all-or-nothing.
    pub(crate) fn prepare_crops(
        sources: &[crate::engine::local_raster::LocalRasterSource],
        control: &crate::export_job::ExportControl,
        mut unavailable: Option<&mut Vec<usize>>,
    ) -> Result<PreparedWorldCover, String> {
        if sources.len() > crate::engine::local_raster::MAX_SOURCES {
            return Err("At most 16 categorical crops may be registered.".into());
        }
        let mut tiles = Vec::new();
        let mut rasters = Vec::new();
        for (index, source) in sources.iter().enumerate().filter(|(_, s)| s.enabled) {
            control.check()?;
            if !source.role.is_categorical() {
                return Err("Expected a declared categorical raster.".into());
            }
            if rasters
                .iter()
                .any(|r: &crate::engine::local_raster::LocalRaster| {
                    r.source.sha256 == source.sha256
                })
            {
                return Err("The same categorical raster cannot be registered twice with different interpretations.".into());
            }
            let raster = match crate::engine::local_raster::load_registered(source, control) {
                Ok(raster) => raster,
                Err(error) => {
                    control.check()?;
                    let Some(failed) = &mut unavailable else {
                        return Err(error);
                    };
                    failed.push(index + 1);
                    continue;
                }
            };
            let mut data = Vec::with_capacity(raster.tile.dense_pixels().unwrap_or_default().len());
            for value in raster.tile.dense_pixels().unwrap_or_default() {
                control.check()?;
                data.push(
                    if value.is_finite() && value.fract() == 0. && *value >= 0. && *value <= 255. {
                        categorical_crosswalk(source.role, *value as u8)
                            .map(|c| c as u8)
                            .unwrap_or(0)
                    } else {
                        0
                    },
                );
            }
            tiles.push(Arc::new(LandCoverTile {
                id: format!(
                    "worldcover-{:?}-map{}-{}",
                    source.role,
                    categorical_mapping_version(source.role),
                    source.sha256
                ),
                width: source.width as u32,
                height: source.height as u32,
                min_lon: source.bounds.west,
                max_lon: source.bounds.east,
                min_lat: source.bounds.south,
                max_lat: source.bounds.north,
                data,
            }));
            rasters.push(raster);
        }
        control.check()?;
        let prepared = crate::engine::local_raster::LocalRasterStore::default();
        prepared.replace(rasters)?;
        Ok(PreparedWorldCover {
            sources: sources.to_vec(),
            tiles,
            rasters: prepared,
        })
    }
    /// Memory-only publication after a caller's generation check.
    ///
    /// `worldcover_revision` works like a seqlock: it is odd while sources, rasters and tiles
    /// are being swapped and even when consistent, so `registered_source_fingerprint` and
    /// `fork_for_link_cache` can refuse to read a half-published state.
    pub fn apply_worldcover(&self, prepared: PreparedWorldCover) -> Result<(), String> {
        let _publication = self
            .worldcover_publication
            .lock()
            .map_err(|_| "WorldCover publication lock poisoned")?;
        let odd = self
            .worldcover_revision
            .load(Ordering::Relaxed)
            .wrapping_add(1)
            | 1;
        self.worldcover_revision.store(odd, Ordering::Release);
        self.global_rasters.replace_prepared(prepared.rasters)?;
        *self
            .global_sources
            .write()
            .map_err(|_| "WorldCover source lock poisoned")? = prepared.sources;
        *self
            .global_tiles
            .write()
            .map_err(|_| "WorldCover tile lock poisoned")? = prepared.tiles;
        self.data_revision.fetch_add(1, Ordering::Release);
        self.worldcover_revision.fetch_add(1, Ordering::Release);
        Ok(())
    }
    /// First registered WorldCover tile containing the point; earlier registrations win overlaps.
    fn global_tile(&self, lat: f64, lon: f64) -> Option<Arc<LandCoverTile>> {
        self.global_tiles
            .read()
            .ok()?
            .iter()
            .find(|t| t.contains(lat, lon))
            .cloned()
    }

    fn registered_tile_at(&self, lat: f64, lon: f64) -> Option<Arc<LandCoverTile>> {
        self.global_tiles
            .read()
            .ok()?
            .iter()
            .find(|tile| tile.contains_registered_pixel(lat, lon) && tile.valid_class_at(lat, lon))
            .cloned()
    }
    /// Uses decoded categorical pixels only; missing/mixed footprints remain
    /// eligible. Call from a worker after loading cached classification tiles.
    pub fn fully_water_bounds(
        &self,
        bounds: RasterBounds,
        cancellation: Option<(&AtomicU64, u64)>,
    ) -> bool {
        let lat = (bounds.south + bounds.north) / 2.0;
        let lon = (bounds.west + bounds.east) / 2.0;
        let (id, _, _) = Self::get_nlcd_tile_id(lat, lon);
        let local = self
            .tiles
            .read()
            .ok()
            .and_then(|tiles| tiles.peek(&id).cloned());
        // NLCD takes precedence over the global mapped land-cover fallback.
        local
            .or_else(|| self.global_tile(lat, lon))
            .or_else(|| {
                self.loaded_automatic(lat, lon)
                    .map(|source| source.tile.clone())
            })
            .or_else(|| {
                self.loaded_canada(lat, lon)
                    .map(|source| source.tile.clone())
            })
            .or_else(|| {
                self.loaded_modis(lat, lon)
                    .map(|source| source.tile.clone())
            })
            .is_some_and(|tile| super::site_water::fully_water(&tile, bounds, cancellation))
    }
    /// Worker-only batch classification. Resolve each NLCD degree once, retain
    /// its Arc while classifying, and reuse compact indices for immutable tiles.
    /// Candidates spanning source boundaries or unknown pixels remain eligible.
    pub fn prepare_site_water(
        &self,
        bounds: &[RasterBounds],
        cancel: &AtomicU64,
        expected: u64,
    ) -> Vec<bool> {
        let mut water = vec![false; bounds.len()];
        if crate::engine::terrain::is_main_thread() || cancel.load(Ordering::Relaxed) != expected {
            return water;
        }
        let mut degrees: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
        for (ordinal, footprint) in bounds.iter().enumerate() {
            if ordinal.is_multiple_of(1024) && cancel.load(Ordering::Relaxed) != expected {
                return water;
            }
            if ![
                footprint.west,
                footprint.east,
                footprint.south,
                footprint.north,
            ]
            .iter()
            .all(|edge| edge.is_finite())
                || footprint.west > footprint.east
                || footprint.south > footprint.north
                || footprint.west < -180.0
                || footprint.east > 180.0
                || footprint.south < -90.0
                || footprint.north > 90.0
            {
                continue;
            }
            let longitude = (footprint.west + footprint.east) * 0.5;
            let latitude = (footprint.south + footprint.north) * 0.5;
            degrees
                .entry((longitude.floor() as i32, latitude.floor() as i32))
                .or_default()
                .push(ordinal);
        }
        let globals = self
            .global_tiles
            .read()
            .map(|tiles| tiles.clone())
            .unwrap_or_default();
        let mut global_indices: Vec<Option<Arc<super::site_water::WaterTileIndex>>> =
            (0..globals.len()).map(|_| None).collect();
        let intersects = |tile: &LandCoverTile, footprint: RasterBounds| {
            tile.min_lon <= footprint.east
                && tile.max_lon >= footprint.west
                && tile.min_lat <= footprint.north
                && tile.max_lat >= footprint.south
        };
        // One group retains one additional NLCD Arc; a wide batch cannot pin
        // every degree beyond the manager's existing 32-tile decoded LRU.
        for ((longitude, latitude), ordinals) in degrees {
            if cancel.load(Ordering::Relaxed) != expected {
                water.fill(false);
                return water;
            }
            let nlcd = self.load_cached_nlcd_tile(latitude as f64 + 0.5, longitude as f64 + 0.5);
            let nlcd_index = nlcd.as_ref().and_then(|tile| {
                super::site_water::WaterIndexCache::prepare(
                    &self.water_indices,
                    tile,
                    cancel,
                    expected,
                )
            });
            let automatic = if nlcd.is_none() {
                self.load_automatic(latitude as f64 + 0.5, longitude as f64 + 0.5)
                    .or_else(|| {
                        canada_auto::cell_point(latitude, longitude)
                            .and_then(|(y, x)| self.load_canada(y, x))
                    })
            } else {
                None
            };
            let automatic_index = automatic.as_ref().and_then(|source| {
                super::site_water::WaterIndexCache::prepare(
                    &self.water_indices,
                    &source.tile,
                    cancel,
                    expected,
                )
            });
            let canada = if nlcd.is_none() {
                canada_auto::cell_point(latitude, longitude)
                    .and_then(|(y, x)| self.load_canada(y, x))
            } else {
                None
            };
            let canada_index = canada.as_ref().and_then(|source| {
                super::site_water::WaterIndexCache::prepare(
                    &self.water_indices,
                    &source.tile,
                    cancel,
                    expected,
                )
            });
            let modis = if nlcd.is_none() {
                modis_auto::cell_point(latitude, longitude).and_then(|(y, x)| self.load_modis(y, x))
            } else {
                None
            };
            let modis_index = modis.as_ref().and_then(|source| {
                super::site_water::WaterIndexCache::prepare(
                    &self.water_indices,
                    &source.tile,
                    cancel,
                    expected,
                )
            });
            if nlcd.is_none() {
                let combined =
                    ordinals
                        .iter()
                        .fold(bounds[ordinals[0]], |mut combined, &ordinal| {
                            let footprint = bounds[ordinal];
                            combined.west = combined.west.min(footprint.west);
                            combined.east = combined.east.max(footprint.east);
                            combined.south = combined.south.min(footprint.south);
                            combined.north = combined.north.max(footprint.north);
                            combined
                        });
                for (position, tile) in globals.iter().enumerate() {
                    if global_indices[position].is_none() && intersects(tile, combined) {
                        global_indices[position] = super::site_water::WaterIndexCache::prepare(
                            &self.water_indices,
                            tile,
                            cancel,
                            expected,
                        );
                    }
                }
            }
            if cancel.load(Ordering::Relaxed) != expected {
                water.fill(false);
                return water;
            }
            let classified: Vec<bool> = ordinals
                .par_iter()
                .map(|&ordinal| {
                    if cancel.load(Ordering::Relaxed) != expected {
                        return false;
                    }
                    let footprint = bounds[ordinal];
                    if let Some(tile) = &nlcd {
                        return nlcd_index.as_ref().is_some_and(|index| {
                            index.fully_water(tile, footprint, cancel, expected)
                        });
                    }
                    // The NLCD degree containing the center is absent. Crossing
                    // its boundary may introduce a primary tile in the next degree.
                    if footprint.west < longitude as f64
                        || footprint.east > longitude as f64 + 1.0
                        || footprint.south < latitude as f64
                        || footprint.north > latitude as f64 + 1.0
                    {
                        return false;
                    }
                    let center_lat = (footprint.south + footprint.north) * 0.5;
                    let center_lon = (footprint.west + footprint.east) * 0.5;
                    let position = globals
                        .iter()
                        .position(|tile| tile.contains(center_lat, center_lon));
                    let Some(position) = position else {
                        // Any registered crop crossing this footprint may have
                        // priority, so keep a mixed footprint eligible.
                        if globals.iter().any(|tile| intersects(tile, footprint)) {
                            return false;
                        }
                        let selected = if canada_auto::valid_point(center_lat, center_lon)
                            && canada.is_some()
                        {
                            canada.as_ref().zip(canada_index.as_ref())
                        } else if modis_auto::valid_point(center_lat, center_lon) && modis.is_some()
                        {
                            modis.as_ref().zip(modis_index.as_ref())
                        } else {
                            automatic.as_ref().zip(automatic_index.as_ref())
                        };
                        return selected.is_some_and(|(source, index)| {
                            index.fully_water(&source.tile, footprint, cancel, expected)
                        });
                    };
                    // Earlier imported crops take precedence wherever they overlap.
                    if globals[..position]
                        .iter()
                        .any(|tile| intersects(tile, footprint))
                    {
                        return false;
                    }
                    global_indices[position].as_ref().is_some_and(|index| {
                        index.fully_water(&globals[position], footprint, cancel, expected)
                    })
                })
                .collect();
            for (ordinal, classification) in ordinals.into_iter().zip(classified) {
                water[ordinal] = classification;
            }
        }
        if cancel.load(Ordering::Relaxed) != expected {
            water.fill(false);
        }
        water
    }

    /// Land-cover class at a point, with provenance. Cache-only (never downloads or decodes):
    /// a loaded NLCD tile wins, then enabled WorldCover rasters in registration order; `None`
    /// when neither has data there.
    pub fn categorical_sample(&self, lat: f64, lon: f64) -> Option<CategoricalSample> {
        let (id, _, _) = Self::get_nlcd_tile_id(lat, lon);
        if let Some(tile) = self.tiles.read().ok()?.peek(&id) {
            let original = tile.get_raw_pixel(lat, lon);
            let class = LandCoverClass::from_value(original);
            if class != LandCoverClass::NoData {
                return Some(CategoricalSample {
                    provider: NlcdSource::for_point(lat, lon)
                        .map_or(LandCoverProvider::Nlcd2021, NlcdSource::provider),
                    original_class: original,
                    mapped_class: Some(class),
                    source_sha256: None,
                    mapping_version: 0,
                });
            }
        }
        let mut unknown = None;
        for source in self
            .global_sources
            .read()
            .ok()?
            .iter()
            .filter(|s| s.enabled)
        {
            if let Some(raster) = self.global_rasters.get(source)
                && source.bounds.contains(lat, lon)
            {
                let original = raster
                    .nearest(lat, lon)
                    .filter(|v| v.fract() == 0. && *v >= 0. && *v <= 255.)
                    .map(|v| v as u8)
                    .unwrap_or(0);
                let sample = CategoricalSample {
                    provider: categorical_provider(source.role)?,
                    original_class: original,
                    mapped_class: categorical_crosswalk(source.role, original),
                    source_sha256: Some(source.sha256.clone()),
                    mapping_version: categorical_mapping_version(source.role),
                };
                if sample.mapped_class.is_some() {
                    return Some(sample);
                }
                if unknown.is_none() {
                    unknown = Some(sample);
                }
            }
        }
        self.synchronize_automatic_crops();
        if worldcover_auto::valid_point(lat, lon) {
            let id = worldcover_auto::id(lat.floor() as i32, lon.floor() as i32);
            if let Some(tile) = self.automatic_tiles.read().ok()?.peek(&id)
                && let Some(original) = tile.original_at(lat, lon)
            {
                let sample = CategoricalSample {
                    provider: LandCoverProvider::EsaWorldCover2021V200,
                    original_class: original,
                    mapped_class: worldcover_crosswalk(original),
                    source_sha256: Some(tile.source_sha256.clone()),
                    mapping_version: WORLDCOVER_MAPPING_VERSION,
                };
                if sample.mapped_class.is_some() {
                    return Some(sample);
                }
                if unknown.is_none() {
                    unknown = Some(sample);
                }
            }
        }
        if let Some(tile) = self.loaded_canada(lat, lon)
            && let Some(original) = tile.original_at(lat, lon)
        {
            let sample = CategoricalSample {
                provider: LandCoverProvider::CanadaLandCover2020,
                original_class: original,
                mapped_class: canada_auto::crosswalk(original),
                source_sha256: Some(tile.source_sha256.clone()),
                mapping_version: 1,
            };
            if sample.mapped_class.is_some() {
                return Some(sample);
            }
            if unknown.is_none() {
                unknown = Some(sample);
            }
        }
        if let Some(tile) = self.loaded_modis(lat, lon)
            && let Some(original) = tile.original_at(lat, lon)
        {
            let sample = CategoricalSample {
                provider: LandCoverProvider::ModisMcd12q12021,
                original_class: original,
                mapped_class: modis_auto::crosswalk(original),
                source_sha256: Some(tile.source_sha256.clone()),
                mapping_version: 1,
            };
            if sample.mapped_class.is_some() {
                return Some(sample);
            }
            if unknown.is_none() {
                unknown = Some(sample);
            }
        }
        unknown
    }
    /// Directory used for downloaded and decoded land-cover tiles.
    pub fn cache_dir(&self) -> &std::path::Path {
        &self.cache_dir
    }

    pub fn worldcover_sources(&self) -> Vec<crate::engine::local_raster::LocalRasterSource> {
        self.global_sources
            .read()
            .map(|sources| sources.clone())
            .unwrap_or_default()
    }

    /// Persistent identity of the actual restored WorldCover payloads. Missing
    /// configured rasters prevent reuse rather than matching an earlier load.
    /// `None` also means a publication was in flight (seqlock revision odd or changed mid-read).
    pub(crate) fn registered_source_fingerprint(&self) -> Option<[u8; 32]> {
        let revision = self.worldcover_revision.load(Ordering::Acquire);
        if !revision.is_multiple_of(2) {
            return None;
        }
        let sources = self.global_sources.read().ok()?;
        let digests = sources
            .iter()
            .filter(|source| source.enabled)
            .map(|source| {
                self.global_rasters
                    .snapshot(source)
                    .map(|snapshot| snapshot.digest)
            })
            .collect::<Option<Vec<_>>>()?;
        let digest = crate::engine::coverage_cache::stable_digest(&(
            WORLDCOVER_MAPPING_VERSION,
            CLCPLUS_MAPPING_VERSION,
            &*sources,
            digests,
        ));
        (revision == self.worldcover_revision.load(Ordering::Acquire)).then_some(digest)
    }

    /// Worker-owned disk generation for a persistent solve. Never inherits
    /// decoded NLCD tiles whose backing files may have been evicted/replaced.
    pub(crate) fn fork_for_link_cache(&self) -> Option<Self> {
        let mut fresh = Self::new(Some(self.cache_dir.clone()));
        fresh.copy_worldcover_from(self)?;
        fresh.in_flight_downloads = self.in_flight_downloads.clone();
        Some(fresh)
    }

    fn copy_worldcover_from(&mut self, other: &Self) -> Option<()> {
        let _publication = other.worldcover_publication.lock().ok()?;
        if !other
            .worldcover_revision
            .load(Ordering::Acquire)
            .is_multiple_of(2)
        {
            return None;
        }
        self.global_sources = RwLock::new(other.global_sources.read().ok()?.clone());
        self.global_rasters = other.global_rasters.fork();
        self.global_tiles = RwLock::new(other.global_tiles.read().ok()?.clone());
        Some(())
    }

    /// Starts the target NLCD cache with the current, validated WorldCover loadout.
    pub fn prepare_cache_replacement(
        &self,
        cache_dir: PathBuf,
        sources: &[crate::engine::local_raster::LocalRasterSource],
    ) -> Result<Self, String> {
        let mut fresh = Self::new(Some(cache_dir));
        let copied = fresh.copy_worldcover_from(self).is_some()
            && fresh
                .global_sources
                .get_mut()
                .is_ok_and(|copied| copied.as_slice() == sources)
            && sources
                .iter()
                .all(|source| !source.enabled || fresh.global_rasters.snapshot(source).is_some());
        if !copied {
            fresh.configure_worldcover(sources, &Default::default())?;
        }
        Ok(fresh)
    }

    /// Freeze registered WorldCover sources and retain the managed NLCD LRU.
    pub fn fork_for_site_scan(&self) -> Option<Self> {
        let mut frozen = self.fork_for_link_cache()?;
        frozen.tiles = self.tiles.clone();
        frozen.automatic_tiles = self.automatic_tiles.clone();
        frozen.automatic_generation = self.automatic_generation.clone();
        frozen.automatic_epoch = self.automatic_epoch.clone();
        frozen.automatic_clear_revision = self.automatic_clear_revision.clone();
        frozen.crop_sync_active = self.crop_sync_active.clone();
        frozen.nlcd_gaps = self.nlcd_gaps.clone();
        frozen.water_indices = self.water_indices.clone();
        frozen.data_revision = self.data_revision.clone();
        frozen.active_downloads = self.active_downloads.clone();
        frozen.active_decodes = self.active_decodes.clone();
        frozen.failed_tiles = self.failed_tiles.clone();
        Some(frozen)
    }

    /// Calculates the 1x1 degree bounding box strings and integers.
    fn get_nlcd_tile_id(lat: f64, lon: f64) -> (String, i32, i32) {
        let lat_int = lat.floor() as i32;
        let lon_int = lon.floor() as i32;

        let lat_prefix = if lat_int >= 0 {
            format!("n{:02}", lat_int)
        } else {
            format!("s{:02}", lat_int.abs())
        };
        let lon_prefix = if lon_int >= 0 {
            format!("e{:03}", lon_int)
        } else {
            format!("w{:03}", lon_int.abs())
        };

        let source_prefix =
            NlcdSource::for_point(lat, lon).map_or("nlcd", NlcdSource::cache_prefix);
        (
            format!("{}_{}_{}", source_prefix, lat_prefix, lon_prefix),
            lat_int,
            lon_int,
        )
    }

    /// Extracts lat/lon bounds strictly from our internal filename convention.
    pub(crate) fn parse_tile_id(id: &str) -> Option<(i32, i32)> {
        let (source, coords) = id.split_once('_')?;
        if !matches!(
            source,
            "nlcd" | "nlcd2016ak" | "nlcd2001hi" | "worldcover" | "canada2020" | "modis2021"
        ) {
            return None;
        }
        let (lat, lon) = coords.split_once('_')?;
        let coordinate = |text: &str, positive: u8, negative: u8, digits: usize| {
            let (&sign, magnitude) = text.as_bytes().split_first()?;
            if magnitude.len() != digits || !magnitude.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let value: i32 = text.get(1..)?.parse().ok()?;
            if sign == positive {
                Some(value)
            } else if sign == negative && value != 0 {
                Some(-value)
            } else {
                None
            }
        };
        let lat = coordinate(lat, b'n', b's', 2)?;
        let lon = coordinate(lon, b'e', b'w', 3)?;
        ((-90..90).contains(&lat) && (-180..180).contains(&lon)).then_some((lat, lon))
    }

    /// Warm the NLCD LRU on a worker. Automatic crops are restored on demand.
    pub fn preload_cached_tiles(self: &Arc<Self>) {
        let lcm = self.clone();
        rayon::spawn(move || {
            if let Ok(entries) = std::fs::read_dir(&lcm.cache_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) == Some("tif") {
                        let file_stem = path
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        if !is_nlcd_tile_id(&file_stem) {
                            continue;
                        }

                        let tile_id = file_stem.clone();

                        {
                            let tiles = lcm.tiles.read().unwrap_or_else(|e| e.into_inner());
                            if tiles.contains(&tile_id) {
                                continue;
                            }
                        }

                        if let Some((lat_int, lon_int)) = Self::parse_tile_id(&tile_id) {
                            lcm.active_decodes.fetch_add(1, Ordering::Relaxed);
                            if let Some(mut tile) = Self::load_tile_from_disk(&path) {
                                tile.id = tile_id.clone();
                                tile.min_lat = lat_int as f64;
                                tile.max_lat = (lat_int + 1) as f64;
                                tile.min_lon = lon_int as f64;
                                tile.max_lon = (lon_int + 1) as f64;

                                let mut tiles =
                                    lcm.tiles.write().unwrap_or_else(|e| e.into_inner());
                                if !tiles.contains(&tile.id) {
                                    tiles.put(tile.id.clone(), Arc::new(tile));
                                    lcm.data_revision.fetch_add(1, Ordering::Release);
                                }
                            }
                            lcm.active_decodes.fetch_sub(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        });
    }

    /// Whether any LandCover download is currently running (global tracker, not just this manager).
    pub fn is_downloading(&self) -> bool {
        let active = crate::engine::download_tracker::get_active_downloads();
        active.iter().any(|dl| {
            dl.download_type == "LandCover"
                && dl.status == crate::engine::download_tracker::DownloadStatus::Running
        })
    }

    pub fn clear_failed_tile(&self, tile_id: &str) {
        self.failed_tiles
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tile_id);
    }

    /// Clears the failed marker for the tile at the bounds' center and refetches it on a new
    /// thread. Does not block the caller.
    pub fn restart_download(self: &Arc<Self>, bounds: RasterBounds) {
        let lcm = self.clone();
        std::thread::spawn(move || {
            crate::engine::download_tracker::with_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::Retry,
                || {
                    let center_lat = (bounds.south + bounds.north) * 0.5;
                    let center_lon = (bounds.west + bounds.east) * 0.5;
                    let (tile_id, _, _) = Self::get_nlcd_tile_id(center_lat, center_lon);
                    lcm.clear_failed_tile(&tile_id);
                    lcm.clear_failed_tile(&worldcover_auto::id(
                        center_lat.floor() as i32,
                        center_lon.floor() as i32,
                    ));
                    lcm.clear_failed_tile(&canada_auto::id(
                        center_lat.floor() as i32,
                        center_lon.floor() as i32,
                    ));
                    lcm.clear_failed_tile(&modis_auto::id(
                        center_lat.floor() as i32,
                        center_lon.floor() as i32,
                    ));
                    lcm.fetch_tile_for_point(center_lat, center_lon);
                },
            );
        });
    }

    pub fn decoding_count(&self) -> usize {
        self.active_decodes.load(Ordering::Relaxed)
    }

    /// Compare memory-only cache event counters. Map paints and hot samples do
    /// not perform filesystem I/O; only changed crops are discarded.
    fn synchronize_automatic_crops(&self) {
        let generation = crate::engine::disk_cache::land_cover_crop_generation();
        let clear = crate::engine::disk_cache::clear_revision(
            crate::engine::disk_cache::CacheCategory::LandCover,
        );
        if self.automatic_generation.load(Ordering::Acquire) == generation
            && self.automatic_clear_revision.load(Ordering::Acquire) == clear
        {
            return;
        }
        let mut tiles = self
            .automatic_tiles
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let generation = crate::engine::disk_cache::land_cover_crop_generation();
        let clear = crate::engine::disk_cache::clear_revision(
            crate::engine::disk_cache::CacheCategory::LandCover,
        );
        if self.automatic_generation.load(Ordering::Relaxed) == generation
            && self.automatic_clear_revision.load(Ordering::Relaxed) == clear
        {
            return;
        }
        let epoch = crate::engine::disk_cache::land_cover_crop_epoch();
        let changed = if self.automatic_epoch.load(Ordering::Relaxed) != epoch
            || self.automatic_clear_revision.load(Ordering::Relaxed) != clear
        {
            let changed = !tiles.is_empty();
            tiles.clear();
            self.automatic_epoch.store(epoch, Ordering::Release);
            changed
        } else {
            let stale: Vec<_> = tiles
                .iter()
                .filter_map(|(id, tile)| {
                    let path = self.cache_dir.join(format!("{id}.tif"));
                    (tile.cache_revision
                        != crate::engine::disk_cache::land_cover_crop_revision(&path))
                    .then(|| id.clone())
                })
                .collect();
            let changed = !stale.is_empty();
            for id in stale {
                tiles.pop(&id);
            }
            changed
        };
        if changed {
            self.data_revision.fetch_add(1, Ordering::Release);
        }
        // A reader observing synchronized generations must see the removal.
        self.automatic_clear_revision
            .store(clear, Ordering::Release);
        self.automatic_generation
            .store(generation, Ordering::Release);
    }

    fn load_automatic_crop(
        &self,
        id: String,
        (lat, lon): (i32, i32),
        load: CropLoader,
        notify: bool,
    ) -> Option<Arc<worldcover_auto::AutomaticTile>> {
        self.synchronize_automatic_crops();
        let cached = self.automatic_tiles.write().ok()?.get(&id).cloned();
        if crate::engine::terrain::is_main_thread() {
            return cached;
        }
        let path = self.cache_dir.join(format!("{id}.tif"));
        if let Some(tile) = cached {
            #[cfg(test)]
            if tile.file_stamp.is_none() {
                return Some(tile);
            }
            if tile.file_stamp.is_some()
                && tile.file_stamp == worldcover_auto::file_stamp(&path)
                && tile.cache_revision == crate::engine::disk_cache::land_cover_crop_revision(&path)
            {
                return Some(tile);
            }
            let mut tiles = self.automatic_tiles.write().ok()?;
            if tiles
                .peek(&id)
                .is_some_and(|current| Arc::ptr_eq(current, &tile))
            {
                tiles.pop(&id);
                self.data_revision.fetch_add(1, Ordering::Release);
            }
        }
        self.active_decodes.fetch_add(1, Ordering::Relaxed);
        let tile = load(&path, lat, lon);
        self.active_decodes.fetch_sub(1, Ordering::Relaxed);
        let tile = Arc::new(tile?);
        self.synchronize_automatic_crops();
        if tile.cache_revision != crate::engine::disk_cache::land_cover_crop_revision(&path)
            || tile.file_stamp != worldcover_auto::file_stamp(&path)
        {
            return None;
        }
        let mut tiles = self.automatic_tiles.write().ok()?;
        if let Some(existing) = tiles.get(&id) {
            return Some(existing.clone());
        }
        tiles.put(id, tile.clone());
        if notify {
            self.data_revision.fetch_add(1, Ordering::Release);
        }
        Some(tile)
    }

    /// Returns a tile that is already decoded in memory without touching disk
    /// or starting a download. Viewport rendering must use this path so a pan
    /// or zoom cannot turn into unbounded I/O.
    pub fn loaded_tile_for_point(&self, lat: f64, lon: f64) -> Option<Arc<LandCoverTile>> {
        let (tile_id, _, _) = Self::get_nlcd_tile_id(lat, lon);
        let nlcd = self
            .tiles
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .get(&tile_id)
            .cloned()
            .filter(|tile| tile.valid_class_at(lat, lon));
        nlcd.or_else(|| self.registered_tile_at(lat, lon))
            .or_else(|| {
                self.loaded_automatic(lat, lon)
                    .map(|tile| tile.tile.clone())
                    .filter(|tile| tile.valid_class_at(lat, lon))
            })
            .or_else(|| {
                self.loaded_canada(lat, lon)
                    .map(|tile| tile.tile.clone())
                    .filter(|tile| tile.valid_class_at(lat, lon))
            })
            .or_else(|| {
                self.loaded_modis(lat, lon)
                    .map(|tile| tile.tile.clone())
                    .filter(|tile| tile.valid_class_at(lat, lon))
            })
    }

    /// Snapshot decoded tiles without I/O or touching the LRU. Worker renderers
    /// can sample the same priority order at every pixel, including NoData gaps.
    pub(crate) fn loaded_snapshot(&self) -> LoadedLandCoverSnapshot {
        self.synchronize_automatic_crops();
        let nlcd = self
            .tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|(id, tile)| Self::parse_tile_id(id).map(|key| (key, Arc::clone(tile))))
            .collect();
        let global = self
            .global_tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut snapshot = LoadedLandCoverSnapshot {
            nlcd,
            global,
            automatic: HashMap::new(),
        };
        for (_, crop) in self
            .automatic_tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            snapshot.insert_automatic(crop.tile.clone());
        }
        snapshot
    }

    /// Reload automatic crops for a detailed viewport tile, keeping broad
    /// views bounded to the decoded snapshot. No network is involved.
    pub fn overlay_snapshot(
        &self,
        bounds: RasterBounds,
        canceled: &dyn Fn() -> bool,
    ) -> Option<LoadedLandCoverSnapshot> {
        let west = (bounds.west.floor() as i32).max(-180);
        let east = (bounds.east.floor() as i32).min(179);
        let south = (bounds.south.floor() as i32).max(-60);
        let north = (bounds.north.floor() as i32).min(84);
        let degrees = (east - west + 1).max(0) * (north - south + 1).max(0);
        let mut snapshot = self.loaded_snapshot();
        if degrees > 4 {
            return Some(snapshot);
        }
        for lat in south..=north {
            for lon in west..=east {
                let cell = (lat, lon);
                snapshot.automatic.remove(&cell);
                let worldcover = worldcover_auto::valid_point(lat as f64 + 0.5, lon as f64 + 0.5);
                for (applies, id, load) in [
                    (
                        worldcover,
                        worldcover_auto::id as fn(i32, i32) -> String,
                        worldcover_auto::load as CropLoader,
                    ),
                    (
                        canada_auto::cell_point(lat, lon).is_some(),
                        canada_auto::id,
                        canada_auto::load,
                    ),
                    (
                        modis_auto::cell_point(lat, lon).is_some(),
                        modis_auto::id,
                        modis_auto::load,
                    ),
                ] {
                    if canceled() {
                        return None;
                    }
                    if !applies {
                        continue;
                    }
                    // An overlay read of an existing disk file should not
                    // invalidate every overlay image when it touches the LRU.
                    if let Some(crop) = self.load_automatic_crop(id(lat, lon), cell, load, false) {
                        snapshot.insert_automatic(crop.tile.clone());
                    }
                }
            }
        }
        Some(snapshot)
    }

    /// Pre-warms cached land-cover tiles intersecting `bounds` from disk and
    /// returns an immutable snapshot for lock-free worker sampling during a scan.
    pub(crate) fn prepare_site_scan_snapshot(
        &self,
        bounds: RasterBounds,
        cancel: &AtomicU64,
        expected: u64,
    ) -> Option<LoadedLandCoverSnapshot> {
        if cancel.load(Ordering::Relaxed) != expected
            || ![bounds.west, bounds.south, bounds.east, bounds.north]
                .iter()
                .all(|edge| edge.is_finite())
            || bounds.west > bounds.east
            || bounds.south > bounds.north
        {
            return None;
        }
        let south = (bounds.south.floor() as i32).clamp(-90, 89);
        let north = (bounds.north.floor() as i32).clamp(-90, 89);
        let west = (bounds.west.floor() as i32).clamp(-180, 179);
        let east = (bounds.east.floor() as i32).clamp(-180, 179);
        let cells = i64::from(north - south + 1) * i64::from(east - west + 1);
        if cells > 100 {
            return None;
        }
        let mut snapshot = self.loaded_snapshot();
        for lat_deg in south..=north {
            for lon_deg in west..=east {
                if cancel.load(Ordering::Relaxed) != expected {
                    return None;
                }
                let (pt_lat, pt_lon) = (lat_deg as f64 + 0.5, lon_deg as f64 + 0.5);
                if !snapshot.nlcd.contains_key(&(lat_deg, lon_deg))
                    && let Some(tile) = self.load_cached_nlcd_tile(pt_lat, pt_lon)
                {
                    snapshot.nlcd.insert((lat_deg, lon_deg), tile);
                }
                let auto_entry = snapshot.automatic.get(&(lat_deg, lon_deg));
                if auto_entry.is_none_or(|slots| slots[0].is_none())
                    && let Some(crop) = self.load_automatic(pt_lat, pt_lon)
                {
                    snapshot.insert_automatic(crop.tile.clone());
                }
                let auto_entry = snapshot.automatic.get(&(lat_deg, lon_deg));
                if auto_entry.is_none_or(|slots| slots[1].is_none())
                    && let Some(crop) = self.load_canada(pt_lat, pt_lon)
                {
                    snapshot.insert_automatic(crop.tile.clone());
                }
                let auto_entry = snapshot.automatic.get(&(lat_deg, lon_deg));
                if auto_entry.is_none_or(|slots| slots[2].is_none())
                    && let Some(crop) = self.load_modis(pt_lat, pt_lon)
                {
                    snapshot.insert_automatic(crop.tile.clone());
                }
            }
        }
        Some(snapshot)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn install_test_global_tile(&self, tile: LandCoverTile) {
        self.global_tiles.write().unwrap().push(Arc::new(tile));
    }

    /// Worker-only, disk-only warmup for coverage restoration. The global preload
    /// can still be running when a network opens; that must not hide a saved
    /// measured surface whose request polygon depends on this tile.
    pub fn load_cached_tile_for_point(&self, lat: f64, lon: f64) {
        let _ = self.load_cached_tile_for_point_arc(lat, lon);
    }

    /// Claim an Arc while warming the disk cache. The caller can retain this
    /// tile across LRU eviction without a separate, racing cache lookup.
    pub fn load_cached_tile_for_point_arc(&self, lat: f64, lon: f64) -> Option<Arc<LandCoverTile>> {
        self.load_cached_nlcd_tile(lat, lon)
            .filter(|tile| tile.valid_class_at(lat, lon))
            .or_else(|| self.registered_tile_at(lat, lon))
            .or_else(|| {
                let valid =
                    |tile: &Arc<worldcover_auto::AutomaticTile>| tile.tile.valid_class_at(lat, lon);
                self.load_automatic(lat, lon)
                    .filter(valid)
                    .or_else(|| self.load_canada(lat, lon).filter(valid))
                    .or_else(|| self.load_modis(lat, lon).filter(valid))
                    .map(|tile| tile.tile.clone())
            })
    }

    /// Counter that advances when new land-cover data becomes visible; UI uses it to know when
    /// to redraw cache-only layers.
    pub fn data_revision(&self) -> usize {
        self.synchronize_automatic_crops();
        self.decoded_revision()
    }

    /// Atomic read for a publication critical section. Compare the disk crop
    /// generation separately, including changes to files never decoded here.
    pub(crate) fn decoded_revision(&self) -> usize {
        self.data_revision.load(Ordering::Acquire)
    }

    /// UI readiness must neither wait on the decoded tiles nor trust them
    /// after a crop mutation. Queue at most one refresh and retry next frame.
    pub fn ready_data_revision(self: &Arc<Self>) -> Option<usize> {
        use crate::engine::disk_cache::{self, CacheCategory};
        if self.automatic_generation.load(Ordering::Acquire)
            == disk_cache::land_cover_crop_generation()
            && self.automatic_clear_revision.load(Ordering::Acquire)
                == disk_cache::clear_revision(CacheCategory::LandCover)
        {
            return Some(self.decoded_revision());
        }
        if let Some(claim) = CoveragePrefetchClaim::try_start(&self.crop_sync_active) {
            let manager = self.clone();
            rayon::spawn(move || {
                let _claim = claim;
                manager.synchronize_automatic_crops();
            });
        }
        None
    }

    /// WorldCover source publication generation, independent of decoded-tile
    /// arrivals/evictions. Odd means a publication is in progress or incomplete.
    pub fn worldcover_configuration_revision(&self) -> u64 {
        self.worldcover_revision.load(Ordering::Acquire)
    }

    /// Counts 1x1 degree tiles in `bounds` with no land-cover file in the cache dir. Stops counting past
    /// 64; the bool is true when that cap was hit (the count is then a lower bound of 64).
    pub fn count_area_missing_tiles(&self, bounds: RasterBounds) -> (usize, bool) {
        let (missing, capped, _) = self.inspect_landcover_area(bounds);
        (missing, capped)
    }

    pub(crate) fn nlcd_applies(lat: f64, lon: f64) -> bool {
        NlcdSource::for_point(lat, lon).is_some()
    }

    /// Whether this manager can attempt a network fetch for a land-cover tile at `(lat, lon)`.
    pub(crate) fn can_fetch_tile_for_point(&self, lat: f64, lon: f64) -> bool {
        Self::nlcd_applies(lat, lon)
            || worldcover_auto::valid_point(lat, lon)
            || canada_auto::cell_point(lat.floor() as i32, lon.floor() as i32).is_some()
            || modis_auto::cell_point(lat.floor() as i32, lon.floor() as i32).is_some()
    }

    pub fn inspect_landcover_area(&self, bounds: RasterBounds) -> (usize, bool, bool) {
        self.inspect_provider_tiles(bounds, false)
    }

    pub(crate) fn inspect_provider_tiles(
        &self,
        bounds: RasterBounds,
        decode: bool,
    ) -> (usize, bool, bool) {
        let west = bounds.west.min(bounds.east).clamp(-180.0, 180.0);
        let east = bounds.west.max(bounds.east).clamp(-180.0, 180.0);
        let south = bounds.south.min(bounds.north).clamp(-90.0, 90.0);
        let north = bounds.south.max(bounds.north).clamp(-90.0, 90.0);

        let mut missing = 0usize;
        let mut applicable = false;
        const MAX_AREA_TILES: usize = 64;

        for kx in west.floor() as i32..=east.floor() as i32 {
            for ky in south.floor() as i32..=north.floor() as i32 {
                if !crate::engine::download_tracker::current_task_active() {
                    return (missing, true, applicable);
                }
                let lat = ky as f64 + 0.5;
                let lon = kx as f64 + 0.5;
                if !self.can_fetch_tile_for_point(lat, lon) {
                    continue;
                }
                applicable = true;
                let (tile_id, _, _) = Self::get_nlcd_tile_id(lat, lon);
                let path = self.cache_dir.join(format!("{}.tif", tile_id));
                let automatic = self
                    .cache_dir
                    .join(format!("{}.tif", worldcover_auto::id(ky, kx)));
                let canada = self
                    .cache_dir
                    .join(format!("{}.tif", canada_auto::id(ky, kx)));
                let modis = self
                    .cache_dir
                    .join(format!("{}.tif", modis_auto::id(ky, kx)));
                let missing_primary = worldcover_auto::valid_point(lat, lon)
                    && !(path.is_file() && (!decode || Self::load_tile_from_disk(&path).is_some()))
                    && !(automatic.is_file()
                        && (!decode || worldcover_auto::load(&automatic, ky, kx).is_some()));
                let missing_canada = canada_auto::cell_point(ky, kx).is_some()
                    && (!canada.is_file()
                        || (decode && canada_auto::load(&canada, ky, kx).is_none()));
                let missing_modis = modis_auto::cell_point(ky, kx).is_some()
                    && (!modis.is_file() || (decode && modis_auto::load(&modis, ky, kx).is_none()));
                if missing_primary || missing_canada || missing_modis {
                    missing += 1;
                    if missing > MAX_AREA_TILES {
                        return (MAX_AREA_TILES, true, true);
                    }
                }
            }
        }
        (missing, false, applicable)
    }

    /// Downloads every uncached tile in `bounds` on a background thread, stopping when
    /// `cancel_all` fires. Returns immediately.
    pub fn prefetch_area(self: &Arc<Self>, bounds: RasterBounds) {
        let lcm = self.clone();
        let cancel_generation = crate::engine::download_tracker::cancel_all_generation();
        std::thread::spawn(move || {
            let west = bounds.west.min(bounds.east).clamp(-180.0, 180.0);
            let east = bounds.west.max(bounds.east).clamp(-180.0, 180.0);
            let south = bounds.south.min(bounds.north).clamp(-90.0, 90.0);
            let north = bounds.south.max(bounds.north).clamp(-90.0, 90.0);

            crate::engine::download_tracker::with_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::UserRequestedLandCover,
                || {
                    for kx in west.floor() as i32..=east.floor() as i32 {
                        for ky in south.floor() as i32..=north.floor() as i32 {
                            if !crate::engine::download_tracker::is_cancel_generation_current(
                                cancel_generation,
                            ) {
                                break;
                            }
                            let center_lat = ky as f64 + 0.5;
                            let center_lon = kx as f64 + 0.5;
                            if !lcm.can_fetch_tile_for_point(center_lat, center_lon) {
                                continue;
                            }
                            lcm.fetch_tile_for_point(center_lat, center_lon);
                        }
                    }
                },
            );
        });
    }

    /// Background-downloads uncached tiles within each `(lat, lon, radius_m)` disc. The
    /// longitude span widens by 1/cos(lat), with cos floored at 0.1 near the poles.
    pub fn prefetch_coverage_tiles(self: &Arc<Self>, points: &[(f64, f64, f64)]) {
        if points.is_empty()
            || crate::engine::download_tracker::control_state()
                == crate::engine::download_tracker::DownloadControlState::Offline
        {
            return;
        }
        let Some(claim) = CoveragePrefetchClaim::try_start(&self.coverage_prefetch_active) else {
            return;
        };
        let lcm = self.clone();
        let points = points.to_vec();
        let cancel_generation = crate::engine::download_tracker::cancel_all_generation();
        rayon::spawn(move || {
            let _claim = claim;
            let canceled = || {
                !crate::engine::download_tracker::is_cancel_generation_current(cancel_generation)
                    || crate::engine::download_tracker::control_state()
                        == crate::engine::download_tracker::DownloadControlState::Offline
            };
            let keys = coverage_prefetch_keys(&points, &canceled);
            crate::engine::download_tracker::with_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::AutomaticNodePrefetch,
                || {
                    for (kx, ky) in keys {
                        if canceled() {
                            break;
                        }
                        let center_lat = ky as f64 + 0.5;
                        let center_lon = kx as f64 + 0.5;
                        if !lcm.coverage_cell_ready((kx, ky)) {
                            lcm.fetch_tile_for_point(center_lat, center_lon);
                        }
                    }
                },
            );
        });
    }

    /// Full-disc land-cover dependencies, aligned with input nodes.
    /// This performs geometry only; download workers acquire the returned
    /// `(longitude_floor, latitude_floor)` cells before a node is ready.
    pub(crate) fn coverage_preparation_keys(
        discs: &[(f64, f64, f64)],
        cancel_flag: &std::sync::atomic::AtomicU64,
        version: u64,
    ) -> Vec<Vec<(i32, i32)>> {
        discs
            .iter()
            .map(|&disc| {
                crate::engine::terrain::coverage_disc_tile_keys(
                    disc,
                    1.0,
                    Some(RasterBounds {
                        west: -180.0,
                        south: -60.0,
                        east: 180.0,
                        north: 84.4564,
                    }),
                    cancel_flag,
                    version,
                )
            })
            .collect()
    }

    /// Conservative number of decoded categorical sources a degree can need.
    /// A boundary cell may retain multiple overlapping automatic crops so that
    /// missing pixels can fall through in source priority order.
    pub(crate) fn coverage_cell_cost((lon, lat): (i32, i32)) -> u64 {
        let (latitude, longitude) = (lat as f64 + 0.5, lon as f64 + 0.5);
        let count = u64::from(Self::nlcd_applies(latitude, longitude))
            + u64::from(worldcover_auto::valid_point(latitude, longitude))
            + u64::from(canada_auto::cell_point(lat, lon).is_some())
            + u64::from(modis_auto::cell_point(lat, lon).is_some());
        count.max(1)
    }

    /// Non-loading residency probe for coverage scheduling. Disk files are not
    /// RAM hits, and a single resident source does not imply that its fallback
    /// crops are resident too.
    pub(crate) fn coverage_cell_resident(&self, (lon, lat): (i32, i32)) -> bool {
        let (latitude, longitude) = (lat as f64 + 0.5, lon as f64 + 0.5);
        let (id, _, _) = Self::get_nlcd_tile_id(latitude, longitude);
        let nlcd = self
            .tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .peek(&id)
            .is_some();
        let worldcover = self.loaded_automatic(latitude, longitude).is_some();
        let canada_point = canada_auto::cell_point(lat, lon);
        let modis_point = modis_auto::cell_point(lat, lon);
        let canada = canada_point
            .and_then(|(y, x)| self.loaded_canada(y, x))
            .is_some();
        let modis = modis_point
            .and_then(|(y, x)| self.loaded_modis(y, x))
            .is_some();
        let failed = self.failed_tiles.read().unwrap_or_else(|e| e.into_inner());
        let nlcd_ready = !Self::nlcd_applies(latitude, longitude) || nlcd || failed.contains(&id);
        let worldcover_ready = !worldcover_auto::valid_point(latitude, longitude)
            || worldcover
            || failed.contains(&worldcover_auto::id(lat, lon));
        let canada_ready =
            canada_point.is_none() || canada || failed.contains(&canada_auto::id(lat, lon));
        let modis_ready =
            modis_point.is_none() || modis || failed.contains(&modis_auto::id(lat, lon));
        (nlcd || worldcover || canada || modis)
            && nlcd_ready
            && worldcover_ready
            && canada_ready
            && modis_ready
    }

    fn tile_has_gaps(&self, tile: &Arc<LandCoverTile>) -> bool {
        if let Some((owner, gaps)) = self
            .nlcd_gaps
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&tile.id)
            && owner
                .upgrade()
                .is_some_and(|owner| Arc::ptr_eq(&owner, tile))
        {
            return *gaps;
        }
        let gaps = tile
            .data
            .iter()
            .any(|value| LandCoverClass::from_value(*value) == LandCoverClass::NoData);
        self.nlcd_gaps
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tile.id.clone(), (Arc::downgrade(tile), gaps));
        gaps
    }

    pub(crate) fn coverage_cell_ready(&self, (lon, lat): (i32, i32)) -> bool {
        let (latitude, longitude) = (lat as f64 + 0.5, lon as f64 + 0.5);
        let nlcd = self.load_cached_nlcd_tile(latitude, longitude);
        if nlcd.as_ref().is_some_and(|tile| !self.tile_has_gaps(tile)) {
            return true;
        }
        let automatic = self.load_automatic(latitude, longitude);
        let canada = canada_auto::cell_point(lat, lon).map(|(y, x)| self.load_canada(y, x));
        let modis = modis_auto::cell_point(lat, lon).map(|(y, x)| self.load_modis(y, x));
        let failed = self.failed_tiles.read().unwrap_or_else(|e| e.into_inner());
        if nlcd.is_none()
            && Self::nlcd_applies(latitude, longitude)
            && !failed.contains(&Self::get_nlcd_tile_id(latitude, longitude).0)
        {
            return false;
        }
        if modis.as_ref().is_some_and(Option::is_none)
            && !failed.contains(&modis_auto::id(lat, lon))
        {
            return false;
        }
        if canada.as_ref().is_some_and(Option::is_none)
            && !failed.contains(&canada_auto::id(lat, lon))
        {
            return false;
        }
        drop(failed);
        if !worldcover_auto::valid_point(latitude, longitude)
            && (canada.is_some() || modis.is_some())
        {
            return canada.as_ref().is_some_and(Option::is_some)
                || modis.as_ref().is_some_and(Option::is_some);
        }
        if nlcd.is_some() {
            return automatic.is_some() || !worldcover_auto::valid_point(latitude, longitude);
        }
        if worldcover_auto::valid_point(latitude, longitude) {
            return automatic.is_some();
        }
        self.global_tile(latitude, longitude).is_some_and(|tile| {
            tile.min_lon <= lon as f64
                && tile.max_lon >= lon as f64 + 1.0
                && tile.min_lat <= lat as f64
                && tile.max_lat >= lat as f64 + 1.0
        })
    }

    /// Prepare land cover on a worker: valid NLCD has priority, then registered
    /// crops and automatically downloaded WorldCover. The returned tile can be
    /// a primary tile with gaps; per-sample consumers resolve fallback separately.
    /// The main thread only checks already-loaded tiles and never does I/O.
    pub fn fetch_tile_for_point(&self, lat: f64, lon: f64) -> Option<Arc<LandCoverTile>> {
        self.fetch_tile_for_point_cancellable(lat, lon, None)
    }

    fn fetch_tile_for_point_cancellable(
        &self,
        lat: f64,
        lon: f64,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Option<Arc<LandCoverTile>> {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return None;
        }
        if crate::engine::terrain::is_main_thread() {
            return self.loaded_tile_for_point(lat, lon);
        }
        // Cancellation applies to the preferred request, its retry and any fallback.
        let generation = crate::engine::download_tracker::current_download_generation();
        crate::engine::download_tracker::with_download_generation(generation, || {
            let nlcd = if Self::nlcd_applies(lat, lon) {
                self.fetch_nlcd_tile_for_point(lat, lon, cancel)
            } else {
                None
            };
            let needs_fallback = nlcd.as_ref().is_none_or(|tile| self.tile_has_gaps(tile));
            if needs_fallback
                && let Some((canada_lat, canada_lon)) =
                    canada_auto::cell_point(lat.floor() as i32, lon.floor() as i32)
            {
                self.fetch_canada_cancellable(canada_lat, canada_lon, cancel);
            }
            if needs_fallback
                && let Some((modis_lat, modis_lon)) =
                    modis_auto::cell_point(lat.floor() as i32, lon.floor() as i32)
            {
                self.fetch_modis_cancellable(modis_lat, modis_lon, cancel);
            }
            let automatic = if needs_fallback {
                self.fetch_automatic_cancellable(lat, lon, cancel)
                    .map(|tile| tile.tile.clone())
            } else {
                None
            };
            nlcd.or_else(|| self.global_tile(lat, lon))
                .or(automatic)
                .or_else(|| {
                    self.load_canada(lat, lon)
                        .map(|tile| tile.tile.clone())
                        .filter(|tile| tile.get_pixel(lat, lon) != 0)
                })
                .or_else(|| {
                    self.load_modis(lat, lon)
                        .map(|tile| tile.tile.clone())
                        .filter(|tile| tile.get_pixel(lat, lon) != 0)
                })
        })
    }

    // Profile APIs keep endpoints and cancellation state explicit because
    // they are shared by several propagation engines with different owners.
    /// Clutter heights in meters sampled at `points` evenly spaced positions along the segment.
    /// Empty if canceled (`cancel_flag` differs from `active_version`).
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the terrain sampler endpoint and generation arguments aligned across cache modes"
    )]
    pub fn generate_clutter_profile(
        &self,
        lat1: f64,
        lon1: f64,
        lat2: f64,
        lon2: f64,
        points: usize,
        config: &LandCoverConfig,
        cancel_flag: Option<&std::sync::atomic::AtomicU64>,
        active_version: u64,
    ) -> Vec<f64> {
        self.generate_class_profile(lat1, lon1, lat2, lon2, points, cancel_flag, active_version)
            .into_iter()
            .map(|class_value| config.clutter_height(class_value))
            .collect()
    }

    /// Raw class values at `points` evenly spaced positions from endpoint to endpoint, using
    /// only already-loaded tiles (no downloads). 0 means no data. Returns an empty vector for
    /// `points == 0` or when canceled. The straight lat/lon interpolation does not handle
    /// segments crossing the antimeridian; see `generate_class_profile_cached_worker`.
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the terrain sampler endpoint and generation arguments aligned across cache modes"
    )]
    pub fn generate_class_profile(
        &self,
        lat1: f64,
        lon1: f64,
        lat2: f64,
        lon2: f64,
        points: usize,
        cancel_flag: Option<&std::sync::atomic::AtomicU64>,
        active_version: u64,
    ) -> Vec<u8> {
        self.generate_class_profile_cancellable(lat1, lon1, lat2, lon2, points, &|index| {
            index.is_multiple_of(10)
                && cancel_flag.is_some_and(|flag| {
                    flag.load(std::sync::atomic::Ordering::Relaxed) != active_version
                })
        })
    }

    pub(crate) fn generate_class_profile_cancellable(
        &self,
        lat1: f64,
        lon1: f64,
        lat2: f64,
        lon2: f64,
        points: usize,
        cancel_at_sample: &dyn Fn(usize) -> bool,
    ) -> Vec<u8> {
        let mut profile = Vec::with_capacity(points);
        if points == 0 {
            return profile;
        }

        let relevant_tiles: Vec<Arc<LandCoverTile>> = {
            let tiles = self.tiles.read().unwrap_or_else(|e| e.into_inner());
            tiles
                .iter()
                .map(|(_, tile)| tile)
                .filter(|tile| {
                    let min_lat = lat1.min(lat2) - 0.01;
                    let max_lat = lat1.max(lat2) + 0.01;
                    let min_lon = lon1.min(lon2) - 0.01;
                    let max_lon = lon1.max(lon2) + 0.01;
                    tile.max_lat >= min_lat
                        && tile.min_lat <= max_lat
                        && tile.max_lon >= min_lon
                        && tile.min_lon <= max_lon
                })
                .cloned()
                .collect()
        };

        let longitude_delta = (lon2 - lon1 + 180.0).rem_euclid(360.0) - 180.0;
        for i in 0..points {
            if cancel_at_sample(i) {
                return Vec::new();
            }
            let t = i as f64 / (points.max(2) - 1) as f64;
            let lat = lat1 + (lat2 - lat1) * t;
            let lon_interp = lon1 + longitude_delta * t;
            let lon = if (-180.0..180.0).contains(&lon_interp) {
                lon_interp
            } else {
                (lon_interp + 180.0).rem_euclid(360.0) - 180.0
            };

            let mut class = 0u8;
            for tile in &relevant_tiles {
                if tile.contains(lat, lon) {
                    class = tile.get_pixel(lat, lon);
                    break;
                }
            }
            if LandCoverClass::from_value(class) == LandCoverClass::NoData {
                class = self
                    .categorical_sample(lat, lon)
                    .and_then(|s| s.mapped_class)
                    .map(|c| c as u8)
                    .unwrap_or(0);
            }
            profile.push(class);
        }

        profile
    }

    fn profile_snapshot(&self) -> LoadedLandCoverSnapshot {
        LoadedLandCoverSnapshot {
            nlcd: HashMap::new(),
            global: self
                .global_tiles
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            automatic: HashMap::new(),
        }
    }

    fn load_profile_cell(&self, snapshot: &mut LoadedLandCoverSnapshot, (y, x): (i32, i32)) {
        let (lat, lon) = (y as f64 + 0.5, x as f64 + 0.5);
        let nlcd = self.load_cached_nlcd_tile(lat, lon);
        if nlcd.as_ref().is_none_or(|tile| self.tile_has_gaps(tile)) {
            let automatic = self.load_automatic(lat, lon);
            let canada = canada_auto::cell_point(y, x)
                .and_then(|(latitude, longitude)| self.load_canada(latitude, longitude));
            let modis = modis_auto::cell_point(y, x)
                .and_then(|(latitude, longitude)| self.load_modis(latitude, longitude));
            for crop in [automatic, canada, modis].into_iter().flatten() {
                snapshot.insert_automatic(crop.tile.clone());
            }
        }
        if let Some(tile) = nlcd {
            snapshot.nlcd.insert((y, x), tile);
        }
    }

    /// Validate cached crops once per node attempt, before parallel sampling.
    /// Use the whole bounding box for straight interpolated paths. If it would
    /// exceed the queue's crop allowance, keep streaming one degree at a time.
    pub(crate) fn prepare_coverage_snapshot(
        &self,
        disc: (f64, f64, f64),
        cancel: &AtomicU64,
        version: u64,
    ) -> Option<LoadedLandCoverSnapshot> {
        let mut cells = Vec::new();
        let mut remaining = AUTOMATIC_CACHE_TILES;
        for bounds in crate::engine::terrain::coverage_disc_bounds(disc) {
            for x in bounds.west.floor() as i32..=(bounds.east.floor() as i32).min(179) {
                for y in bounds.south.floor() as i32..=(bounds.north.floor() as i32).min(89) {
                    remaining = remaining.checked_sub(Self::coverage_cell_cost((x, y)))?;
                    cells.push((y, x));
                }
            }
        }
        if cells.is_empty() {
            return None;
        }
        let mut snapshot = self.profile_snapshot();
        for cell in cells {
            if cancel.load(Ordering::Relaxed) != version {
                return None;
            }
            self.load_profile_cell(&mut snapshot, cell);
        }
        Some(snapshot)
    }

    /// Worker-only cached profile sampling for full coverage. Missing cached
    /// tiles never trigger a download.
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the terrain sampler endpoint and generation arguments aligned across cache modes"
    )]
    pub(crate) fn generate_class_profile_cached_worker(
        &self,
        lat1: f64,
        lon1: f64,
        lat2: f64,
        lon2: f64,
        points: usize,
        cancel_flag: Option<&std::sync::atomic::AtomicU64>,
        active_version: u64,
    ) -> Vec<u8> {
        self.generate_class_profile_cached_cancellable(lat1, lon1, lat2, lon2, points, &|_| {
            cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed) != active_version)
        })
    }

    /// Sample each degree while holding its tiles, independent of concurrent
    /// LRU eviction. A straight path can discard each degree after leaving it.
    pub(crate) fn generate_class_profile_cached_cancellable(
        &self,
        lat1: f64,
        lon1: f64,
        lat2: f64,
        lon2: f64,
        points: usize,
        cancel_at_sample: &dyn Fn(usize) -> bool,
    ) -> Vec<u8> {
        if crate::engine::terrain::is_main_thread() {
            return self.generate_class_profile_cancellable(
                lat1,
                lon1,
                lat2,
                lon2,
                points,
                cancel_at_sample,
            );
        }
        let longitude_delta = (lon2 - lon1 + 180.0).rem_euclid(360.0) - 180.0;
        let location = |i: usize| {
            let t = i as f64 / (points.max(2) - 1) as f64;
            let longitude = lon1 + longitude_delta * t;
            let longitude = if (-180.0..180.0).contains(&longitude) {
                longitude
            } else {
                (longitude + 180.0).rem_euclid(360.0) - 180.0
            };
            (lat1 + (lat2 - lat1) * t, longitude)
        };
        let mut cell = None;
        let mut snapshot = self.profile_snapshot();
        let mut profile = Vec::with_capacity(points);
        for i in 0..points {
            if cancel_at_sample(i) || !crate::engine::download_tracker::current_task_active() {
                return Vec::new();
            }
            let (lat, lon) = location(i);
            let key = (lat.floor() as i32, lon.floor() as i32);
            if cell != Some(key) {
                cell = Some(key);
                snapshot.nlcd.clear();
                snapshot.automatic.clear();
                self.load_profile_cell(&mut snapshot, key);
            }
            profile.push(snapshot.sample(lat, lon));
        }
        profile
    }

    /// Area-weighted NLCD histogram for a circular annulus around a site.
    ///
    /// Pixel rectangles are intersected with the circles in a local tangent
    /// plane, so boundary pixels contribute only their actual overlap. Unknown
    /// and NoData pixels remain in the requested denominator but are excluded
    /// from the class areas, which lets callers report honest coverage.
    pub fn ambient_noise_area_histogram(
        &self,
        lat: f64,
        lon: f64,
        inner_radius_m: f64,
        outer_radius_m: f64,
        cancel_flag: Option<&std::sync::atomic::AtomicU64>,
        active_version: u64,
    ) -> crate::engine::ambient_noise::LandCoverAreaHistogram {
        self.ambient_noise_area_histogram_cancellable(
            lat,
            lon,
            inner_radius_m,
            outer_radius_m,
            &|| cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed) != active_version),
        )
    }

    /// On cancellation callers must discard the partial histogram.
    pub(crate) fn ambient_noise_area_histogram_cancellable(
        &self,
        lat: f64,
        lon: f64,
        inner_radius_m: f64,
        outer_radius_m: f64,
        canceled: &dyn Fn() -> bool,
    ) -> crate::engine::ambient_noise::LandCoverAreaHistogram {
        use crate::engine::ambient_noise::LandCoverAreaHistogram;

        let inner_radius_m = inner_radius_m.max(0.0).min(outer_radius_m.max(0.0));
        let outer_radius_m = outer_radius_m.max(inner_radius_m);
        let requested_area_m2 = std::f64::consts::PI
            * (outer_radius_m * outer_radius_m - inner_radius_m * inner_radius_m);
        let mut histogram = LandCoverAreaHistogram {
            area_by_class_m2: HashMap::new(),
            requested_area_m2,
        };
        if !lat.is_finite()
            || !lon.is_finite()
            || outer_radius_m <= 0.0
            || !outer_radius_m.is_finite()
        {
            return histogram;
        }

        let meters_per_lat_degree = 111_320.0;
        let meters_per_lon_degree = meters_per_lat_degree * lat.to_radians().cos().abs().max(0.01);
        let latitude_radius = outer_radius_m / meters_per_lat_degree;
        let longitude_radius = outer_radius_m / meters_per_lon_degree;
        let south = (lat - latitude_radius).max(-90.0);
        let north = (lat + latitude_radius).min(90.0);
        let west = (lon - longitude_radius).max(-180.0);
        let east = (lon + longitude_radius).min(180.0);

        // This routine is called by propagation workers. Fetching here keeps a
        // cold cache from silently looking like zero-density land cover.
        let mut relevant_tiles = Vec::new();
        for tile_lon in west.floor() as i32..=east.floor() as i32 {
            for tile_lat in south.floor() as i32..=north.floor() as i32 {
                if canceled() {
                    return histogram;
                }
                if let Some(tile) = self.fetch_tile_for_point(
                    (tile_lat as f64 + 0.5).clamp(-89.999_999, 89.999_999),
                    (tile_lon as f64 + 0.5).clamp(-179.999_999, 179.999_999),
                ) && !relevant_tiles
                    .iter()
                    .any(|existing: &Arc<LandCoverTile>| existing.id == tile.id)
                {
                    relevant_tiles.push(tile);
                }
            }
        }

        if let Ok(global) = self.global_tiles.read() {
            for tile in global.iter().filter(|t| {
                t.max_lat >= south && t.min_lat <= north && t.max_lon >= west && t.min_lon <= east
            }) {
                if canceled() {
                    return histogram;
                }
                if !relevant_tiles.iter().any(|t| t.id == tile.id) {
                    relevant_tiles.push(tile.clone());
                }
            }
        }
        if let Ok(automatic) = self.automatic_tiles.read() {
            for (_, source) in automatic.iter() {
                if canceled() {
                    return histogram;
                }
                let tile = &source.tile;
                if tile.max_lat >= south
                    && tile.min_lat <= north
                    && tile.max_lon >= west
                    && tile.min_lon <= east
                    && !relevant_tiles.iter().any(|existing| existing.id == tile.id)
                {
                    relevant_tiles.push(tile.clone());
                }
            }
        }
        let snapshot = self.loaded_snapshot();
        let mut visited_pixels = 0usize;
        for tile in relevant_tiles {
            if canceled() {
                return histogram;
            }
            let pixel_lon = (tile.max_lon - tile.min_lon) / tile.width.max(1) as f64;
            let pixel_lat = (tile.max_lat - tile.min_lat) / tile.height.max(1) as f64;
            let col_start = (((west - tile.min_lon) / pixel_lon).floor() as i64)
                .clamp(0, tile.width.saturating_sub(1) as i64) as u32;
            let col_end = (((east - tile.min_lon) / pixel_lon).floor() as i64)
                .clamp(0, tile.width.saturating_sub(1) as i64) as u32;
            let row_start = (((tile.max_lat - north) / pixel_lat).floor() as i64)
                .clamp(0, tile.height.saturating_sub(1) as i64) as u32;
            let row_end = (((tile.max_lat - south) / pixel_lat).floor() as i64)
                .clamp(0, tile.height.saturating_sub(1) as i64) as u32;

            for row in row_start..=row_end {
                let north_edge = tile.max_lat - row as f64 * pixel_lat;
                let south_edge = north_edge - pixel_lat;
                let y0 = (south_edge - lat) * meters_per_lat_degree;
                let y1 = (north_edge - lat) * meters_per_lat_degree;
                for col in col_start..=col_end {
                    visited_pixels += 1;
                    if visited_pixels.is_multiple_of(256) && canceled() {
                        return histogram;
                    }
                    let west_edge = tile.min_lon + col as f64 * pixel_lon;
                    let sample_lat = (south_edge + north_edge) * 0.5;
                    let sample_lon = west_edge + pixel_lon * 0.5;
                    if !snapshot
                        .tile_at(sample_lat, sample_lon)
                        .is_some_and(|selected| Arc::ptr_eq(selected, &tile))
                    {
                        continue;
                    }

                    let east_edge = west_edge + pixel_lon;
                    let x0 = (west_edge - lon) * meters_per_lon_degree;
                    let x1 = (east_edge - lon) * meters_per_lon_degree;
                    let outer_area =
                        circle_rectangle_intersection_area_m2(x0, y0, x1, y1, outer_radius_m);
                    if outer_area <= 0.0 {
                        continue;
                    }
                    let inner_area =
                        circle_rectangle_intersection_area_m2(x0, y0, x1, y1, inner_radius_m);
                    let area = (outer_area - inner_area).max(0.0);
                    let index = (row * tile.width + col) as usize;
                    let class = match tile.data.get(index).copied().unwrap_or(0) {
                        32 => 31,
                        other => other,
                    };
                    if class != 0 && LandCoverClass::from_value(class) != LandCoverClass::NoData {
                        *histogram.area_by_class_m2.entry(class).or_default() += area;
                    }
                }
            }
        }
        histogram
    }
}

#[cfg(test)]
mod outside_provider_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod worldcover_tests;
