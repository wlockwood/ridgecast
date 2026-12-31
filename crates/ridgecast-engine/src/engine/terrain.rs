//! Terrain-provider selection, caching, prefetching, and elevation profiles.
//!
//! Providers share deduplicated fetch state and fall through from preferred
//! high-resolution sources to global or legacy data according to configuration.

mod areas;
mod coverage;
mod downloads;
mod prefetch;
mod profiles;
mod sampling;
mod site_finder;

use directories::ProjectDirs;
use reqwest::blocking::Client;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

thread_local! {
    static IS_MAIN_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks the calling thread as one that must never block.
///
/// This is a latency promise, not a platform requirement, and it changes what
/// the engine will do on that thread: terrain fetches become cache-only
/// (`glo30`, `legacy_hgt`, `us3dep`, `us3dep_s3` all gate
/// `allow_blocking_download` on `!is_main_thread()`), and
/// [`crate::engine::parallel`] solves links serially instead of on Rayon.
///
/// **Only the interactive application should call this, and only from its UI
/// thread.** A headless caller must leave it unset: registering a thread that
/// then goes on to do engine work silently disables every download, so terrain
/// reads as missing and results come back empty with nothing reported as an
/// error. The unregistered default — [`is_main_thread`] answering `false`
/// everywhere — is what a non-interactive caller wants.
///
/// Registration lasts for the calling thread's lifetime.
pub fn register_main_thread() {
    IS_MAIN_THREAD.set(true);
}

/// Whether the calling thread was marked by [`register_main_thread`].
pub fn is_main_thread() -> bool {
    IS_MAIN_THREAD.get()
}

pub mod blob;
mod scene;
pub use scene::{SceneElevation, SceneTerrainSampler};
pub mod fetcher;
pub mod geotiff;
mod requests;
pub(crate) use requests::profile_coordinate;
pub use requests::{GeoPoint, PixelWindow, ProfileSampling, TerrainFootprint};
mod access;
pub use access::{
    PreparedTerrain, TerrainBatchRequest, TerrainProfilePoint, TerrainSample, TerrainSampleStatus,
};
mod coarse_obstruction;
mod gedtm;
pub mod glo30;
pub mod inventory;
pub mod legacy_hgt;
mod overview;
pub mod us3dep;
pub mod us3dep_s3;

#[cfg(test)]
mod storage_tests;

use fetcher::TileFetchResult;
pub use fetcher::TileStatusKind;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize, Hash,
)]
pub enum ElevationSource {
    /// A user-supplied raster; `Fallback` is the constant used where nothing answered.
    LocalDem,
    Us3dep,
    /// Static 1/3 arc-second (~10 m) 3DEP mirror on AWS S3.
    Us3depS3,
    /// OpenGeoHub modeled, estimated bare-earth elevations (EGM2008).
    Gedtm30,
    Glo30,
    LegacyHgt,
    Fallback,
}

impl ElevationSource {
    pub fn label(&self) -> &'static str {
        match self {
            ElevationSource::LocalDem => "Local DEM",
            ElevationSource::Us3dep => "3DEP",
            ElevationSource::Us3depS3 => "3DEP-10m",
            ElevationSource::Gedtm30 => "GEDTM30",
            ElevationSource::Glo30 => "GLO-30",
            ElevationSource::LegacyHgt => "SRTM",
            ElevationSource::Fallback => "Fallback",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ElevationSample {
    pub elevation_m: f64,
    pub source: ElevationSource,
}

/// One known terrain tile and its cache/download state, for UI display.
#[derive(Debug, Clone, Copy)]
pub struct TerrainTileStatus {
    pub source: ElevationSource,
    pub bounds: RasterBounds,
    pub kind: TileStatusKind,
}

/// What a `delete_cached_tiles` batch actually accomplished.
#[derive(Debug, Clone, Default)]
pub struct TileDeletionReport {
    pub deleted_files: usize,
    pub freed_bytes: u64,
    /// One entry per file that could not be removed, naming the file and why.
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TerrainManagerConfig {
    #[serde(default)]
    pub local_dem_sources: Vec<crate::engine::local_raster::LocalRasterSource>,
    #[serde(default = "default_true")]
    pub local_dem_first: bool,
    pub enable_3dep: bool,
    /// Static 1/3 arc-second (~10 m) 3DEP mirror on AWS S3: bulk prefetch and
    /// fallback when the dynamic exportImage service fails.
    #[serde(default = "default_true")]
    pub enable_3dep_s3_mirror: bool,
    /// Ordered same-format 3DEP 10m GeoTIFF endpoints. Templates receive
    /// `{tile}`, for example `n48w123`.
    #[serde(default = "crate::engine::geodata_sources::default_us3dep_s3_mirrors")]
    pub us3dep_s3_mirrors: Vec<crate::engine::geodata_sources::MirrorEndpoint>,
    /// Opt in to the provisional global machine-learning ground estimate.
    #[serde(default)]
    pub enable_gedtm30: bool,
    /// Optional independently established alignment of GEDTM's EGM2008 heights.
    #[serde(default)]
    pub gedtm30_vertical_offset_m: f64,
    pub enable_glo30: bool,
    /// Ordered same-format GLO-30 GeoTIFF endpoints. Templates receive
    /// `{cog}` and `{cop30}` names for the matching public host schemas.
    #[serde(default = "crate::engine::geodata_sources::default_glo30_mirrors")]
    pub glo30_mirrors: Vec<crate::engine::geodata_sources::MirrorEndpoint>,
    pub enable_legacy_skadi_fallback: bool,
    /// Offer to enable a disabled terrain dataset when completed coverage has
    /// unevaluated cells. This never enables or downloads a source by itself.
    #[serde(default = "default_true")]
    pub ask_to_enable_missing_terrain: bool,
    /// Target ground resolution (meters/pixel) for dynamic 3DEP tiles. This is
    /// the only 3DEP quality knob: tile size is derived from it so every tile
    /// stays near the reliable download ceiling (see
    /// `us3dep::Us3depProvider::effective_tile_degrees`).
    pub three_dep_target_resolution_m: f64,
    pub three_dep_vertical_offset_m: f64,
    pub glo30_vertical_offset_m: f64,
    pub assume_missing_glo30_tiles_are_ocean: bool,
    pub fallback_elevation_m: f64,
    pub request_timeout_seconds: u64,
    /// Simultaneous HTTP downloads allowed per elevation source.
    #[serde(default = "default_max_concurrent_downloads")]
    pub max_concurrent_downloads: usize,
    /// In-memory decoded-tile budget per elevation source, in MB.
    #[serde(default = "default_tile_cache_budget_mb")]
    pub tile_cache_budget_mb: usize,
    /// None migrates historical default budgets to automatic sizing while
    /// retaining customized legacy budgets as manual settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tile_cache_auto: Option<bool>,
    /// Persistent offline mode. Existing downloads wait and future downloads
    /// are refused until this is disabled.
    #[serde(default)]
    pub downloads_offline: bool,
}

// The public getter deliberately returns independent, editable owned settings.
fn clone_owned_config(config: &TerrainManagerConfig) -> TerrainManagerConfig {
    let cloned = config.clone();
    #[cfg(test)]
    config_snapshot_tests::record_owned_clone(config, &cloned);
    cloned
}

#[cfg(test)]
mod config_snapshot_tests;

#[cfg(test)]
mod terrain_prompt_config_tests {
    use super::*;

    #[test]
    fn older_terrain_settings_enable_missing_dataset_prompts() {
        let mut old = serde_json::to_value(TerrainManagerConfig::default()).unwrap();
        old.as_object_mut()
            .unwrap()
            .remove("ask_to_enable_missing_terrain");
        let restored: TerrainManagerConfig = serde_json::from_value(old).unwrap();
        let saved = serde_json::to_value(restored).unwrap();
        assert_eq!(
            saved.get("ask_to_enable_missing_terrain"),
            Some(&serde_json::json!(true))
        );
    }

    #[test]
    fn dont_ask_again_survives_saving_and_reloading_terrain_settings() {
        let mut settings = serde_json::to_value(TerrainManagerConfig::default()).unwrap();
        settings["ask_to_enable_missing_terrain"] = serde_json::json!(false);
        let restored: TerrainManagerConfig = serde_json::from_value(settings).unwrap();
        let saved = serde_json::to_value(restored).unwrap();
        assert_eq!(
            saved.get("ask_to_enable_missing_terrain"),
            Some(&serde_json::json!(false))
        );
    }
}

fn default_true() -> bool {
    true
}

fn default_max_concurrent_downloads() -> usize {
    4
}

/// Per-source decoded-tile budget. The 1° bulk 3DEP tiles are ~467 MB each
/// (10812² f32), so anything under a few GB cannot hold the handful of tiles a
/// wide coverage disc spans, and idle tiles get dropped only to be decoded
/// again on the next pan back.
fn default_tile_cache_budget_mb() -> usize {
    4096
}

/// Ceiling offered by the settings slider, per source. Deliberately generous:
/// the budget is a cap on retention, not an upfront allocation, so on a large
/// machine there is no reason to make the user hand-edit the config file.
pub const MAX_TILE_CACHE_BUDGET_MB: usize = 32 * 1024;

impl TerrainManagerConfig {
    pub fn automatic_tile_cache(&self) -> bool {
        self.tile_cache_auto
            .unwrap_or(matches!(self.tile_cache_budget_mb, 2048 | 4096))
    }

    fn manual_cache_bytes(&self) -> usize {
        self.tile_cache_budget_mb
            .max(64)
            .saturating_mul(1024 * 1024)
    }
}

impl Default for TerrainManagerConfig {
    fn default() -> Self {
        Self {
            local_dem_sources: Vec::new(),
            local_dem_first: true,
            // The static 10m S3 mirror is the default source: fast, reliable
            // bulk coverage. The dynamic 3m exportImage service is opt-in for
            // users who want maximum detail. (This is only the first-run
            // default; the app persists and restores the user's choice.)
            enable_3dep: false,
            enable_3dep_s3_mirror: true,
            us3dep_s3_mirrors: crate::engine::geodata_sources::default_us3dep_s3_mirrors(),
            enable_gedtm30: false,
            gedtm30_vertical_offset_m: 0.0,
            enable_glo30: true,
            glo30_mirrors: crate::engine::geodata_sources::default_glo30_mirrors(),
            enable_legacy_skadi_fallback: false,
            ask_to_enable_missing_terrain: true,
            three_dep_target_resolution_m: 3.0,
            three_dep_vertical_offset_m: 0.0,
            glo30_vertical_offset_m: 0.0,
            assume_missing_glo30_tiles_are_ocean: true,
            fallback_elevation_m: 100.0,
            request_timeout_seconds: 120,
            max_concurrent_downloads: default_max_concurrent_downloads(),
            tile_cache_budget_mb: default_tile_cache_budget_mb(),
            tile_cache_auto: None,
            downloads_offline: false,
        }
    }
}

/// Geographic extent in degrees (WGS84), the outer edges of a raster's pixels.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RasterBounds {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
}

#[derive(Debug, Clone)]
pub struct TerrainResolutionRequirement {
    pub resolution_m: f64,
    pub count: usize,
}

#[derive(Debug, Clone, Default)]
pub struct TerrainRequestEstimate {
    pub requirements: Vec<TerrainResolutionRequirement>,
    pub capped: bool,
}

impl TerrainRequestEstimate {
    pub fn total_tiles(&self) -> usize {
        self.requirements
            .iter()
            .map(|requirement| requirement.count)
            .sum()
    }

    /// User-facing sentence summarizing the tiles still needed; says everything is
    /// cached when no requirement has a nonzero count.
    pub fn site_finder_message(&self) -> String {
        let mut parts = self
            .requirements
            .iter()
            .filter(|requirement| requirement.count > 0)
            .map(|requirement| {
                let resolution = if requirement.resolution_m.fract().abs() < 0.05 {
                    format!("{:.0}m", requirement.resolution_m)
                } else {
                    format!("{:.1}m", requirement.resolution_m)
                };
                format!(
                    "{} more {} tile{}",
                    requirement.count,
                    resolution,
                    if requirement.count == 1 { "" } else { "s" }
                )
            })
            .collect::<Vec<_>>();
        let detail = match parts.len() {
            0 => return "Site Finder has all required terrain tiles cached.".to_string(),
            1 => parts.remove(0),
            _ => {
                let last = parts.pop().unwrap();
                format!("{} and {}", parts.join(", "), last)
            }
        };
        format!(
            "Site Finder will need to request {detail} to complete.{}",
            if self.capped {
                " This is a capped estimate; additional tiles may be requested during the scan."
            } else {
                ""
            }
        )
    }
}

impl RasterBounds {
    pub fn contains(&self, lat: f64, lon: f64) -> bool {
        lat >= self.south && lat <= self.north && lon >= self.west && lon <= self.east
    }

    pub fn width_degrees(&self) -> f64 {
        self.east - self.west
    }

    pub fn height_degrees(&self) -> f64 {
        self.north - self.south
    }

    pub fn contains_bounds(&self, other: Self) -> bool {
        self.west <= other.west
            && self.east >= other.east
            && self.south <= other.south
            && self.north >= other.north
    }

    pub fn intersects_bounds(&self, other: Self) -> bool {
        self.west <= other.east
            && self.east >= other.west
            && self.south <= other.north
            && self.north >= other.south
    }
}

/// Explicit dense pixels or shared, independently cached TIFF blocks.
#[derive(Debug, Clone)]
pub enum TerrainStorage {
    Dense(Vec<f32>),
    Tiled(Arc<geotiff::TiledRaster>),
}

/// Elevation raster with pixel-area registration and NaN for real NoData.
#[derive(Debug, Clone)]
pub struct TerrainTile {
    pub bounds: RasterBounds,
    pub width: usize,
    pub height: usize,
    pub storage: TerrainStorage,
}

/// Failure to obtain requested terrain; real NoData is an `Ok(None)` sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerrainReadError {
    InvalidRequest(String),
    Pending,
    Canceled,
    Io(String),
    LimitExceeded(String),
    UnsupportedThread,
}

impl std::fmt::Display for TerrainReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest(s) | Self::Io(s) | Self::LimitExceeded(s) => f.write_str(s),
            Self::Pending => f.write_str("terrain is still loading"),
            Self::Canceled => f.write_str("terrain request canceled"),
            Self::UnsupportedThread => f.write_str("terrain preparation requires a worker thread"),
        }
    }
}
impl std::error::Error for TerrainReadError {}

impl TerrainTile {
    pub fn from_dense(bounds: RasterBounds, width: usize, height: usize, data: Vec<f32>) -> Self {
        Self {
            bounds,
            width,
            height,
            storage: TerrainStorage::Dense(data),
        }
    }

    /// Borrow dense pixels without causing I/O or materializing tiled storage.
    pub fn dense_pixels(&self) -> Option<&[f32]> {
        match &self.storage {
            TerrainStorage::Dense(data) => Some(data),
            TerrainStorage::Tiled(_) => None,
        }
    }

    pub(super) fn attach_store_accounting(
        &self,
        entry_bytes: std::sync::Weak<std::sync::Mutex<usize>>,
        store_total_bytes: std::sync::Weak<std::sync::atomic::AtomicUsize>,
        memory: std::sync::Weak<crate::engine::decoded_memory::Budget>,
        tile_ptr: usize,
        reclaim: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        if let TerrainStorage::Tiled(raster) = &self.storage {
            raster.attach_store_accounting(
                entry_bytes,
                store_total_bytes,
                memory,
                tile_ptr,
                reclaim,
            );
        }
    }

    pub(super) fn tiled_raster_ptr(&self) -> Option<usize> {
        match &self.storage {
            TerrainStorage::Tiled(raster) => Some(Arc::as_ptr(raster) as usize),
            TerrainStorage::Dense(_) => None,
        }
    }

    /// Bilinear elevation. Legacy callers treat a pending/error sample as unavailable;
    /// request APIs use `sample_result` to preserve those explicit states.
    pub fn sample(&self, lat: f64, lon: f64) -> Option<f64> {
        self.sample_result(lat, lon).ok().flatten()
    }

    pub fn sample_result(&self, lat: f64, lon: f64) -> Result<Option<f64>, TerrainReadError> {
        self.sample_with_profile_block(lat, lon, None)
    }

    fn sample_with_profile_block(
        &self,
        lat: f64,
        lon: f64,
        block: Option<&mut geotiff::ProfileBlock>,
    ) -> Result<Option<f64>, TerrainReadError> {
        self.sample_with(lat, lon, |raster, x, y, fractions| {
            raster.sample_profile_pixels(x, y, fractions, block)
        })
    }

    fn sample_with_prepared_blocks(
        &self,
        lat: f64,
        lon: f64,
        blocks: &geotiff::PreparedBlocks,
    ) -> Result<Option<f64>, TerrainReadError> {
        self.sample_with(lat, lon, |raster, x, y, fractions| {
            raster.sample_prepared_pixels(x, y, fractions, blocks)
        })
    }

    fn sample_with(
        &self,
        lat: f64,
        lon: f64,
        sample_tiled: impl FnOnce(
            &Arc<geotiff::TiledRaster>,
            [usize; 2],
            [usize; 2],
            [f64; 2],
        ) -> Result<Option<f64>, TerrainReadError>,
    ) -> Result<Option<f64>, TerrainReadError> {
        if !lat.is_finite()
            || !lon.is_finite()
            || !(-90.0..=90.0).contains(&lat)
            || !(-180.0..=180.0).contains(&lon)
        {
            return Err(TerrainReadError::InvalidRequest(
                "invalid terrain coordinates".into(),
            ));
        }
        if !self.bounds.contains(lat, lon) || self.width == 0 || self.height == 0 {
            return Ok(None);
        }
        if self.bounds.width_degrees() <= 0.0 || self.bounds.height_degrees() <= 0.0 {
            return Err(TerrainReadError::InvalidRequest(
                "invalid raster bounds".into(),
            ));
        }
        let x = (((lon - self.bounds.west) / self.bounds.width_degrees()) * self.width as f64
            - 0.5)
            .clamp(0.0, (self.width - 1) as f64);
        let y = (((self.bounds.north - lat) / self.bounds.height_degrees()) * self.height as f64
            - 0.5)
            .clamp(0.0, (self.height - 1) as f64);
        let x0 = x.floor() as usize;
        let y0 = y.floor() as usize;
        let x1 = (x0 + 1).min(self.width - 1);
        let y1 = (y0 + 1).min(self.height - 1);
        let xf = x - x0 as f64;
        let yf = y - y0 as f64;
        match &self.storage {
            TerrainStorage::Tiled(raster) => sample_tiled(raster, [x0, x1], [y0, y1], [xf, yf]),
            TerrainStorage::Dense(data) => {
                if self.width.checked_mul(self.height) != Some(data.len()) {
                    return Err(TerrainReadError::InvalidRequest(
                        "raster pixel count mismatch".into(),
                    ));
                }
                let mut sum = 0.0;
                let mut weight = 0.0;
                for (sx, sy, w) in [
                    (x0, y0, (1.0 - xf) * (1.0 - yf)),
                    (x1, y0, xf * (1.0 - yf)),
                    (x0, y1, (1.0 - xf) * yf),
                    (x1, y1, xf * yf),
                ] {
                    let z = data[sy * self.width + sx] as f64;
                    if z.is_finite() {
                        sum += z * w;
                        weight += w;
                    }
                }
                Ok(if weight > 0.0 {
                    Some(sum / weight)
                } else {
                    None
                })
            }
        }
    }

    pub fn has_any_valid_data(&self) -> bool {
        match &self.storage {
            TerrainStorage::Dense(data) => data.iter().any(|v| v.is_finite()),
            TerrainStorage::Tiled(raster) => raster.has_any_valid_data(),
        }
    }

    /// Exact minimum pixel elevation if this is a complete dense tile with no NoData pixels.
    pub(crate) fn complete_min_elevation(&self) -> Option<f64> {
        let TerrainStorage::Dense(data) = &self.storage else {
            return None;
        };
        if self.width == 0
            || self.height == 0
            || self.width.checked_mul(self.height) != Some(data.len())
        {
            return None;
        }
        let mut min_z = f32::INFINITY;
        for &v in data {
            if !v.is_finite() {
                return None;
            }
            min_z = min_z.min(v);
        }
        min_z.is_finite().then_some(f64::from(min_z))
    }

    /// Exact minimum pixel elevation across the bilinear support of `bounds` if this is a
    /// dense tile covering `bounds` with no NoData pixels in that region.
    #[cfg(test)]
    pub(crate) fn complete_min_elevation_in_bounds(&self, bounds: RasterBounds) -> Option<f64> {
        let TerrainStorage::Dense(data) = &self.storage else {
            return None;
        };
        if !self.bounds.contains_bounds(bounds)
            || self.width == 0
            || self.height == 0
            || self.width.checked_mul(self.height) != Some(data.len())
        {
            return None;
        }
        let w_deg = self.bounds.width_degrees();
        let h_deg = self.bounds.height_degrees();
        if !(w_deg > 0.0 && h_deg > 0.0 && w_deg.is_finite() && h_deg.is_finite()) {
            return None;
        }
        let max_x = self.width - 1;
        let max_y = self.height - 1;
        let x0_f = ((bounds.west - self.bounds.west) / w_deg) * self.width as f64 - 0.5;
        let x1_f = ((bounds.east - self.bounds.west) / w_deg) * self.width as f64 - 0.5;
        let y0_f = ((self.bounds.north - bounds.north) / h_deg) * self.height as f64 - 0.5;
        let y1_f = ((self.bounds.north - bounds.south) / h_deg) * self.height as f64 - 0.5;
        let x0 = (x0_f.floor().max(0.0) as usize)
            .saturating_sub(1)
            .min(max_x);
        let x1 = ((x1_f.ceil().max(0.0) as usize) + 1).min(max_x);
        let y0 = (y0_f.floor().max(0.0) as usize)
            .saturating_sub(1)
            .min(max_y);
        let y1 = ((y1_f.ceil().max(0.0) as usize) + 1).min(max_y);
        let mut min_z = f32::INFINITY;
        for y in y0..=y1 {
            let row = &data[y * self.width..(y + 1) * self.width];
            for &v in &row[x0..=x1] {
                if !v.is_finite() {
                    return None;
                }
                min_z = min_z.min(v);
            }
        }
        min_z.is_finite().then_some(f64::from(min_z))
    }

    pub fn mem_bytes(&self) -> usize {
        match &self.storage {
            TerrainStorage::Dense(data) => data.capacity() * std::mem::size_of::<f32>(),
            TerrainStorage::Tiled(raster) => raster.memory_bytes(),
        }
    }

    /// Worker-only explicit materialization for consumers that require a dense image.
    pub fn read_pixels(&self) -> Result<Vec<f32>, TerrainReadError> {
        if is_main_thread() {
            return Err(TerrainReadError::UnsupportedThread);
        }
        match &self.storage {
            TerrainStorage::Dense(data) => Ok(data.clone()),
            TerrainStorage::Tiled(raster) => raster.materialize_pixels(),
        }
    }

    #[cfg(test)]
    pub(crate) fn materialize_pixels(&self) -> Vec<f32> {
        self.read_pixels().expect("fixture raster must decode")
    }
}

/// Bookkeeping for the background coverage-area prefetcher.
struct PrefetchState {
    active: std::sync::atomic::AtomicBool,
    done: std::sync::atomic::AtomicUsize,
    total: std::sync::atomic::AtomicUsize,
    /// (signature of the last accepted request, when it was accepted).
    last_run: std::sync::Mutex<(u64, Option<std::time::Instant>)>,
}

impl PrefetchState {
    fn new() -> Self {
        Self {
            active: std::sync::atomic::AtomicBool::new(false),
            done: std::sync::atomic::AtomicUsize::new(0),
            total: std::sync::atomic::AtomicUsize::new(0),
            last_run: std::sync::Mutex::new((0, None)),
        }
    }
}

struct TerrainManagerInner {
    local: crate::engine::local_raster::LocalRasterStore,
    cache_dir: PathBuf,
    config: RwLock<Arc<TerrainManagerConfig>>,
    configuration_revision: AtomicU64,
    scene_deletion_revision: AtomicU64,
    configuration_update: std::sync::Mutex<()>,
    us3dep: us3dep::Us3depProvider,
    us3dep_s3: us3dep_s3::Us3depS3Provider,
    gedtm30: gedtm::GedtmProvider,
    glo30: glo30::Glo30Provider,
    legacy_hgt: legacy_hgt::LegacyHgtProvider,
    prefetch: PrefetchState,
}

#[derive(Clone)]
pub struct TerrainManager {
    inner: Arc<TerrainManagerInner>,
}

/// Per-render configuration and local DEM capture. Local pixels are sampled without
/// reacquiring shared configuration/raster locks; provider fallbacks stay cache-only.
pub struct CachedTerrainSampler<'a> {
    manager: &'a TerrainManager,
    config: Arc<TerrainManagerConfig>,
    local: Vec<(Arc<crate::engine::local_raster::LocalRaster>, f64)>,
    /// Present when screen pixels are coarse enough that the ~100 m overview of each 10 m
    /// tile suffices, so the full-resolution tile is never decoded for this render.
    overview: Option<OverviewCursor>,
}

/// The overview of the 1° tile this sampler last read, so the many nearby samples of one
/// render cost one lookup rather than one each.
#[derive(Default)]
struct OverviewCursor {
    last: std::cell::RefCell<Option<((i32, i32), overview::OverviewLookup)>>,
}

/// Source pixels at least this many metres across are drawn from overviews, which have
/// ~100 m cells: from there on the 10 m detail would be averaged away on screen anyway.
const OVERVIEW_MIN_PIXEL_METRES: f64 = 50.0;

impl CachedTerrainSampler<'_> {
    pub fn elevation(&self, lat: f64, lon: f64) -> f64 {
        self.manager
            .get_elevation_cached_with(lat, lon, &self.config, self.overview.as_ref(), || {
                self.local.iter().find_map(|(raster, offset)| {
                    raster
                        .elevation(lat, lon)
                        .map(|z| z - raster.source.vertical_offset_m + offset)
                })
            })
            .elevation_m
    }
}

// Each source needs its own block. Where the preferred raster has holes,
// consecutive samples can visit the same two blocks in alternation.
struct ProfileTile {
    key: (i32, i32),
    tile: Arc<TerrainTile>,
    block: geotiff::ProfileBlock,
}

/// Retain at most one tile and block per provider for one profile. Nearby
/// samples reuse those leases without sharing cache locks.
pub(crate) struct CachedWorkerTerrainSampler<'a> {
    terrain: &'a TerrainManager,
    configuration_revision: u64,
    config: Arc<TerrainManagerConfig>,
    us3dep: Option<ProfileTile>,
    us3dep_s3: Option<ProfileTile>,
    gedtm30: Option<ProfileTile>,
    glo30: Option<ProfileTile>,
}

impl CachedWorkerTerrainSampler<'_> {
    fn sample_tile(
        slot: &mut Option<ProfileTile>,
        key: (i32, i32),
        [lat, lon]: [f64; 2],
        load: impl FnOnce((i32, i32)) -> Option<Arc<TerrainTile>>,
    ) -> Option<f64> {
        if slot.as_ref().is_none_or(|loaded| loaded.key != key) {
            // Allow eviction before loading another tile. A miss stays
            // retryable in case a preferred source arrives mid-profile.
            *slot = None;
            *slot = load(key).map(|tile| ProfileTile {
                key,
                tile,
                block: geotiff::ProfileBlock::default(),
            });
        }
        let loaded = slot.as_mut()?;
        loaded
            .tile
            .sample_with_profile_block(lat, lon, Some(&mut loaded.block))
            .ok()
            .flatten()
    }

    pub(crate) fn sample(&mut self, lat: f64, lon: f64) -> ElevationSample {
        self.sample_traced(lat, lon, |_| {})
    }

    /// Report failed attempts from the same cascade used for the sample.
    pub(crate) fn sample_traced(
        &mut self,
        lat: f64,
        lon: f64,
        mut miss: impl FnMut(ElevationSource),
    ) -> ElevationSample {
        let terrain = self.terrain;
        let revision = terrain.configuration_revision();
        if revision != self.configuration_revision || !revision.is_multiple_of(2) {
            *self = terrain.cached_worker_sampler();
        }
        let config = &self.config;
        let sample = |elevation_m, source| ElevationSample {
            elevation_m,
            source,
        };
        if config.local_dem_first {
            if let Some(z) = terrain.local_elevation(lat, lon, config) {
                return sample(z, ElevationSource::LocalDem);
            }
            miss(ElevationSource::LocalDem);
        }
        let in_3dep = us3dep::Us3depProvider::is_probably_3dep_coverage(lat, lon);
        let degree_key = (lon.floor() as i32, lat.floor() as i32);
        if config.enable_3dep && in_3dep {
            if let Some(z) = Self::sample_tile(
                &mut self.us3dep,
                terrain.inner.us3dep.three_dep_key(lat, lon, config),
                [lat, lon],
                |key| {
                    terrain
                        .inner
                        .us3dep
                        .load_tile_cached_worker_snapshot(key, config)
                },
            ) {
                return sample(
                    z + config.three_dep_vertical_offset_m,
                    ElevationSource::Us3dep,
                );
            }
            miss(ElevationSource::Us3dep);
        }
        if config.enable_3dep_s3_mirror && in_3dep {
            if let Some(z) = Self::sample_tile(&mut self.us3dep_s3, degree_key, [lat, lon], |key| {
                terrain.inner.us3dep_s3.load_tile_cached_worker(key)
            }) {
                return sample(
                    z + config.three_dep_vertical_offset_m,
                    ElevationSource::Us3depS3,
                );
            }
            miss(ElevationSource::Us3depS3);
        }
        if config.enable_gedtm30 {
            if let Some(z) = Self::sample_tile(&mut self.gedtm30, degree_key, [lat, lon], |key| {
                terrain.inner.gedtm30.load_tile_cached_worker(key)
            }) {
                return sample(
                    z + config.gedtm30_vertical_offset_m,
                    ElevationSource::Gedtm30,
                );
            }
            miss(ElevationSource::Gedtm30);
        }
        if config.enable_glo30 {
            if let Some(z) = Self::sample_tile(&mut self.glo30, degree_key, [lat, lon], |key| {
                terrain.inner.glo30.load_tile_cached_worker(key)
            })
            .or_else(|| {
                // The map getter also honors confirmed ocean tiles.
                config
                    .assume_missing_glo30_tiles_are_ocean
                    .then(|| terrain.inner.glo30.get_elevation_cached(lat, lon, config))
                    .flatten()
            }) {
                return sample(z + config.glo30_vertical_offset_m, ElevationSource::Glo30);
            }
            miss(ElevationSource::Glo30);
        }
        if config.enable_legacy_skadi_fallback {
            if let Some(z) = terrain
                .inner
                .legacy_hgt
                .get_elevation_cached_worker(lat, lon)
            {
                return sample(z, ElevationSource::LegacyHgt);
            }
            miss(ElevationSource::LegacyHgt);
        }
        if let Some(z) = terrain.local_elevation(lat, lon, config) {
            return sample(z, ElevationSource::LocalDem);
        }
        sample(config.fallback_elevation_m, ElevationSource::Fallback)
    }
}

/// One nominal preferred-source tile. Equal keys share preparation across nodes;
/// any necessary fallback acquisition remains on the worker preparing this tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct CoverageTerrainJob {
    source: ElevationSource,
    key: (i32, i32),
    /// Dynamic keys depend on resolution. A settings change invalidates the job.
    resolution_bits: u64,
}

impl CoverageTerrainJob {
    pub(crate) fn cache_pool(self) -> usize {
        match self.source {
            ElevationSource::Us3dep => 0,
            ElevationSource::Us3depS3 => 1,
            ElevationSource::Gedtm30 => 2,
            ElevationSource::Glo30 => 2,
            ElevationSource::LegacyHgt => 3,
            _ => 0,
        }
    }

    pub(crate) fn decoded_bytes(self) -> u64 {
        match self.source {
            ElevationSource::Us3dep => us3dep::nominal_tile_decoded_bytes() as u64,
            ElevationSource::Us3depS3 => us3dep_s3::NOMINAL_TILE_DECODED_BYTES as u64,
            ElevationSource::Gedtm30 => 4000 * 4000 * 4,
            ElevationSource::Glo30 => glo30::NOMINAL_TILE_DECODED_BYTES as u64,
            ElevationSource::LegacyHgt => 3601 * 3601 * 2,
            _ => 0,
        }
    }

    fn new(source: ElevationSource, key: (i32, i32), config: &TerrainManagerConfig) -> Self {
        Self {
            source,
            key,
            resolution_bits: if source == ElevationSource::Us3dep {
                config.three_dep_target_resolution_m.to_bits()
            } else {
                0
            },
        }
    }
}

enum CoverageCachedTile {
    Ready(Arc<TerrainTile>),
    NoData,
    NeedsPreparation,
}

/// Cap on how many missing tiles one prefetch pass will download.
const MAX_PREFETCH_TILES_PER_RUN: usize = 512;
/// Cap on a single explicit "download visible area" request. Large enough for
/// a metro-scale area at full detail; beyond this the user is asked to zoom in
/// and grab it in parts rather than queue a runaway number of downloads.
const MAX_AREA_TILES: usize = 4096;
/// Worker threads draining the prefetch queue. HTTP concurrency is further
/// capped by each provider's download semaphore.
const PREFETCH_WORKERS: usize = 3;
/// Minimum time between accepted prefetch passes.
const PREFETCH_MIN_INTERVAL: Duration = Duration::from_secs(5);

/// Tile keys a coverage request touches, split by source.
struct CoverageTileKeys {
    bulk: std::collections::HashSet<(i32, i32)>,
    dep: std::collections::HashSet<(i32, i32)>,
    gedtm: std::collections::HashSet<(i32, i32)>,
    glo: std::collections::HashSet<(i32, i32)>,
}

/// Pre-flight check for a coverage run: how much decoded terrain it needs
/// resident at once versus how much the cache is allowed to hold.
#[derive(Clone, Copy, Debug)]
pub struct CoverageCacheEstimate {
    pub required_bytes: usize,
    pub budget_bytes: usize,
    /// Largest uniform per-node radius (m) that would fit the budget. `None`
    /// when the request already fits, or when even one tile cannot.
    pub fitted_radius_m: Option<f64>,
}

impl CoverageCacheEstimate {
    pub fn exceeds_budget(&self) -> bool {
        self.required_bytes > self.budget_bytes
    }

    pub fn required_gb(&self) -> f64 {
        self.required_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
    }

    pub fn budget_gb(&self) -> f64 {
        self.budget_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PrefetchJob {
    /// One ~400 MB 1° S3 mirror tile — covers as much ground as ~400
    /// exportImage tiles, so these go first.
    Bulk10m((i32, i32)),
    ThreeDep((i32, i32)),
    Gedtm30((i32, i32)),
    Glo30((i32, i32)),
    /// `(lat_floor, lon_floor)`: the reverse of every other variant's `(lon, lat)`,
    /// because `LegacyHgtProvider` keys its tiles that way.
    LegacyHgt((i32, i32)),
}

/// Terrain tiles decoded from the disk cache by every store in this process,
/// and the milliseconds that took. Read by the performance log.
pub(crate) fn fetcher_disk_decode_totals() -> (u64, u64) {
    fetcher::disk_decode_totals()
}

impl TerrainManager {
    pub fn new(cache_dir_override: Option<PathBuf>) -> Self {
        Self::with_config(cache_dir_override, TerrainManagerConfig::default())
    }

    pub fn with_config(cache_dir_override: Option<PathBuf>, config: TerrainManagerConfig) -> Self {
        Self::with_config_activation(cache_dir_override, config, true)
    }

    /// Build a replacement manager without changing process-wide download state
    /// until the UI accepts the prepared cache directory.
    pub fn with_config_prepared(
        cache_dir_override: Option<PathBuf>,
        config: TerrainManagerConfig,
    ) -> Self {
        Self::with_config_activation(cache_dir_override, config, false)
    }

    /// Prepares providers for the target root and preserves validated local raster payloads.
    pub fn prepare_cache_replacement(
        &self,
        cache_dir: PathBuf,
        config: TerrainManagerConfig,
    ) -> Result<Self, String> {
        let local = self.inner.local.fork();
        let missing = config
            .local_dem_sources
            .iter()
            .any(|source| source.enabled && local.snapshot(source).is_none());
        let mut fresh = Self::with_config_prepared(Some(cache_dir), config);
        Arc::get_mut(&mut fresh.inner)
            .expect("fresh terrain manager")
            .local = local;
        if missing {
            let errors = fresh.restore_local_sources(&Default::default());
            if !errors.is_empty() {
                return Err(errors.join("\n"));
            }
        }
        Ok(fresh)
    }

    fn with_config_activation(
        cache_dir_override: Option<PathBuf>,
        config: TerrainManagerConfig,
        activate_runtime: bool,
    ) -> Self {
        if activate_runtime {
            crate::engine::download_tracker::set_offline(config.downloads_offline);
        }
        let cache_dir = cache_dir_override.unwrap_or_else(|| {
            let proj_dirs = ProjectDirs::from("com", "ridgecast", "ridgecast")
                .map(|directories| directories.cache_dir().to_path_buf())
                .unwrap_or_else(|| std::env::temp_dir().join("ridgecast"));
            proj_dirs.join("terrain")
        });

        std::fs::create_dir_all(&cache_dir).unwrap_or_default();

        let client = Client::builder()
            .timeout(Duration::from_secs(config.request_timeout_seconds))
            .user_agent("ridgecast-terrain/1.0")
            .build()
            .inspect_err(|e| {
                eprintln!(
                    "Could not initialize terrain downloads. Cached data remains available. {e}"
                )
            })
            .ok();

        let limits = fetcher::FetchLimits {
            max_concurrent_downloads: config.max_concurrent_downloads.max(1),
            cache_budget_bytes: config.manual_cache_bytes(),
            automatic_cache: config.automatic_tile_cache(),
        };
        // The decoded-surface cache is a process-wide static, so a session that
        // never opens the settings window would otherwise run on its build-time
        // default instead of the configured budget.
        if activate_runtime {
            crate::engine::itm_dsm::set_decoded_cache_limit(limits.cache_budget_bytes as u64);
            crate::engine::itm_dsm::set_decoded_cache_automatic(limits.automatic_cache);
        }
        let us3dep = us3dep::Us3depProvider::new(cache_dir.clone(), client.clone(), limits);
        // Builds its own HTTP client: ~400 MB bulk files need a much longer
        // request timeout than the small dynamic tiles.
        let us3dep_s3 = us3dep_s3::Us3depS3Provider::new(
            cache_dir.clone(),
            limits,
            config.us3dep_s3_mirrors.clone(),
        );
        let glo30 = glo30::Glo30Provider::new(
            cache_dir.clone(),
            client.clone(),
            limits,
            config.glo30_mirrors.clone(),
        );
        let gedtm30 = gedtm::GedtmProvider::new(cache_dir.clone(), limits);
        let legacy_hgt = legacy_hgt::LegacyHgtProvider::new(cache_dir.clone(), client, limits);

        Self {
            inner: Arc::new(TerrainManagerInner {
                local: crate::engine::local_raster::LocalRasterStore::default(),
                cache_dir,
                config: RwLock::new(Arc::new(config)),
                configuration_revision: AtomicU64::new(0),
                scene_deletion_revision: AtomicU64::new(0),
                configuration_update: std::sync::Mutex::new(()),
                us3dep,
                us3dep_s3,
                gedtm30,
                glo30,
                legacy_hgt,
                prefetch: PrefetchState::new(),
            }),
        }
    }

    /// Exercised by the us3dep integration test; the app itself reaches the
    /// cache through `cached_tiles`.
    pub fn cache_dir(&self) -> &Path {
        &self.inner.cache_dir
    }

    pub fn config(&self) -> TerrainManagerConfig {
        clone_owned_config(&self.config_snapshot())
    }
    /// Cheap immutable capture; the read guard is gone before any provider,
    /// raster, filesystem, or download work begins. Each point captures anew so
    /// settings edits remain visible at the original sampling boundaries.
    fn config_snapshot(&self) -> Arc<TerrainManagerConfig> {
        let snapshot = self.inner.config.read().unwrap().clone();
        #[cfg(test)]
        config_snapshot_tests::record_snapshot(&snapshot);
        snapshot
    }

    /// Seqlock-style counter: odd while `update_config` is mid-update, even when
    /// settled. A reader that saw the same even value before and after its work knows
    /// the settings did not change underneath it.
    pub fn configuration_revision(&self) -> u64 {
        self.inner.configuration_revision.load(Ordering::Acquire)
    }

    pub fn activate_runtime_config(&self) {
        let config = self.config_snapshot();
        crate::engine::download_tracker::set_offline(config.downloads_offline);
        let budget = config.manual_cache_bytes();
        crate::engine::itm_dsm::set_decoded_cache_limit(budget as u64);
        crate::engine::itm_dsm::set_decoded_cache_automatic(config.automatic_tile_cache());
    }

    /// Applies new settings to every provider, then publishes them. Updates are
    /// serialized; the revision is odd for the duration (see `configuration_revision`).
    pub fn update_config(&self, new_config: TerrainManagerConfig) {
        let _update = self
            .inner
            .configuration_update
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.inner
            .configuration_revision
            .fetch_add(1, Ordering::AcqRel);
        #[cfg(test)]
        config_snapshot_tests::record_update(config_snapshot_tests::UpdateStage::Odd, self);
        let offline_changed =
            self.inner.config.read().unwrap().downloads_offline != new_config.downloads_offline;
        if offline_changed {
            crate::engine::download_tracker::set_offline(new_config.downloads_offline);
        }
        #[cfg(test)]
        config_snapshot_tests::record_update(
            config_snapshot_tests::UpdateStage::OfflineApplied,
            self,
        );
        let budget = new_config.manual_cache_bytes();
        self.inner.us3dep.set_cache_budget_bytes(budget);
        self.inner.us3dep_s3.set_cache_budget_bytes(budget);
        self.inner.gedtm30.set_cache_budget_bytes(budget);
        self.inner
            .gedtm30
            .set_max_concurrent(new_config.max_concurrent_downloads);
        self.inner
            .us3dep_s3
            .set_mirrors(new_config.us3dep_s3_mirrors.clone());
        self.inner.glo30.set_cache_budget_bytes(budget);
        self.inner
            .glo30
            .set_mirrors(new_config.glo30_mirrors.clone());
        self.inner.legacy_hgt.set_cache_budget_bytes(budget);
        crate::engine::itm_dsm::set_decoded_cache_limit(budget as u64);
        self.inner
            .us3dep
            .set_automatic_cache(new_config.automatic_tile_cache());
        self.inner
            .us3dep_s3
            .set_automatic_cache(new_config.automatic_tile_cache());
        self.inner
            .gedtm30
            .set_automatic_cache(new_config.automatic_tile_cache());
        self.inner
            .glo30
            .set_automatic_cache(new_config.automatic_tile_cache());
        self.inner
            .legacy_hgt
            .set_automatic_cache(new_config.automatic_tile_cache());
        crate::engine::itm_dsm::set_decoded_cache_automatic(new_config.automatic_tile_cache());
        self.inner.local.retain(&new_config.local_dem_sources);
        #[cfg(test)]
        config_snapshot_tests::record_update(
            config_snapshot_tests::UpdateStage::ProvidersApplied,
            self,
        );
        *self.inner.config.write().unwrap() = Arc::new(new_config);
        #[cfg(test)]
        config_snapshot_tests::record_update(config_snapshot_tests::UpdateStage::Published, self);
        self.inner
            .configuration_revision
            .fetch_add(1, Ordering::Release);
        #[cfg(test)]
        config_snapshot_tests::record_update(config_snapshot_tests::UpdateStage::Even, self);
    }

    /// Decoded tile bytes held across every source, for the settings readout.
    /// Includes disabled sources: their tiles stay resident until evicted.
    pub fn tile_cache_bytes(&self) -> usize {
        self.inner.us3dep.cached_bytes()
            + self.inner.us3dep_s3.cached_bytes()
            + self.inner.gedtm30.cached_bytes()
            + self.inner.glo30.cached_bytes()
            + self.inner.legacy_hgt.cached_bytes()
    }

    pub fn local_source_store(&self) -> &crate::engine::local_raster::LocalRasterStore {
        &self.inner.local
    }

    /// Worker-owned provider stores read the current disk generation. Retained
    /// local imports keep their validated immutable payloads and eager digests.
    pub(crate) fn fork_for_link_cache(&self) -> Self {
        let _update = self
            .inner
            .configuration_update
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Validated GeoTIFF payloads share allocations with the desktop cache.
        // Honor its allowance instead of silently reducing a manual setting to
        // 2 GiB, which makes a broad link run repeatedly decode the same tiles.
        self.fork_for_worker(self.config())
    }

    /// Independent manager for a Site Finder scan: shares the on-disk cache and
    /// (via the providers' forks) the decoded tile stores and download claims, but has
    /// its own config copy and prefetch state.
    pub fn fork_for_site_scan(&self) -> Self {
        let _update = self
            .inner
            .configuration_update
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let config = self.config();
        // These stores retain the desktop budget and LRU; the scan adds no second
        // decoded working set. Source-qualified keys survive settings changes.
        Self {
            inner: Arc::new(TerrainManagerInner {
                local: self.inner.local.fork(),
                cache_dir: self.inner.cache_dir.clone(),
                config: RwLock::new(Arc::new(config)),
                configuration_revision: AtomicU64::new(0),
                scene_deletion_revision: AtomicU64::new(0),
                configuration_update: std::sync::Mutex::new(()),
                us3dep: self.inner.us3dep.fork_for_site_scan(),
                us3dep_s3: self.inner.us3dep_s3.fork_for_site_scan(),
                gedtm30: self.inner.gedtm30.fork_for_site_scan(),
                glo30: self.inner.glo30.fork_for_site_scan(),
                legacy_hgt: self.inner.legacy_hgt.fork_for_site_scan(),
                prefetch: PrefetchState::new(),
            }),
        }
    }

    /// Keeps the tiles a [`Self::fork_for_link_cache`] worker decoded from
    /// files that are still unchanged, so the next link run starts with them.
    pub(crate) fn adopt_link_cache_tiles(&self, worker: &Self) {
        self.inner
            .us3dep
            .adopt_current_disk_tiles(&worker.inner.us3dep);
        self.inner
            .us3dep_s3
            .adopt_current_disk_tiles(&worker.inner.us3dep_s3);
        self.inner
            .gedtm30
            .adopt_current_disk_tiles(&worker.inner.gedtm30);
        self.inner
            .glo30
            .adopt_current_disk_tiles(&worker.inner.glo30);
    }

    /// Manager with fresh, separately budgeted decoded-tile stores (see
    /// `fork_for_link_cache`).
    fn fork_for_worker(&self, config: TerrainManagerConfig) -> Self {
        let budget = config.manual_cache_bytes();
        Self {
            inner: Arc::new(TerrainManagerInner {
                local: self.inner.local.fork(),
                cache_dir: self.inner.cache_dir.clone(),
                config: RwLock::new(Arc::new(config)),
                configuration_revision: AtomicU64::new(0),
                scene_deletion_revision: AtomicU64::new(0),
                configuration_update: std::sync::Mutex::new(()),
                us3dep: self.inner.us3dep.fork_for_link_cache(budget),
                us3dep_s3: self.inner.us3dep_s3.fork_for_link_cache(budget),
                gedtm30: self.inner.gedtm30.fork_for_link_cache(budget),
                glo30: self.inner.glo30.fork_for_link_cache(budget),
                legacy_hgt: self.inner.legacy_hgt.fork_for_link_cache(budget),
                prefetch: PrefetchState::new(),
            }),
        }
    }
    /// Worker-only restore with integrity checks; map sampling only reads the decoded store.
    pub fn restore_local_sources(&self, control: &crate::export_job::ExportControl) -> Vec<String> {
        self.inner
            .local
            .restore(&self.config_snapshot().local_dem_sources, control)
    }
    // Endpoints and cancellation generation stay explicit at this boundary;
    // callers frequently mix synchronous and cancellable profile requests.
    /// Elevations in metres at `points` evenly spaced positions along the straight
    /// lat/lon line (not a great circle) from the first to the second endpoint,
    /// inclusive. Returns an empty vec if canceled (checked every 10 points), i.e.
    /// when `cancel_flag` no longer equals `active_version`. Blocking; worker only.
    #[expect(
        clippy::too_many_arguments,
        reason = "Preserve endpoint, sample count and generation ordering across the public terrain samplers"
    )]
    pub fn generate_profile(
        &self,
        lat1: f64,
        lon1: f64,
        lat2: f64,
        lon2: f64,
        points: usize,
        cancel_flag: Option<&std::sync::atomic::AtomicU64>,
        active_version: u64,
    ) -> Vec<f64> {
        let mut profile = Vec::with_capacity(points);
        for i in 0..points {
            if i % 10 == 0
                && let Some(flag) = cancel_flag
                && flag.load(std::sync::atomic::Ordering::Relaxed) != active_version
            {
                return Vec::new();
            }

            let t = i as f64 / (points - 1).max(1) as f64;
            let (lat, lon) = profile_point((lat1, lon1), (lat2, lon2), t);
            profile.push(self.get_elevation_blocking(lat, lon));
        }
        profile
    }

    /// Like `generate_profile`, but keeps which source answered each point.
    #[expect(
        clippy::too_many_arguments,
        reason = "Preserve endpoint, sample count and generation ordering across the public terrain samplers"
    )]
    pub fn generate_profile_samples(
        &self,
        lat1: f64,
        lon1: f64,
        lat2: f64,
        lon2: f64,
        points: usize,
        cancel_flag: Option<&std::sync::atomic::AtomicU64>,
        active_version: u64,
    ) -> Vec<ElevationSample> {
        self.generate_profile_samples_cancellable(lat1, lon1, lat2, lon2, points, &|index| {
            index.is_multiple_of(10)
                && cancel_flag.is_some_and(|flag| {
                    flag.load(std::sync::atomic::Ordering::Relaxed) != active_version
                })
        })
    }

    pub(crate) fn generate_profile_samples_cancellable(
        &self,
        lat1: f64,
        lon1: f64,
        lat2: f64,
        lon2: f64,
        points: usize,
        cancel_at_sample: &dyn Fn(usize) -> bool,
    ) -> Vec<ElevationSample> {
        let mut profile = Vec::with_capacity(points);
        for i in 0..points {
            if cancel_at_sample(i) {
                return Vec::new();
            }

            let t = i as f64 / (points - 1).max(1) as f64;
            let (lat, lon) = profile_point((lat1, lon1), (lat2, lon2), t);
            profile.push(self.get_elevation_sample_blocking(lat, lon));
        }
        profile
    }
}

/// Coordinate used by the terrain profile at `fraction` of the shorter longitude arc.
pub fn profile_point(start: (f64, f64), end: (f64, f64), fraction: f64) -> (f64, f64) {
    let lat = start.0 + (end.0 - start.0) * fraction;
    let lon = crate::engine::lidar::geometry::interpolate_lon(start.1, end.1, fraction);
    (lat, if lon == 180.0 { -180.0 } else { lon })
}

/// Integer elevation to metres as `f32`, with the SRTM void (-32768) and values
/// outside a plausible range (below -1,000,000 or above 10,000,000) mapped to NaN.
pub fn sanitize_elevation_i64<T: Into<i64>>(value: T) -> f32 {
    let z = value.into();
    if z == -32768 || z <= -1_000_000 || z >= 10_000_000 {
        f32::NAN
    } else {
        z as f32
    }
}

/// Float counterpart of `sanitize_elevation_i64`; non-finite values also become NaN.
/// The wide range deliberately admits odd sentinels no larger than a million metres
/// so only clearly bogus data is dropped; file-declared NoData is handled by the decoder.
pub fn sanitize_elevation_f32(value: f32) -> f32 {
    if !value.is_finite() || value.abs() > 1.0e30 || value <= -1.0e6 || value >= 1.0e7 {
        f32::NAN
    } else {
        value
    }
}

/// Whether `source` is switched on in settings; local and fallback never count here.
fn coverage_source_enabled(source: ElevationSource, config: &TerrainManagerConfig) -> bool {
    match source {
        ElevationSource::Us3dep => config.enable_3dep,
        ElevationSource::Us3depS3 => config.enable_3dep_s3_mirror,
        ElevationSource::Gedtm30 => config.enable_gedtm30,
        ElevationSource::Glo30 => config.enable_glo30,
        ElevationSource::LegacyHgt => config.enable_legacy_skadi_fallback,
        _ => false,
    }
}

/// The 1° cell for a (lon_floor, lat_floor) key.
fn coverage_unit_bounds(key: (i32, i32)) -> RasterBounds {
    RasterBounds {
        west: key.0 as f64,
        south: key.1 as f64,
        east: key.0 as f64 + 1.0,
        north: key.1 as f64 + 1.0,
    }
}

/// Overlap of two rectangles; `None` if disjoint. Rectangles that only touch yield a
/// zero-area result rather than `None`.
fn coverage_bounds_intersection(a: RasterBounds, b: RasterBounds) -> Option<RasterBounds> {
    let bounds = RasterBounds {
        west: a.west.max(b.west),
        south: a.south.max(b.south),
        east: a.east.min(b.east),
        north: a.north.min(b.north),
    };
    (bounds.west <= bounds.east && bounds.south <= bounds.north).then_some(bounds)
}

/// Rectangular footprints corresponding to Us3depProvider's point predicate.
/// Partitioning the disc matters at fractional territory and dataset borders.
/// Shares its table with `is_probably_3dep_coverage` (`us3dep::COVERAGE_REGIONS`).
fn coverage_3dep_regions() -> [RasterBounds; 6] {
    us3dep::COVERAGE_REGIONS
}

/// Rectangles that together cover the part of `bounds` outside every 3DEP footprint,
/// by repeatedly cutting each footprint's overlap out of the remaining pieces.
fn coverage_outside_3dep(bounds: RasterBounds) -> Vec<RasterBounds> {
    let mut regions = vec![bounds];
    for covered in coverage_3dep_regions() {
        let mut remaining = Vec::new();
        for region in regions {
            let Some(overlap) = coverage_bounds_intersection(region, covered) else {
                remaining.push(region);
                continue;
            };
            for piece in [
                RasterBounds {
                    east: overlap.west,
                    ..region
                },
                RasterBounds {
                    west: overlap.east,
                    ..region
                },
                RasterBounds {
                    west: overlap.west,
                    east: overlap.east,
                    north: overlap.south,
                    ..region
                },
                RasterBounds {
                    west: overlap.west,
                    east: overlap.east,
                    south: overlap.north,
                    ..region
                },
            ] {
                if piece.west < piece.east && piece.south < piece.north {
                    remaining.push(piece);
                }
            }
        }
        regions = remaining;
    }
    regions
}

/// True when `tile` fully contains `region` and every pixel the region (plus its
/// bilinear support) touches is finite. Returns false if `active` goes false, so a
/// canceled check never reads as "complete".
fn coverage_tile_has_complete_data(
    tile: &TerrainTile,
    region: RasterBounds,
    active: &impl Fn() -> bool,
) -> bool {
    let is_dense = tile
        .dense_pixels()
        .is_some_and(|p| tile.width.checked_mul(tile.height) == Some(p.len()));
    let tiled = match &tile.storage {
        TerrainStorage::Tiled(r) => Some(r),
        _ => None,
    };
    if !active()
        || tile.width == 0
        || tile.height == 0
        || (!is_dense && tiled.is_none())
        || tile.bounds.width_degrees() <= 0.0
        || tile.bounds.height_degrees() <= 0.0
        || !tile.bounds.contains(region.south, region.west)
        || !tile.bounds.contains(region.north, region.east)
    {
        return false;
    }
    // Include the interpolation support around the requested region. Invalid
    // pixels are conservatively prepared even if a finite neighbor can supply
    // some nearby samples; exact NoData centers must not reach the solver cold.
    let col = |lon: f64| {
        ((lon - tile.bounds.west) / tile.bounds.width_degrees() * tile.width as f64 - 0.5)
            .clamp(0.0, (tile.width - 1) as f64)
    };
    let row = |lat: f64| {
        ((tile.bounds.north - lat) / tile.bounds.height_degrees() * tile.height as f64 - 0.5)
            .clamp(0.0, (tile.height - 1) as f64)
    };
    let west = col(region.west).floor() as usize;
    let east = col(region.east).ceil() as usize;
    let north = row(region.north).floor() as usize;
    let south = row(region.south).ceil() as usize;
    if let Some(raster) = tiled {
        return raster.region_complete(
            PixelWindow {
                x_start: west,
                x_end: east + 1,
                y_start: north,
                y_end: south + 1,
            },
            active,
        );
    }
    for y in north..=south {
        if !active()
            || tile.dense_pixels().unwrap_or_default()
                [y * tile.width + west..=y * tile.width + east]
                .iter()
                .any(|value| !value.is_finite())
        {
            return false;
        }
    }
    true
}

/// Validate only the blocks supporting the requested footprint. Border blocks
/// are conservative; a real hole outside the physical shape can request a fallback,
/// but terrain inside the shape can never be omitted.
fn coverage_tile_has_complete_footprint_data(
    tile: &TerrainTile,
    region: RasterBounds,
    footprint: Option<&TerrainFootprint>,
    active: &impl Fn() -> bool,
) -> bool {
    let Some(footprint) = footprint else {
        return coverage_tile_has_complete_data(tile, region, active);
    };
    if !active() {
        return false;
    }
    if !tile.bounds.contains(region.south, region.west)
        || !tile.bounds.contains(region.north, region.east)
    {
        return false;
    }
    let (cw, ch) = match &tile.storage {
        TerrainStorage::Tiled(raster) => raster.block_dimensions(),
        TerrainStorage::Dense(_) if tile.width.saturating_mul(tile.height) <= 1_000_000 => (1, 1),
        TerrainStorage::Dense(_) => (64, 64),
    };
    let Ok(indices) =
        footprint.block_indices_with_cancel(tile.bounds, tile.width, tile.height, cw, ch, active)
    else {
        return false;
    };
    let across = tile.width.div_ceil(cw);
    let col = |lon: f64| {
        ((lon - tile.bounds.west) / tile.bounds.width_degrees() * tile.width as f64 - 0.5)
            .clamp(0.0, (tile.width - 1) as f64)
    };
    let row = |lat: f64| {
        ((tile.bounds.north - lat) / tile.bounds.height_degrees() * tile.height as f64 - 0.5)
            .clamp(0.0, (tile.height - 1) as f64)
    };
    let west = col(region.west).floor() as usize;
    let east = col(region.east).ceil() as usize + 1;
    let north = row(region.north).floor() as usize;
    let south = row(region.south).ceil() as usize + 1;
    for index in indices {
        if !active() {
            return false;
        }
        let x = (index % across) * cw;
        let y = (index / across) * ch;
        let window = PixelWindow {
            x_start: x.max(west),
            x_end: (x + cw).min(tile.width).min(east),
            y_start: y.max(north),
            y_end: (y + ch).min(tile.height).min(south),
        };
        if window.x_start >= window.x_end || window.y_start >= window.y_end {
            continue;
        }
        match &tile.storage {
            TerrainStorage::Tiled(raster) => {
                if !raster.region_complete(window, active) {
                    return false;
                }
            }
            TerrainStorage::Dense(data) => {
                for y in window.y_start..window.y_end {
                    let Some(values) =
                        data.get(y * tile.width + window.x_start..y * tile.width + window.x_end)
                    else {
                        return false;
                    };
                    if values.iter().any(|v| !v.is_finite()) {
                        return false;
                    }
                }
            }
        }
    }
    active()
}

/// Spherical-disc bounding rectangles, split at the antimeridian. The solver's
/// Earth radius is also used here so boundary cells cannot be omitted by a
/// metres-per-degree approximation, including at high latitudes.
pub(crate) fn coverage_disc_bounds((lat, lon, radius_m): (f64, f64, f64)) -> Vec<RasterBounds> {
    if !lat.is_finite()
        || !lon.is_finite()
        || !radius_m.is_finite()
        || !(-90.0..=90.0).contains(&lat)
        || radius_m < 0.0
    {
        return Vec::new();
    }
    let delta = (radius_m / 6_371_000.0).min(std::f64::consts::PI);
    let south = (lat - delta.to_degrees()).max(-90.0);
    let north = (lat + delta.to_degrees()).min(90.0);
    if south <= -90.0 || north >= 90.0 {
        return vec![RasterBounds {
            west: -180.0,
            south,
            east: 180.0,
            north,
        }];
    }
    let longitude = (lon + 180.0).rem_euclid(360.0) - 180.0;
    let half_width = (delta.sin() / lat.to_radians().cos())
        .clamp(-1.0, 1.0)
        .asin()
        .to_degrees();
    let west = longitude - half_width;
    let east = longitude + half_width;
    if west < -180.0 {
        vec![
            RasterBounds {
                west: -180.0,
                south,
                east,
                north,
            },
            RasterBounds {
                west: west + 360.0,
                south,
                east: 180.0,
                north,
            },
        ]
    } else if east >= 180.0 {
        vec![
            RasterBounds {
                west,
                south,
                east: 180.0,
                north,
            },
            RasterBounds {
                west: -180.0,
                south,
                east: east - 360.0,
                north,
            },
        ]
    } else {
        vec![RasterBounds {
            west,
            south,
            east,
            north,
        }]
    }
}

/// Whether the (lat, lon, radius_m) disc reaches `bounds`, with a 1 micrometre-scale
/// tolerance so a disc ending exactly on an edge still counts.
fn coverage_disc_intersects_bounds(
    (lat, lon, radius_m): (f64, f64, f64),
    bounds: RasterBounds,
) -> bool {
    let longitude = (lon + 180.0).rem_euclid(360.0) - 180.0;
    if (bounds.west..=bounds.east).contains(&longitude) {
        return haversine_distance_m(
            lat,
            longitude,
            lat.clamp(bounds.south, bounds.north),
            longitude,
        ) <= radius_m + 1e-6;
    }
    // The nearest point on a meridian can be poleward of the disc center.
    // Coordinate clamping alone misses tiles touched by high-latitude discs.
    [bounds.west, bounds.east].iter().any(|&edge| {
        let delta_lon = (edge - longitude).to_radians();
        let projected_lat = lat
            .to_radians()
            .sin()
            .atan2(lat.to_radians().cos() * delta_lon.cos())
            .to_degrees();
        [
            projected_lat.clamp(bounds.south, bounds.north),
            bounds.south,
            bounds.north,
        ]
        .iter()
        .any(|&near_lat| haversine_distance_m(lat, longitude, near_lat, edge) <= radius_m + 1e-6)
    })
}

/// Nominal grid keys intersecting a full disc, optionally limited to a dataset
/// footprint. Keys are `(longitude_index, latitude_index)` and deduplicated.
pub(crate) fn coverage_disc_tile_keys(
    disc: (f64, f64, f64),
    degree: f64,
    clip: Option<RasterBounds>,
    cancel_flag: &AtomicU64,
    version: u64,
) -> Vec<(i32, i32)> {
    let mut keys = Vec::new();
    if !degree.is_finite() || degree <= 0.0 {
        return keys;
    }
    for bounds in coverage_disc_bounds(disc) {
        let bounds = if let Some(clip) = clip {
            let Some(bounds) = coverage_bounds_intersection(bounds, clip) else {
                continue;
            };
            bounds
        } else {
            bounds
        };
        let west = (bounds.west / degree).floor() as i32;
        let east = ((bounds.east / degree).floor() as i32).min((180.0 / degree).ceil() as i32 - 1);
        let south = (bounds.south / degree).floor() as i32;
        let north = ((bounds.north / degree).floor() as i32).min((90.0 / degree).ceil() as i32 - 1);
        for x in west..=east {
            for y in south..=north {
                if cancel_flag.load(Ordering::Relaxed) != version {
                    return Vec::new();
                }
                let tile_bounds = RasterBounds {
                    west: x as f64 * degree,
                    south: y as f64 * degree,
                    east: (x + 1) as f64 * degree,
                    north: (y + 1) as f64 * degree,
                };
                let region = coverage_bounds_intersection(tile_bounds, bounds);
                if region.is_some_and(|region| coverage_disc_intersects_bounds(disc, region)) {
                    keys.push((x, y));
                }
            }
        }
    }
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Coarse exact-minimum elevation grid over a raster's geographic bounds.
///
/// Each cell stores the minimum across all source pixels inside its cell extent
/// plus a 1-source-pixel bilinear interpolation halo (`f32::NAN` if any pixel in
/// that support is non-finite). Guaranteed never to exceed any `TerrainTile::sample`
/// value inside the cell.
#[derive(Debug, Clone)]
pub(crate) struct MinElevationGrid {
    pub bounds: RasterBounds,
    pub cols: usize,
    pub rows: usize,
    pub mins: Vec<f32>,
}

impl MinElevationGrid {
    pub(crate) fn from_dense_tile(tile: &TerrainTile, max_side: usize) -> Option<Self> {
        let TerrainStorage::Dense(data) = &tile.storage else {
            return None;
        };
        if tile.width == 0
            || tile.height == 0
            || max_side == 0
            || tile.width.checked_mul(tile.height) != Some(data.len())
        {
            return None;
        }
        let w_deg = tile.bounds.width_degrees();
        let h_deg = tile.bounds.height_degrees();
        if !(w_deg > 0.0 && h_deg > 0.0 && w_deg.is_finite() && h_deg.is_finite()) {
            return None;
        }
        let cols = tile.width.min(max_side).max(1);
        let rows = tile.height.min(max_side).max(1);
        let max_x = tile.width - 1;
        let max_y = tile.height - 1;
        let mut mins = Vec::with_capacity(cols * rows);
        for r in 0..rows {
            let south = tile.bounds.north - ((r + 1) as f64 / rows as f64) * h_deg;
            let north = tile.bounds.north - (r as f64 / rows as f64) * h_deg;
            let y0_f = ((tile.bounds.north - north) / h_deg) * tile.height as f64 - 0.5;
            let y1_f = ((tile.bounds.north - south) / h_deg) * tile.height as f64 - 0.5;
            let y0 = (y0_f.floor().max(0.0) as usize)
                .saturating_sub(1)
                .min(max_y);
            let y1 = ((y1_f.ceil().max(0.0) as usize) + 1).min(max_y);
            for c in 0..cols {
                let west = tile.bounds.west + (c as f64 / cols as f64) * w_deg;
                let east = tile.bounds.west + ((c + 1) as f64 / cols as f64) * w_deg;
                let x0_f = ((west - tile.bounds.west) / w_deg) * tile.width as f64 - 0.5;
                let x1_f = ((east - tile.bounds.west) / w_deg) * tile.width as f64 - 0.5;
                let x0 = (x0_f.floor().max(0.0) as usize)
                    .saturating_sub(1)
                    .min(max_x);
                let x1 = ((x1_f.ceil().max(0.0) as usize) + 1).min(max_x);
                let mut cell_min = f32::INFINITY;
                let mut valid = true;
                'scan: for y in y0..=y1 {
                    let row = &data[y * tile.width..(y + 1) * tile.width];
                    for &v in &row[x0..=x1] {
                        if !v.is_finite() {
                            valid = false;
                            break 'scan;
                        }
                        cell_min = cell_min.min(v);
                    }
                }
                mins.push(if valid && cell_min.is_finite() {
                    cell_min
                } else {
                    f32::NAN
                });
            }
        }
        Some(Self {
            bounds: tile.bounds,
            cols,
            rows,
            mins,
        })
    }

    pub(crate) fn min_at(&self, lat: f64, lon: f64) -> Option<f64> {
        if !self.bounds.contains(lat, lon) || self.cols == 0 || self.rows == 0 {
            return None;
        }
        let w_deg = self.bounds.width_degrees();
        let h_deg = self.bounds.height_degrees();
        if !(w_deg > 0.0 && h_deg > 0.0 && w_deg.is_finite() && h_deg.is_finite()) {
            return None;
        }
        let c = (((lon - self.bounds.west) / w_deg) * self.cols as f64)
            .floor()
            .clamp(0.0, (self.cols - 1) as f64) as usize;
        let r = (((self.bounds.north - lat) / h_deg) * self.rows as f64)
            .floor()
            .clamp(0.0, (self.rows - 1) as f64) as usize;
        let v = self.mins[r * self.cols + c];
        v.is_finite().then_some(f64::from(v))
    }

    pub(crate) fn min_in_bounds(&self, bounds: RasterBounds) -> Option<f64> {
        if !self.bounds.contains_bounds(bounds) || self.cols == 0 || self.rows == 0 {
            return None;
        }
        let w_deg = self.bounds.width_degrees();
        let h_deg = self.bounds.height_degrees();
        if !(w_deg > 0.0 && h_deg > 0.0 && w_deg.is_finite() && h_deg.is_finite()) {
            return None;
        }
        let c0 = (((bounds.west - self.bounds.west) / w_deg) * self.cols as f64)
            .floor()
            .clamp(0.0, (self.cols - 1) as f64) as usize;
        let c1 = (((bounds.east - self.bounds.west) / w_deg) * self.cols as f64 - 1e-12)
            .floor()
            .clamp(c0 as f64, (self.cols - 1) as f64) as usize;
        let r0 = (((self.bounds.north - bounds.north) / h_deg) * self.rows as f64)
            .floor()
            .clamp(0.0, (self.rows - 1) as f64) as usize;
        let r1 = (((self.bounds.north - bounds.south) / h_deg) * self.rows as f64 - 1e-12)
            .floor()
            .clamp(r0 as f64, (self.rows - 1) as f64) as usize;
        let mut min_z = f32::INFINITY;
        for r in r0..=r1 {
            let row = &self.mins[r * self.cols..(r + 1) * self.cols];
            for &v in &row[c0..=c1] {
                if !v.is_finite() {
                    return None;
                }
                min_z = min_z.min(v);
            }
        }
        min_z.is_finite().then_some(f64::from(min_z))
    }
}

type OffsetMinGrid = Option<(f64, Arc<MinElevationGrid>)>;
type LocalMinGridEntry = (RasterBounds, OffsetMinGrid);
type TileMinGridMap = std::collections::HashMap<(i32, i32), OffsetMinGrid>;

/// Worker-local cache of exact coarse minimum-elevation grids for a single link solve.
/// Never triggers network downloads or full-tile decodes.
pub(crate) struct CachedMinElevationIndex<'a> {
    terrain: &'a TerrainManager,
    config: Arc<TerrainManagerConfig>,
    local_grids: Vec<LocalMinGridEntry>,
    tile_grids: std::sync::RwLock<TileMinGridMap>,
}

impl<'a> CachedMinElevationIndex<'a> {
    fn resident_tile_grid(&self, key: (i32, i32)) -> Option<(f64, Arc<MinElevationGrid>)> {
        const RESIDENT_MIN_GRID_SIDE: usize = 64;
        if let Some(cached) = self
            .tile_grids
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return cached.clone();
        }
        let resolved = (|| {
            let wf = f64::from(key.0);
            let ef = f64::from(key.0 + 1);
            let sf = f64::from(key.1);
            let nf = f64::from(key.1 + 1);
            let in_3dep = us3dep::Us3depProvider::is_probably_3dep_coverage(sf, wf)
                && us3dep::Us3depProvider::is_probably_3dep_coverage(sf, ef)
                && us3dep::Us3depProvider::is_probably_3dep_coverage(nf, wf)
                && us3dep::Us3depProvider::is_probably_3dep_coverage(nf, ef);
            if self.config.enable_3dep_s3_mirror && in_3dep {
                let grid = self.terrain.inner.us3dep_s3.cached_min_grid(key)?;
                let mut offset = self.config.three_dep_vertical_offset_m;
                if self.config.enable_3dep {
                    offset -= 15.0;
                }
                return offset.is_finite().then_some((offset, grid));
            }
            if !self.config.enable_3dep && !self.config.enable_3dep_s3_mirror {
                if self.config.enable_gedtm30 {
                    let tile = self.terrain.inner.gedtm30.resident_tile(key)?;
                    let grid = Arc::new(MinElevationGrid::from_dense_tile(
                        &tile,
                        RESIDENT_MIN_GRID_SIDE,
                    )?);
                    return self
                        .config
                        .gedtm30_vertical_offset_m
                        .is_finite()
                        .then_some((self.config.gedtm30_vertical_offset_m, grid));
                }
                if self.config.enable_glo30 {
                    let tile = self.terrain.inner.glo30.resident_tile(key)?;
                    let grid = Arc::new(MinElevationGrid::from_dense_tile(
                        &tile,
                        RESIDENT_MIN_GRID_SIDE,
                    )?);
                    return self
                        .config
                        .glo30_vertical_offset_m
                        .is_finite()
                        .then_some((self.config.glo30_vertical_offset_m, grid));
                }
            }
            None
        })();
        self.tile_grids
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, resolved.clone());
        resolved
    }

    /// O(1) cache-only certified minimum elevation inside `bounds`.
    pub(crate) fn min_in_bounds(&self, bounds: RasterBounds) -> Option<f64> {
        if !bounds.west.is_finite()
            || !bounds.east.is_finite()
            || !bounds.south.is_finite()
            || !bounds.north.is_finite()
            || !(bounds.width_degrees() > 0.0 && bounds.width_degrees() <= 10.0)
            || !(bounds.height_degrees() > 0.0 && bounds.height_degrees() <= 10.0)
            || bounds.south < -75.0
            || bounds.north > 75.0
            || bounds.west < -180.0
            || bounds.east > 180.0
        {
            return None;
        }
        if self.config.local_dem_first {
            let mut local_min = f64::INFINITY;
            let mut any_intersecting = false;
            for (src_bounds, entry) in &self.local_grids {
                if !src_bounds.intersects_bounds(bounds) {
                    continue;
                }
                any_intersecting = true;
                let (offset, grid) = entry.as_ref()?;
                if grid.bounds.contains_bounds(bounds) {
                    let z = grid.min_in_bounds(bounds)?;
                    let adjusted = z + offset;
                    return adjusted.is_finite().then(|| local_min.min(adjusted));
                }
                let sub = RasterBounds {
                    west: bounds.west.max(grid.bounds.west),
                    east: bounds.east.min(grid.bounds.east),
                    south: bounds.south.max(grid.bounds.south),
                    north: bounds.north.min(grid.bounds.north),
                };
                if sub.width_degrees() > 0.0 && sub.height_degrees() > 0.0 {
                    let z = grid.min_in_bounds(sub)?;
                    local_min = local_min.min(z + offset);
                }
            }
            if any_intersecting {
                return None;
            }
        }

        let x0 = bounds.west.floor() as i32;
        let x1 = (bounds.east - 1e-12).floor().max(bounds.west.floor()) as i32;
        let y0 = bounds.south.floor() as i32;
        let y1 = (bounds.north - 1e-12).floor().max(bounds.south.floor()) as i32;
        if (x1 - x0 + 1) > 11 || (y1 - y0 + 1) > 11 {
            return None;
        }
        let mut min_z = f64::INFINITY;
        for x in x0..=x1 {
            for y in y0..=y1 {
                let sub = RasterBounds {
                    west: bounds.west.max(f64::from(x)),
                    east: bounds.east.min(f64::from(x + 1)),
                    south: bounds.south.max(f64::from(y)),
                    north: bounds.north.min(f64::from(y + 1)),
                };
                if let Some((offset, grid)) = self.resident_tile_grid((x, y))
                    && let Some(z) = grid.min_in_bounds(sub)
                {
                    min_z = min_z.min(z + offset);
                } else if self.config.enable_3dep_s3_mirror
                    && us3dep::Us3depProvider::is_probably_3dep_coverage(f64::from(y), f64::from(x))
                    && us3dep::Us3depProvider::is_probably_3dep_coverage(
                        f64::from(y + 1),
                        f64::from(x + 1),
                    )
                    && let Some(z) = self.terrain.inner.us3dep_s3.cached_tile_exact_min((x, y))
                {
                    let mut adj = z + self.config.three_dep_vertical_offset_m;
                    if self.config.enable_3dep {
                        adj -= 15.0;
                    }
                    min_z = min_z.min(adj);
                } else {
                    return None;
                }
            }
        }
        min_z.is_finite().then_some(min_z)
    }

    /// Cache-only certified lower bound on bare-earth elevation at `(lat, lon)`.
    /// Returns `None` unless the active highest-priority source completely certifies the cell.
    pub(crate) fn point_lower_bound_m(&self, lat: f64, lon: f64) -> Option<f64> {
        if !lat.is_finite()
            || !lon.is_finite()
            || !(-75.0..=75.0).contains(&lat)
            || !(-180.0..=180.0).contains(&lon)
        {
            return None;
        }
        if self.config.local_dem_first {
            for (src_bounds, entry) in &self.local_grids {
                if src_bounds.contains(lat, lon) {
                    let (offset, grid) = entry.as_ref()?;
                    let z = grid.min_at(lat, lon)?;
                    return (z + offset).is_finite().then_some(z + offset);
                }
            }
        }
        let key = (lon.floor() as i32, lat.floor() as i32);
        let (offset, grid) = self.resident_tile_grid(key)?;
        let z = grid.min_at(lat, lon)?;
        (z + offset).is_finite().then_some(z + offset)
    }
}

/// Great-circle distance in metres on a 6,371 km sphere.
pub fn haversine_distance_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let r = 6_371_000.0;
    let d_lat = (lat2 - lat1).to_radians();
    let d_lon = (lon2 - lon1).to_radians();
    // Rounding can put the haversine just outside its range for antipodal sites.
    let a = ((d_lat / 2.0).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (d_lon / 2.0).sin().powi(2))
    .clamp(0.0, 1.0);
    let c = 2.0 * a.sqrt().atan2((1.0 - a).sqrt());
    r * c
}

/// Compute the destination point (latitude, longitude in degrees) given a starting
/// point, bearing in radians clockwise from true North, and great-circle distance in meters.
///
/// Uses the same spherical Earth model (radius 6,371,000 m) as `haversine_distance_m`.
pub fn geodesic_destination(lat: f64, lon: f64, bearing_rad: f64, distance_m: f64) -> (f64, f64) {
    if distance_m <= 0.0 {
        return (lat, lon);
    }
    const R: f64 = 6_371_000.0;
    let delta = distance_m / R;
    let lat_rad = lat.to_radians();
    let lon_rad = lon.to_radians();

    let sin_lat2 = lat_rad.sin() * delta.cos() + lat_rad.cos() * delta.sin() * bearing_rad.cos();
    let lat2_rad = sin_lat2.clamp(-1.0, 1.0).asin();

    let y = bearing_rad.sin() * delta.sin() * lat_rad.cos();
    let x = delta.cos() - lat_rad.sin() * lat2_rad.sin();
    let lon2_rad = lon_rad + y.atan2(x);

    let lat2 = lat2_rad.to_degrees();
    let lon2 = ((lon2_rad.to_degrees() + 540.0) % 360.0) - 180.0;
    (lat2, lon2)
}

/// Describes which elevation sources a set of samples came from, as
/// `"USGS 3DEP (~10.0m) (80%), Copernicus GLO-30 (~30m) (20%)"`.
///
/// Provenance is part of a prediction's meaning: a path answered largely from
/// 30 m fallback data deserves less confidence than one from 1 m LiDAR, and a
/// caller cannot tell the difference from the numbers alone.
pub fn summarize_sources(samples: &[ElevationSample], target_res: f64) -> String {
    profile_sources(samples, target_res).0
}

/// Keep an exact count with the rounded legend so views never parse a label to
/// decide whether clearance used a configured fallback height.
pub(crate) fn profile_sources(samples: &[ElevationSample], target_res: f64) -> (String, usize) {
    if samples.is_empty() {
        return ("Unknown".to_string(), 0);
    }
    let mut counts = std::collections::HashMap::new();
    for s in samples {
        *counts.entry(s.source).or_insert(0) += 1;
    }
    let mut parts = Vec::new();
    let mut sources: Vec<_> = counts.keys().collect();
    sources.sort_by_key(|s| match s {
        ElevationSource::LocalDem => 0,
        ElevationSource::Us3dep => 1,
        ElevationSource::Us3depS3 => 1,
        ElevationSource::Gedtm30 => 2,
        ElevationSource::Glo30 => 2,
        ElevationSource::LegacyHgt => 3,
        ElevationSource::Fallback => 4,
    });
    for &src in sources {
        let count = counts[&src];
        let pct = (count as f64 / samples.len() as f64) * 100.0;
        let name = match src {
            ElevationSource::LocalDem => "Registered local DEM".to_string(),
            ElevationSource::Us3dep => {
                format!("USGS 3DEP (~{:.1}m)", target_res)
            }
            ElevationSource::Us3depS3 => "USGS 3DEP S3 mirror (~10m)".to_string(),
            ElevationSource::Gedtm30 => "GEDTM30 modeled ground (~30m)".to_string(),
            ElevationSource::Glo30 => "Copernicus GLO-30 (~30m)".to_string(),
            ElevationSource::LegacyHgt => "Legacy SRTM (~30m)".to_string(),
            ElevationSource::Fallback => "Fallback".to_string(),
        };
        parts.push(format!("{} ({:.0}%)", name, pct));
    }
    (
        parts.join(", "),
        counts
            .get(&ElevationSource::Fallback)
            .copied()
            .unwrap_or_default(),
    )
}

#[test]
fn profile_source_count_keeps_even_a_single_rounded_fallback() {
    let mut samples = vec![
        ElevationSample {
            source: ElevationSource::LocalDem,
            elevation_m: 12.
        };
        1000
    ];
    samples.push(ElevationSample {
        source: ElevationSource::Fallback,
        elevation_m: 0.,
    });
    let (label, count) = profile_sources(&samples, 10.);
    assert!(label.contains("Fallback (0%)"));
    assert_eq!(count, 1);
}

#[cfg(test)]
mod tests;
