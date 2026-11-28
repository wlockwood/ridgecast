//! Terrain-provider selection, caching, prefetching, and elevation profiles.
//!
//! Providers share deduplicated fetch state and fall through from preferred
//! high-resolution sources to global or legacy data according to configuration.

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
pub mod fetcher;
pub mod geotiff;
mod requests;
pub use requests::{GeoPoint, PixelWindow, ProfileSampling, TerrainFootprint};
mod access;
pub use access::{
    PreparedTerrain, TerrainBatchRequest, TerrainProfilePoint, TerrainSample, TerrainSampleStatus,
};
pub mod glo30;
pub mod inventory;
pub mod legacy_hgt;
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
                Ok((weight > 0.0).then(|| sum / weight))
            }
        }
    }

    pub fn has_any_valid_data(&self) -> bool {
        match &self.storage {
            TerrainStorage::Dense(data) => data.iter().any(|v| v.is_finite()),
            TerrainStorage::Tiled(raster) => raster.has_any_valid_data(),
        }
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
    configuration_update: std::sync::Mutex<()>,
    us3dep: us3dep::Us3depProvider,
    us3dep_s3: us3dep_s3::Us3depS3Provider,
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
pub(crate) struct CachedTerrainSampler<'a> {
    manager: &'a TerrainManager,
    config: Arc<TerrainManagerConfig>,
    local: Vec<(Arc<crate::engine::local_raster::LocalRaster>, f64)>,
}

impl CachedTerrainSampler<'_> {
    pub(crate) fn elevation(&self, lat: f64, lon: f64) -> f64 {
        self.manager
            .get_elevation_cached_with(lat, lon, &self.config, || {
                self.local.iter().find_map(|(raster, offset)| {
                    raster
                        .elevation(lat, lon)
                        .map(|z| z - raster.source.vertical_offset_m + offset)
                })
            })
            .elevation_m
    }
}

type ProfileTile = Option<((i32, i32), Arc<TerrainTile>)>;

/// Retain the current tile of each provider and the last decoded block for
/// one profile. Nearby samples reuse those leases without sharing cache locks.
pub(crate) struct CachedWorkerTerrainSampler<'a> {
    terrain: &'a TerrainManager,
    configuration_revision: u64,
    config: Arc<TerrainManagerConfig>,
    us3dep: ProfileTile,
    us3dep_s3: ProfileTile,
    glo30: ProfileTile,
    block: geotiff::ProfileBlock,
}

impl CachedWorkerTerrainSampler<'_> {
    fn sample_tile(
        slot: &mut ProfileTile,
        block: &mut geotiff::ProfileBlock,
        key: (i32, i32),
        [lat, lon]: [f64; 2],
        load: impl FnOnce((i32, i32)) -> Option<Arc<TerrainTile>>,
    ) -> Option<f64> {
        if slot.as_ref().is_none_or(|(loaded, _)| *loaded != key) {
            *slot = load(key).map(|tile| (key, tile));
        }
        slot.as_ref()?
            .1
            .sample_with_profile_block(lat, lon, Some(block))
            .ok()
            .flatten()
    }

    pub(crate) fn sample(&mut self, lat: f64, lon: f64) -> ElevationSample {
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
        if config.local_dem_first
            && let Some(z) = terrain.local_elevation(lat, lon, config)
        {
            return sample(z, ElevationSource::LocalDem);
        }
        let in_3dep = us3dep::Us3depProvider::is_probably_3dep_coverage(lat, lon);
        let degree_key = (lon.floor() as i32, lat.floor() as i32);
        if config.enable_3dep
            && in_3dep
            && let Some(z) = Self::sample_tile(
                &mut self.us3dep,
                &mut self.block,
                terrain.inner.us3dep.three_dep_key(lat, lon, config),
                [lat, lon],
                |key| {
                    terrain
                        .inner
                        .us3dep
                        .load_tile_cached_worker_snapshot(key, config)
                },
            )
        {
            return sample(
                z + config.three_dep_vertical_offset_m,
                ElevationSource::Us3dep,
            );
        }
        if config.enable_3dep_s3_mirror
            && in_3dep
            && let Some(z) = Self::sample_tile(
                &mut self.us3dep_s3,
                &mut self.block,
                degree_key,
                [lat, lon],
                |key| terrain.inner.us3dep_s3.load_tile_cached_worker(key),
            )
        {
            return sample(
                z + config.three_dep_vertical_offset_m,
                ElevationSource::Us3depS3,
            );
        }
        if config.enable_glo30
            && let Some(z) = Self::sample_tile(
                &mut self.glo30,
                &mut self.block,
                degree_key,
                [lat, lon],
                |key| terrain.inner.glo30.load_tile_cached_worker(key),
            )
            .or_else(|| {
                // The map getter also honors confirmed ocean tiles.
                config
                    .assume_missing_glo30_tiles_are_ocean
                    .then(|| terrain.inner.glo30.get_elevation_cached(lat, lon, config))
                    .flatten()
            })
        {
            return sample(z + config.glo30_vertical_offset_m, ElevationSource::Glo30);
        }
        if config.enable_legacy_skadi_fallback
            && let Some(z) = terrain
                .inner
                .legacy_hgt
                .get_elevation_cached_worker(lat, lon)
        {
            return sample(z, ElevationSource::LegacyHgt);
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
            ElevationSource::Glo30 => 2,
            ElevationSource::LegacyHgt => 3,
            _ => 0,
        }
    }

    pub(crate) fn decoded_bytes(self) -> u64 {
        match self.source {
            ElevationSource::Us3dep => us3dep::nominal_tile_decoded_bytes() as u64,
            ElevationSource::Us3depS3 => us3dep_s3::NOMINAL_TILE_DECODED_BYTES as u64,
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

#[derive(Clone, Copy)]
enum PrefetchJob {
    /// One ~400 MB 1° S3 mirror tile — covers as much ground as ~400
    /// exportImage tiles, so these go first.
    Bulk10m((i32, i32)),
    ThreeDep((i32, i32)),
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
    pub(crate) fn with_config_prepared(
        cache_dir_override: Option<PathBuf>,
        config: TerrainManagerConfig,
    ) -> Self {
        Self::with_config_activation(cache_dir_override, config, false)
    }

    /// Prepares providers for the target root and preserves validated local raster payloads.
    pub(crate) fn prepare_cache_replacement(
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
            .expect("Failed to build terrain HTTP client");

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
        let legacy_hgt = legacy_hgt::LegacyHgtProvider::new(cache_dir.clone(), client, limits);

        Self {
            inner: Arc::new(TerrainManagerInner {
                local: crate::engine::local_raster::LocalRasterStore::default(),
                cache_dir,
                config: RwLock::new(Arc::new(config)),
                configuration_revision: AtomicU64::new(0),
                configuration_update: std::sync::Mutex::new(()),
                us3dep,
                us3dep_s3,
                glo30,
                legacy_hgt,
                prefetch: PrefetchState::new(),
            }),
        }
    }

    /// Exercised by the us3dep integration test; the app itself reaches the
    /// cache through `cached_tiles`.
    #[allow(dead_code)]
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

    pub(crate) fn activate_runtime_config(&self) {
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
    pub(crate) fn fork_for_site_scan(&self) -> Self {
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
                configuration_update: std::sync::Mutex::new(()),
                us3dep: self.inner.us3dep.fork_for_site_scan(),
                us3dep_s3: self.inner.us3dep_s3.fork_for_site_scan(),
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
                configuration_update: std::sync::Mutex::new(()),
                us3dep: self.inner.us3dep.fork_for_link_cache(budget),
                us3dep_s3: self.inner.us3dep_s3.fork_for_link_cache(budget),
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
    /// Elevation from the first enabled bare-earth local raster covering the point.
    /// The raster's own vertical offset is removed and the user's configured one
    /// applied, so editing the offset takes effect without reloading.
    fn local_elevation(&self, lat: f64, lon: f64, config: &TerrainManagerConfig) -> Option<f64> {
        config
            .local_dem_sources
            .iter()
            .filter(|s| {
                s.enabled && s.role == crate::engine::local_raster::RasterRole::BareEarthDem
            })
            .find_map(|s| {
                let raster = self.inner.local.get(s)?;
                raster
                    .elevation(lat, lon)
                    .map(|z| z - raster.source.vertical_offset_m + s.vertical_offset_m)
            })
    }
    pub fn import_legacy_bil(&self, bil_path: &PathBuf) -> bool {
        self.inner.legacy_hgt.import_legacy_bil(bil_path)
    }

    /// Worker disk/cache inspection with downloads forbidden, independent of global online state.
    /// Same source order as the blocking cascade, but local rasters are tried last when
    /// `local_dem_first` is off, and unfound points yield the fallback elevation.
    pub fn get_elevation_sample_cached_worker(&self, lat: f64, lon: f64) -> ElevationSample {
        self.cached_worker_sampler().sample(lat, lon)
    }

    pub(crate) fn cached_worker_sampler(&self) -> CachedWorkerTerrainSampler<'_> {
        CachedWorkerTerrainSampler {
            terrain: self,
            configuration_revision: self.configuration_revision(),
            config: self.config_snapshot(),
            us3dep: None,
            us3dep_s3: None,
            glo30: None,
            block: geotiff::ProfileBlock::default(),
        }
    }
    /// Elevation through the full source cascade, downloading inline if needed. Blocks
    /// on a worker; on the registered main thread it degrades to cache-only. Always
    /// returns a sample: the configured fallback elevation when nothing answers.
    pub fn get_elevation_sample_blocking(&self, lat: f64, lon: f64) -> ElevationSample {
        self.get_elevation_sample_impl(lat, lon, true)
    }

    // Only the blocking variant remains: calculations download inline, the
    // prefetcher downloads in the background, and map rendering uses the
    // cache-only path. There is deliberately no non-blocking cascade that
    // spawns downloads for arbitrary display queries — that would let the
    // visible viewport, rather than node coverage, drive downloads.
    fn get_elevation_sample_impl(
        &self,
        lat: f64,
        lon: f64,
        allow_blocking_download: bool,
    ) -> ElevationSample {
        let config = self.config_snapshot();
        // Registered rasters are warmed by restore_local_sources on a cancelable
        // worker. A missing/corrupt copy must fall through here, rather than be
        // decoded repeatedly for every profile point or Rayon coverage probe.
        if config.local_dem_first
            && let Some(z) = self.local_elevation(lat, lon, &config)
        {
            return ElevationSample {
                elevation_m: z,
                source: ElevationSource::LocalDem,
            };
        }

        let in_3dep_coverage = us3dep::Us3depProvider::is_probably_3dep_coverage(lat, lon);

        // May the S3 mirror start a (~400 MB) download for this point? Only
        // when the primary source can't produce data — never while the
        // primary is merely still downloading its own (much smaller) tile.
        let mut mirror_may_download = !config.enable_3dep;

        if config.enable_3dep && in_3dep_coverage {
            match self.inner.us3dep.load_tile_for_point_snapshot(
                lat,
                lon,
                &config,
                allow_blocking_download,
            ) {
                TileFetchResult::Ready(tile) => {
                    if let Some(z) = tile.sample(lat, lon) {
                        return ElevationSample {
                            elevation_m: z + config.three_dep_vertical_offset_m,
                            source: ElevationSource::Us3dep,
                        };
                    }
                    // NoData hole at a coverage edge.
                    mirror_may_download = true;
                }
                TileFetchResult::NoData | TileFetchResult::Failed => {
                    mirror_may_download = true;
                }
                TileFetchResult::Pending => {}
            }
        }

        if config.enable_3dep_s3_mirror && in_3dep_coverage {
            let z = if mirror_may_download {
                self.inner
                    .us3dep_s3
                    .get_elevation(lat, lon, allow_blocking_download)
            } else {
                self.inner.us3dep_s3.get_elevation_cached(lat, lon)
            };
            if let Some(z) = z {
                return ElevationSample {
                    elevation_m: z + config.three_dep_vertical_offset_m,
                    source: ElevationSource::Us3depS3,
                };
            }
        }

        if config.enable_glo30
            && let Some(z) =
                self.inner
                    .glo30
                    .get_elevation(lat, lon, &config, allow_blocking_download)
        {
            return ElevationSample {
                elevation_m: z + config.glo30_vertical_offset_m,
                source: ElevationSource::Glo30,
            };
        }

        if config.enable_legacy_skadi_fallback
            && let Some(z) =
                self.inner
                    .legacy_hgt
                    .get_elevation(lat, lon, &config, allow_blocking_download)
        {
            return ElevationSample {
                elevation_m: z,
                source: ElevationSource::LegacyHgt,
            };
        }

        if let Some(z) = self.local_elevation(lat, lon, &config) {
            return ElevationSample {
                elevation_m: z,
                source: ElevationSource::LocalDem,
            };
        }
        ElevationSample {
            elevation_m: config.fallback_elevation_m,
            source: ElevationSource::Fallback,
        }
    }

    /// Metres only; see `get_elevation_sample_blocking`.
    pub fn get_elevation_blocking(&self, lat: f64, lon: f64) -> f64 {
        self.get_elevation_sample_blocking(lat, lon).elevation_m
    }

    /// Elevation from locally available data only — RAM or on-disk tiles,
    /// never a network download. This is what map rendering (the SRTM overlay,
    /// hover readouts, node labels) uses so that panning/zooming never queues
    /// downloads for the visible area: terrain downloads are driven solely by
    /// the coverage prefetcher and explicit calculations. Missing areas read
    /// as the fallback elevation until the prefetcher fills them in.
    pub fn get_elevation_cached_only(&self, lat: f64, lon: f64) -> f64 {
        self.get_elevation_sample_cached_only(lat, lon).elevation_m
    }

    pub(crate) fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub(crate) fn has_elevation_sources(&self) -> bool {
        let config = self.config_snapshot();
        config.enable_3dep
            || config.enable_3dep_s3_mirror
            || config.enable_glo30
            || config.enable_legacy_skadi_fallback
            || config.local_dem_sources.iter().any(|source| {
                source.enabled
                    && source.role == crate::engine::local_raster::RasterRole::BareEarthDem
            })
    }

    pub(crate) fn get_elevation_sample_cached_only(&self, lat: f64, lon: f64) -> ElevationSample {
        let config = self.config_snapshot();
        self.get_elevation_cached_with(lat, lon, &config, || {
            self.local_elevation(lat, lon, &config)
        })
    }

    /// Capture on a rendering worker, once per tile. The renderer must cancel this
    /// job when source/configuration revisions change before publishing its pixels.
    pub(crate) fn cached_sampler(&self) -> CachedTerrainSampler<'_> {
        let config = self.config_snapshot();
        let local = config
            .local_dem_sources
            .iter()
            .filter(|s| {
                s.enabled && s.role == crate::engine::local_raster::RasterRole::BareEarthDem
            })
            .filter_map(|s| {
                let raster = self.inner.local.get(s)?;
                Some((raster, s.vertical_offset_m))
            })
            .collect();
        CachedTerrainSampler {
            manager: self,
            config,
            local,
        }
    }

    fn get_elevation_cached_with(
        &self,
        lat: f64,
        lon: f64,
        config: &Arc<TerrainManagerConfig>,
        local_elevation: impl Fn() -> Option<f64>,
    ) -> ElevationSample {
        let sample = |elevation_m, source| ElevationSample {
            elevation_m,
            source,
        };
        if config.local_dem_first
            && let Some(z) = local_elevation()
        {
            return sample(z, ElevationSource::LocalDem);
        }

        let in_3dep_coverage = us3dep::Us3depProvider::is_probably_3dep_coverage(lat, lon);

        if config.enable_3dep
            && in_3dep_coverage
            && let Some(z) = self
                .inner
                .us3dep
                .get_elevation_cached_snapshot(lat, lon, config)
        {
            return sample(
                z + config.three_dep_vertical_offset_m,
                ElevationSource::Us3dep,
            );
        }
        if config.enable_3dep_s3_mirror
            && in_3dep_coverage
            && let Some(z) = self.inner.us3dep_s3.get_elevation_cached(lat, lon)
        {
            return sample(
                z + config.three_dep_vertical_offset_m,
                ElevationSource::Us3depS3,
            );
        }
        if config.enable_glo30
            && let Some(z) = self.inner.glo30.get_elevation_cached(lat, lon, config)
        {
            return sample(z + config.glo30_vertical_offset_m, ElevationSource::Glo30);
        }
        if config.enable_legacy_skadi_fallback
            && let Some(z) = self.inner.legacy_hgt.get_elevation_cached(lat, lon)
        {
            return sample(z, ElevationSource::LegacyHgt);
        }
        if let Some(z) = local_elevation() {
            return sample(z, ElevationSource::LocalDem);
        }
        sample(config.fallback_elevation_m, ElevationSource::Fallback)
    }

    /// Forget a failed tile and re-download it. Non-blocking: the work runs on
    /// a background thread.
    pub fn restart_download(&self, bounds: RasterBounds, download_type: &str) {
        let manager = self.clone();
        let download_type = download_type.to_string();
        std::thread::spawn(move || {
            crate::engine::download_tracker::with_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::Retry,
                || {
                    let center_lat = (bounds.south + bounds.north) * 0.5;
                    let center_lon = (bounds.west + bounds.east) * 0.5;
                    match download_type.as_str() {
                        "3DEP" => {
                            let config = manager.config_snapshot();
                            manager
                                .inner
                                .us3dep
                                .retry_tile_blocking_snapshot(center_lat, center_lon, &config);
                        }
                        "3DEP-10m" => manager
                            .inner
                            .us3dep_s3
                            .retry_tile_blocking(center_lat, center_lon),
                        "GLO-30" => manager
                            .inner
                            .glo30
                            .retry_tile_blocking(center_lat, center_lon),
                        "SRTM" => {
                            let config = manager.config_snapshot();
                            manager
                                .inner
                                .legacy_hgt
                                .retry_tile_blocking(center_lat, center_lon, &config);
                        }
                        _ => {}
                    }
                },
            );
        });
    }

    /// Snapshot of every terrain tile this session knows about, for the map
    /// status overlay. Disabled sources are omitted.
    pub fn tile_statuses(&self) -> Vec<TerrainTileStatus> {
        let config = self.config_snapshot();
        let mut out = Vec::new();
        if config.enable_3dep {
            for (bounds, kind) in self.inner.us3dep.tile_statuses(&config) {
                out.push(TerrainTileStatus {
                    source: ElevationSource::Us3dep,
                    bounds,
                    kind,
                });
            }
        }
        if config.enable_3dep_s3_mirror {
            for (bounds, kind) in self.inner.us3dep_s3.tile_statuses() {
                out.push(TerrainTileStatus {
                    source: ElevationSource::Us3depS3,
                    bounds,
                    kind,
                });
            }
        }
        if config.enable_glo30 {
            for (bounds, kind) in self.inner.glo30.tile_statuses() {
                out.push(TerrainTileStatus {
                    source: ElevationSource::Glo30,
                    bounds,
                    kind,
                });
            }
        }
        if config.enable_legacy_skadi_fallback {
            for (bounds, kind) in self.inner.legacy_hgt.tile_statuses() {
                out.push(TerrainTileStatus {
                    source: ElevationSource::LegacyHgt,
                    bounds,
                    kind,
                });
            }
        }
        out
    }

    /// Every terrain tile in the on-disk cache, including tiles from sources
    /// the user has since disabled. Walks the filesystem, so call it off the UI
    /// thread.
    pub fn cached_tiles(&self) -> Vec<inventory::CachedTile> {
        let config = self.config_snapshot();
        inventory::scan(
            &self.inner.cache_dir,
            &inventory::MirrorPreferences {
                us3dep_s3: &config.us3dep_s3_mirrors,
                glo30: &config.glo30_mirrors,
            },
        )
    }

    /// Deletes cached tile files and drops the decoded copies that back them,
    /// so a later sample re-downloads instead of serving data the user removed.
    ///
    /// Blocking; call off the UI thread. Errors are collected rather than
    /// aborting the batch: one undeletable file (Windows refuses to unlink a
    /// file another thread has open) must not strand the rest.
    pub fn delete_cached_tiles(&self, tiles: &[inventory::CachedTile]) -> TileDeletionReport {
        let config = self.config_snapshot();
        let mut report = TileDeletionReport::default();
        for tile in tiles {
            match inventory::delete_file(tile) {
                Ok(()) => {
                    report.deleted_files += 1;
                    report.freed_bytes += tile.file_bytes;
                    match tile.source {
                        ElevationSource::Us3dep => {
                            self.inner.us3dep.forget_tile(tile.bounds, &config);
                        }
                        ElevationSource::Us3depS3 => self.inner.us3dep_s3.forget_tile(tile.bounds),
                        ElevationSource::Glo30 => self.inner.glo30.forget_tile(tile.bounds),
                        ElevationSource::LegacyHgt => {
                            self.inner.legacy_hgt.forget_tile(tile.bounds);
                        }
                        ElevationSource::LocalDem | ElevationSource::Fallback => {}
                    }
                }
                Err(error) => report.errors.push(error),
            }
        }
        report
    }

    /// Sources whose circuit breaker is currently pausing downloads, with the
    /// seconds remaining.
    pub fn circuit_breaker_status(&self) -> Vec<(&'static str, u64)> {
        let mut out = Vec::new();
        let secs = self.inner.us3dep.breaker_remaining_secs();
        if secs > 0 {
            out.push(("3DEP", secs));
        }
        let secs = self.inner.us3dep_s3.breaker_remaining_secs();
        if secs > 0 {
            out.push(("3DEP-10m", secs));
        }
        let secs = self.inner.glo30.breaker_remaining_secs();
        if secs > 0 {
            out.push(("GLO-30", secs));
        }
        let secs = self.inner.legacy_hgt.breaker_remaining_secs();
        if secs > 0 {
            out.push(("SRTM", secs));
        }
        out
    }

    /// Monotonic counter that advances whenever any provider finishes loading
    /// a tile into memory. UI consumers that cache terrain-derived results
    /// (color overlays, link evaluations) compare this across frames to know
    /// when higher-detail data has arrived and a refresh is worthwhile.
    pub fn terrain_data_version(&self) -> u64 {
        self.inner.local.revision()
            + self.inner.us3dep.ready_generation()
            + self.inner.us3dep_s3.ready_generation()
            + self.inner.glo30.ready_generation()
            + self.inner.legacy_hgt.ready_generation()
    }

    /// Reset every circuit breaker so downloads resume immediately.
    pub fn resume_downloads(&self) {
        if !self.config_snapshot().downloads_offline {
            crate::engine::download_tracker::resume_all();
        }
        self.inner.us3dep.reset_circuit_breaker();
        self.inner.us3dep_s3.reset_circuit_breaker();
        self.inner.glo30.reset_circuit_breaker();
        self.inner.legacy_hgt.reset_circuit_breaker();
    }

    pub fn pause_downloads(&self) {
        crate::engine::download_tracker::pause_all();
    }

    pub fn cancel_downloads(&self) {
        crate::engine::download_tracker::cancel_all();
    }

    /// Flips offline mode in the stored config and the process-wide download state.
    /// Like `update_config`, it is serialized with other updates and bumps the configuration
    /// revision (odd while changing, even once settled), so caches keyed on the revision do not
    /// keep results computed under the other offline setting.
    pub fn set_downloads_offline(&self, offline: bool) {
        let _update = self
            .inner
            .configuration_update
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.inner
            .configuration_revision
            .fetch_add(1, Ordering::AcqRel);
        Arc::make_mut(&mut self.inner.config.write().unwrap()).downloads_offline = offline;
        crate::engine::download_tracker::set_offline(offline);
        self.inner
            .configuration_revision
            .fetch_add(1, Ordering::Release);
    }

    pub fn download_control_state(&self) -> crate::engine::download_tracker::DownloadControlState {
        crate::engine::download_tracker::control_state()
    }

    /// Ensure every terrain tile within the given coverage discs is cached on
    /// disk, downloading missing ones in the background.
    ///
    /// `points` are (lat, lon, radius_m) discs — typically one per node. Cheap
    /// to call repeatedly: it no-ops unless the disc set changed, a cooldown
    /// has elapsed, and no pass is already running.
    pub fn prefetch_coverage_tiles(&self, points: &[(f64, f64, f64)]) {
        if points.is_empty() {
            return;
        }
        if self.download_control_state()
            == crate::engine::download_tracker::DownloadControlState::Offline
        {
            return;
        }
        let config = self.config_snapshot();
        if !config.enable_3dep && !config.enable_3dep_s3_mirror && !config.enable_glo30 {
            return;
        }

        // Signature over the (order-independent) disc set and the config knobs
        // that change which files a disc maps to.
        let signature = {
            use std::hash::{Hash, Hasher};
            let mut bits: Vec<(u64, u64, u64)> = points
                .iter()
                .map(|(lat, lon, r)| (lat.to_bits(), lon.to_bits(), r.to_bits()))
                .collect();
            bits.sort_unstable();
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            bits.hash(&mut hasher);
            config.enable_3dep.hash(&mut hasher);
            config.enable_3dep_s3_mirror.hash(&mut hasher);
            config.enable_glo30.hash(&mut hasher);
            // Target resolution also determines the derived tile grid.
            config
                .three_dep_target_resolution_m
                .to_bits()
                .hash(&mut hasher);
            hasher.finish()
        };

        use std::sync::atomic::Ordering;
        let prefetch = &self.inner.prefetch;
        if prefetch.active.swap(true, Ordering::SeqCst) {
            return; // a pass is already running
        }
        let accepted = {
            let mut last = prefetch.last_run.lock().unwrap();
            let now = std::time::Instant::now();
            let changed = last.0 != signature;
            let cooled = last
                .1
                .is_none_or(|t| now.duration_since(t) >= PREFETCH_MIN_INTERVAL);
            if changed && cooled {
                *last = (signature, Some(now));
                true
            } else {
                false
            }
        };
        if !accepted {
            prefetch.active.store(false, Ordering::SeqCst);
            return;
        }

        prefetch.done.store(0, Ordering::Relaxed);
        prefetch.total.store(0, Ordering::Relaxed);

        let manager = self.clone();
        let points = points.to_vec();
        let cancel_generation = crate::engine::download_tracker::cancel_all_generation();
        std::thread::spawn(move || {
            manager.run_prefetch(&points, &config, cancel_generation);
            manager.inner.prefetch.active.store(false, Ordering::SeqCst);
        });
    }

    /// `(tiles_done, tiles_total)` while a prefetch pass is downloading, else
    /// `None`.
    pub fn prefetch_progress(&self) -> Option<(usize, usize)> {
        use std::sync::atomic::Ordering;
        let prefetch = &self.inner.prefetch;
        if !prefetch.active.load(Ordering::Relaxed) {
            return None;
        }
        let total = prefetch.total.load(Ordering::Relaxed);
        if total == 0 {
            return None; // still enumerating, or nothing to download
        }
        Some((prefetch.done.load(Ordering::Relaxed), total))
    }

    /// Plan all dependencies before a coverage solve starts, aligned with the
    /// input discs. This worker-only scan warms and validates disk caches but
    /// starts no network acquisition. It has no automatic-prefetch tile cap.
    pub(crate) fn coverage_preparation_jobs(
        &self,
        discs: &[(f64, f64, f64)],
        cancel_flag: &AtomicU64,
        version: u64,
    ) -> Vec<Vec<CoverageTerrainJob>> {
        let config = self.config_snapshot();
        let active = || cancel_flag.load(Ordering::Relaxed) == version;
        let mut cached_jobs = std::collections::HashMap::new();
        self.coverage_dependency_jobs(discs, cancel_flag, version)
            .into_iter()
            .zip(discs)
            .map(|(mut jobs, &disc)| {
                if config.local_dem_first
                    && coverage_disc_bounds(disc)
                        .iter()
                        .all(|&region| self.local_covers_coverage_region(region, &config, &active))
                {
                    return Vec::new();
                }
                jobs.retain(|job| {
                    let bounds = if job.source == ElevationSource::Us3dep {
                        self.inner.us3dep.three_dep_bounds_for_key(job.key, &config)
                    } else {
                        coverage_unit_bounds(job.key)
                    };
                    active()
                        && !(config.local_dem_first
                            && self.local_covers_coverage_region(bounds, &config, &active))
                        && !*cached_jobs
                            .entry((*job, disc.0.to_bits(), disc.1.to_bits(), disc.2.to_bits()))
                            .or_insert_with(|| {
                                let footprint = TerrainFootprint::Circle {
                                    center: GeoPoint {
                                        lat: disc.0,
                                        lon: disc.1,
                                    },
                                    radius_m: disc.2,
                                };
                                self.coverage_job_cached_complete_for_footprint(
                                    *job,
                                    &config,
                                    &active,
                                    Some(&footprint),
                                )
                            })
                });
                jobs
            })
            .collect()
    }

    /// Full preferred-source footprints, including cached tiles. Geometry and
    /// configuration only: do not decode the entire selection to choose its order.
    pub(crate) fn coverage_dependency_jobs(
        &self,
        discs: &[(f64, f64, f64)],
        cancel_flag: &AtomicU64,
        version: u64,
    ) -> Vec<Vec<CoverageTerrainJob>> {
        let config = self.config_snapshot();
        let active = || cancel_flag.load(Ordering::Relaxed) == version;
        discs
            .iter()
            .map(|&disc| {
                let regions = coverage_disc_bounds(disc);
                if !active() || regions.is_empty() {
                    return Vec::new();
                }
                let mut jobs = std::collections::HashSet::new();
                if config.enable_3dep {
                    let degree = us3dep::Us3depProvider::effective_tile_degrees(
                        config.three_dep_target_resolution_m,
                    );
                    for covered in coverage_3dep_regions() {
                        for key in coverage_disc_tile_keys(
                            disc,
                            degree,
                            Some(covered),
                            cancel_flag,
                            version,
                        ) {
                            jobs.insert(CoverageTerrainJob::new(
                                ElevationSource::Us3dep,
                                key,
                                &config,
                            ));
                        }
                    }
                }
                for key in coverage_disc_tile_keys(disc, 1.0, None, cancel_flag, version) {
                    if !active() {
                        return Vec::new();
                    }
                    let bounds = coverage_unit_bounds(key);
                    let in_3dep = coverage_3dep_regions().iter().any(|&covered| {
                        coverage_bounds_intersection(bounds, covered)
                            .is_some_and(|region| coverage_disc_intersects_bounds(disc, region))
                    });
                    if in_3dep && !config.enable_3dep && config.enable_3dep_s3_mirror {
                        jobs.insert(CoverageTerrainJob::new(
                            ElevationSource::Us3depS3,
                            key,
                            &config,
                        ));
                    }
                    // A disc can cross a dataset boundary inside one tile. Its
                    // global part still needs a preferred global dependency.
                    let outside_3dep = coverage_outside_3dep(bounds)
                        .iter()
                        .any(|&region| coverage_disc_intersects_bounds(disc, region));
                    let global_needed = outside_3dep
                        || (in_3dep && !config.enable_3dep && !config.enable_3dep_s3_mirror);
                    if global_needed {
                        let source = if config.enable_glo30 {
                            Some(ElevationSource::Glo30)
                        } else if config.enable_legacy_skadi_fallback {
                            Some(ElevationSource::LegacyHgt)
                        } else {
                            None
                        };
                        if let Some(source) = source {
                            jobs.insert(CoverageTerrainJob::new(source, key, &config));
                        }
                    }
                }
                if !active() {
                    return Vec::new();
                }
                let mut jobs: Vec<_> = jobs.into_iter().collect();
                jobs.sort_unstable();
                jobs
            })
            .collect()
    }

    /// Conservative working set, including enabled fallbacks which a blank
    /// preferred tile could require. These are estimates, not acquisition requests.
    pub(crate) fn coverage_job_footprint(
        &self,
        job: CoverageTerrainJob,
    ) -> Vec<CoverageTerrainJob> {
        let config = self.config_snapshot();
        let bounds = if job.source == ElevationSource::Us3dep {
            self.inner.us3dep.three_dep_bounds_for_key(job.key, &config)
        } else {
            coverage_unit_bounds(job.key)
        };
        let mut footprint = vec![job];
        for source in [
            ElevationSource::Us3depS3,
            ElevationSource::Glo30,
            ElevationSource::LegacyHgt,
        ] {
            if source <= job.source || !coverage_source_enabled(source, &config) {
                continue;
            }
            for lon in bounds.west.floor() as i32..bounds.east.ceil() as i32 {
                for lat in bounds.south.floor() as i32..bounds.north.ceil() as i32 {
                    footprint.push(CoverageTerrainJob::new(source, (lon, lat), &config));
                }
            }
        }
        footprint
    }

    /// Resident metadata only. In particular, a tile on disk is not a RAM hit.
    pub(crate) fn coverage_resident_jobs(&self) -> std::collections::HashSet<CoverageTerrainJob> {
        let config = self.config_snapshot();
        let mut jobs = std::collections::HashSet::new();
        for (source, statuses) in [
            (
                ElevationSource::Us3dep,
                self.inner.us3dep.tile_statuses(&config),
            ),
            (
                ElevationSource::Us3depS3,
                self.inner.us3dep_s3.tile_statuses(),
            ),
            (ElevationSource::Glo30, self.inner.glo30.tile_statuses()),
            (
                ElevationSource::LegacyHgt,
                self.inner.legacy_hgt.tile_statuses(),
            ),
        ] {
            for (bounds, status) in statuses {
                if !matches!(status, TileStatusKind::Ready | TileStatusKind::NoData) {
                    continue;
                }
                let key = if source == ElevationSource::Us3dep {
                    self.inner.us3dep.three_dep_key(
                        (bounds.south + bounds.north) * 0.5,
                        (bounds.west + bounds.east) * 0.5,
                        &config,
                    )
                } else {
                    (bounds.west.floor() as i32, bounds.south.floor() as i32)
                };
                jobs.insert(CoverageTerrainJob::new(source, key, &config));
            }
        }
        jobs
    }

    pub(crate) fn coverage_cache_limits(&self) -> ([u64; 5], bool) {
        let config = self.config_snapshot();
        let automatic = config.automatic_tile_cache();
        let mut limits = [config.manual_cache_bytes() as u64; 5];
        if automatic {
            limits[0] = crate::engine::decoded_memory::target_bytes();
        }
        // NLCD has a separate, count-limited LRU, not a terrain byte allowance.
        limits[4] = 32;
        (limits, automatic)
    }

    /// Validate only an admitted dependency, retaining corrupt-cache repair.
    #[cfg(test)]
    pub(crate) fn prepare_coverage_dependency(&self, job: CoverageTerrainJob) {
        let config = self.config_snapshot();
        let active = || crate::engine::download_tracker::current_task_active();
        if !self.coverage_job_cached_complete(job, &config, &active) {
            self.prepare_coverage_job(job);
        }
    }

    /// Shape-aware preparation for the admitted node. Shared source acquisition
    /// remains deduplicated; requested blocks are retained in the bounded cache.
    pub(crate) fn prepare_coverage_dependency_for_disc(
        &self,
        job: CoverageTerrainJob,
        disc: (f64, f64, f64),
    ) {
        let footprint = TerrainFootprint::Circle {
            center: GeoPoint {
                lat: disc.0,
                lon: disc.1,
            },
            radius_m: disc.2,
        };
        let config = self.config_snapshot();
        let active = || crate::engine::download_tracker::current_task_active();
        if !self.coverage_job_cached_complete_for_footprint(job, &config, &active, Some(&footprint))
        {
            self.prepare_coverage_job_with_footprint(job, Some(&footprint));
        }
    }

    /// True when `job` needs no acquisition: its tile, plus any lower-priority sources
    /// that could fill its NoData pixels, are already decoded or confirmed absent.
    /// False also on cancel or on the main thread (this decodes tiles).
    #[cfg(test)]
    fn coverage_job_cached_complete(
        &self,
        job: CoverageTerrainJob,
        config: &Arc<TerrainManagerConfig>,
        active: &impl Fn() -> bool,
    ) -> bool {
        self.coverage_job_cached_complete_for_footprint(job, config, active, None)
    }

    fn coverage_job_cached_complete_for_footprint(
        &self,
        job: CoverageTerrainJob,
        config: &Arc<TerrainManagerConfig>,
        active: &impl Fn() -> bool,
        footprint: Option<&TerrainFootprint>,
    ) -> bool {
        if !active() || is_main_thread() {
            return false;
        }
        let bounds = if job.source == ElevationSource::Us3dep {
            self.inner.us3dep.three_dep_bounds_for_key(job.key, config)
        } else {
            coverage_unit_bounds(job.key)
        };
        let mut prepared = Vec::new();
        match self.load_cached_coverage_tile(job.source, job.key, config) {
            CoverageCachedTile::Ready(tile) => {
                if coverage_tile_has_complete_footprint_data(&tile, bounds, footprint, active) {
                    return true;
                }
                prepared.push(tile);
            }
            CoverageCachedTile::NoData => {}
            CoverageCachedTile::NeedsPreparation => return false,
        }
        for source in [
            ElevationSource::Us3depS3,
            ElevationSource::Glo30,
            ElevationSource::LegacyHgt,
        ] {
            if source <= job.source || !coverage_source_enabled(source, config) {
                continue;
            }
            for x in bounds.west.floor() as i32..bounds.east.ceil() as i32 {
                for y in bounds.south.floor() as i32..bounds.north.ceil() as i32 {
                    if !active() {
                        return false;
                    }
                    let key = (x, y);
                    let Some(region) =
                        coverage_bounds_intersection(bounds, coverage_unit_bounds(key))
                    else {
                        continue;
                    };
                    if (source == ElevationSource::Us3depS3
                        && !coverage_3dep_regions().iter().any(|&covered| {
                            coverage_bounds_intersection(region, covered).is_some()
                        }))
                        || prepared.iter().any(|tile| {
                            coverage_tile_has_complete_footprint_data(
                                tile, region, footprint, active,
                            )
                        })
                        || (config.local_dem_first
                            && self.local_covers_coverage_region(region, config, active))
                    {
                        continue;
                    }
                    match self.load_cached_coverage_tile(source, key, config) {
                        CoverageCachedTile::Ready(tile) => prepared.push(tile),
                        CoverageCachedTile::NoData => {}
                        CoverageCachedTile::NeedsPreparation => return false,
                    }
                }
            }
        }
        // Every applicable source is decoded or confirmed NoData. No further
        // acquisition can improve these missing pixels during this run.
        active()
    }

    /// Disk-only probe of one source tile. Legacy HGT and confirmed-ocean GLO-30
    /// tiles are returned as 1x1 stand-ins (0 m placeholder) since only their
    /// presence matters to the caller, not their pixels.
    fn load_cached_coverage_tile(
        &self,
        source: ElevationSource,
        key: (i32, i32),
        config: &Arc<TerrainManagerConfig>,
    ) -> CoverageCachedTile {
        let bounds = if source == ElevationSource::Us3dep {
            self.inner.us3dep.three_dep_bounds_for_key(key, config)
        } else {
            coverage_unit_bounds(key)
        };
        let lat = (bounds.south + bounds.north) * 0.5;
        let lon = (bounds.west + bounds.east) * 0.5;
        let was_on_disk = self.coverage_source_tile_on_disk(source, key, config);
        match source {
            ElevationSource::Us3dep => {
                let _ = self
                    .inner
                    .us3dep
                    .load_tile_cached_worker_snapshot(
                        self.inner.us3dep.three_dep_key(lat, lon, config),
                        config,
                    )
                    .and_then(|tile| tile.sample(lat, lon));
            }
            ElevationSource::Us3depS3 => {
                let _ = self.inner.us3dep_s3.get_elevation_cached_worker(lat, lon);
            }
            ElevationSource::Glo30 => {
                let _ = self.inner.glo30.get_elevation_cached_worker(lat, lon);
            }
            ElevationSource::LegacyHgt => {
                if self
                    .inner
                    .legacy_hgt
                    .get_elevation_cached_worker(lat, lon)
                    .is_some()
                {
                    // Legacy HGT is the final source, and its existing sampler
                    // returns an elevation for the entire decoded tile.
                    return CoverageCachedTile::Ready(Arc::new(TerrainTile {
                        bounds,
                        width: 1,
                        height: 1,
                        storage: crate::engine::terrain::TerrainStorage::Dense(vec![0.0]),
                    }));
                }
            }
            _ => return CoverageCachedTile::NeedsPreparation,
        }
        if was_on_disk && !self.coverage_source_tile_on_disk(source, key, config) {
            // Disk-only loaders discard corrupt files and leave a short retry
            // failure. Forget that inspection failure so the download worker
            // can repair the tile immediately.
            match source {
                ElevationSource::Us3dep => self.inner.us3dep.forget_tile(bounds, config),
                ElevationSource::Us3depS3 => self.inner.us3dep_s3.forget_tile(bounds),
                ElevationSource::Glo30 => self.inner.glo30.forget_tile(bounds),
                ElevationSource::LegacyHgt => self.inner.legacy_hgt.forget_tile(bounds),
                _ => {}
            }
            return CoverageCachedTile::NeedsPreparation;
        }
        let statuses = match source {
            ElevationSource::Us3dep => self.inner.us3dep.tile_statuses(config),
            ElevationSource::Us3depS3 => self.inner.us3dep_s3.tile_statuses(),
            ElevationSource::Glo30 => self.inner.glo30.tile_statuses(),
            ElevationSource::LegacyHgt => self.inner.legacy_hgt.tile_statuses(),
            _ => return CoverageCachedTile::NeedsPreparation,
        };
        let kind = statuses
            .into_iter()
            .find_map(|(tile_bounds, kind)| (tile_bounds == bounds).then_some(kind));
        match kind {
            Some(TileStatusKind::Ready) => {
                // The disk-only warmup populated the slot. A private canceled
                // scope also refuses network if eviction races this lookup.
                crate::engine::download_tracker::with_task_cancellation(
                    Arc::new(AtomicU64::new(0)),
                    || match self.load_coverage_preparation_tile(source, key, config) {
                        Some(tile) => CoverageCachedTile::Ready(tile),
                        None => CoverageCachedTile::NeedsPreparation,
                    },
                )
            }
            Some(TileStatusKind::NoData) => {
                if source == ElevationSource::Glo30 && config.assume_missing_glo30_tiles_are_ocean {
                    CoverageCachedTile::Ready(Arc::new(TerrainTile {
                        bounds,
                        width: 1,
                        height: 1,
                        storage: crate::engine::terrain::TerrainStorage::Dense(vec![0.0]),
                    }))
                } else {
                    CoverageCachedTile::NoData
                }
            }
            _ => CoverageCachedTile::NeedsPreparation,
        }
    }

    /// `key` is always (lon, lat); legacy HGT's own key order is (lat, lon), hence the swap.
    fn coverage_source_tile_on_disk(
        &self,
        source: ElevationSource,
        key: (i32, i32),
        config: &TerrainManagerConfig,
    ) -> bool {
        match source {
            ElevationSource::Us3dep => self.inner.us3dep.is_tile_on_disk(key, config),
            ElevationSource::Us3depS3 => self.inner.us3dep_s3.is_tile_on_disk(key),
            ElevationSource::Glo30 => self.inner.glo30.is_tile_on_disk(key),
            ElevationSource::LegacyHgt => self.inner.legacy_hgt.is_tile_on_disk((key.1, key.0)),
            _ => false,
        }
    }

    /// Releases the active-working-set grace period on a tile whose coverage
    /// node has finished solving and is not reserved by any active node.
    pub(crate) fn release_coverage_job_grace(&self, job: CoverageTerrainJob) {
        let config = self.config_snapshot();
        match job.source {
            ElevationSource::Us3dep => self.inner.us3dep.release_tile_grace(job.key, &config),
            ElevationSource::Us3depS3 => self.inner.us3dep_s3.release_tile_grace(job.key),
            ElevationSource::Glo30 => self.inner.glo30.release_tile_grace(job.key),
            ElevationSource::LegacyHgt => {
                self.inner
                    .legacy_hgt
                    .release_tile_grace((job.key.1, job.key.0));
            }
            _ => {}
        }
    }

    /// Acquire and decode a dependency, including missing-pixel fallbacks, on
    /// a download worker. Provider fetch state deduplicates shared fallback
    /// tiles. Caller-installed download context and cancellation scopes apply.
    #[cfg(test)]
    pub(crate) fn prepare_coverage_job(&self, job: CoverageTerrainJob) {
        self.prepare_coverage_job_with_footprint(job, None);
    }

    fn prepare_coverage_job_with_footprint(
        &self,
        job: CoverageTerrainJob,
        footprint: Option<&TerrainFootprint>,
    ) {
        use crate::engine::download_tracker;

        if is_main_thread() {
            return;
        }
        let config = self.config_snapshot();
        let generation = download_tracker::cancel_all_generation();
        let active = || {
            download_tracker::current_task_active()
                && download_tracker::is_cancel_generation_current(generation)
        };
        if !active()
            || !coverage_source_enabled(job.source, &config)
            || (job.source == ElevationSource::Us3dep
                && job.resolution_bits != config.three_dep_target_resolution_m.to_bits())
        {
            return;
        }
        let bounds = if job.source == ElevationSource::Us3dep {
            self.inner.us3dep.three_dep_bounds_for_key(job.key, &config)
        } else {
            coverage_unit_bounds(job.key)
        };
        if config.local_dem_first && self.local_covers_coverage_region(bounds, &config, &active) {
            return;
        }
        let mut prepared = Vec::new();
        if let Some(tile) = self.load_coverage_preparation_tile(job.source, job.key, &config) {
            if coverage_tile_has_complete_footprint_data(&tile, bounds, footprint, &active) {
                return;
            }
            prepared.push(tile);
        }
        if job.source == ElevationSource::LegacyHgt || !active() {
            return;
        }

        for source in [
            ElevationSource::Us3depS3,
            ElevationSource::Glo30,
            ElevationSource::LegacyHgt,
        ] {
            if source <= job.source || !coverage_source_enabled(source, &config) {
                continue;
            }
            let west = bounds.west.floor() as i32;
            let east = bounds.east.ceil() as i32 - 1;
            let south = bounds.south.floor() as i32;
            let north = bounds.north.ceil() as i32 - 1;
            for x in west..=east {
                for y in south..=north {
                    if !active() {
                        return;
                    }
                    let key = (x, y);
                    let Some(region) =
                        coverage_bounds_intersection(bounds, coverage_unit_bounds(key))
                    else {
                        continue;
                    };
                    if (source == ElevationSource::Us3depS3
                        && !coverage_3dep_regions().iter().any(|&covered| {
                            coverage_bounds_intersection(region, covered).is_some()
                        }))
                        || prepared.iter().any(|tile| {
                            coverage_tile_has_complete_footprint_data(
                                tile, region, footprint, &active,
                            )
                        })
                        || (config.local_dem_first
                            && self.local_covers_coverage_region(region, &config, &active))
                    {
                        continue;
                    }
                    if !active() {
                        return;
                    }
                    if let Some(tile) = self.load_coverage_preparation_tile(source, key, &config) {
                        prepared.push(tile);
                    }
                }
            }
        }
    }

    /// Blocking load (download allowed unless the task scope is canceled) of one tile,
    /// or `None` if it is not available. Legacy HGT is loaded for its cache side
    /// effect only and always returns `None`; confirmed-ocean GLO-30 becomes a 1x1
    /// zero-metre stand-in.
    fn load_coverage_preparation_tile(
        &self,
        source: ElevationSource,
        key: (i32, i32),
        config: &Arc<TerrainManagerConfig>,
    ) -> Option<Arc<TerrainTile>> {
        let result = match source {
            ElevationSource::Us3dep => self
                .inner
                .us3dep
                .load_tile_by_key_snapshot(key, config, true),
            ElevationSource::Us3depS3 => self.inner.us3dep_s3.load_tile_by_key(key, true),
            ElevationSource::Glo30 => self.inner.glo30.load_tile_by_key(key, true),
            ElevationSource::LegacyHgt => {
                let _ = self.inner.legacy_hgt.get_tile(
                    key.1 as f64 + 0.5,
                    key.0 as f64 + 0.5,
                    config,
                    true,
                );
                return None;
            }
            _ => return None,
        };
        match result {
            TileFetchResult::Ready(tile) => Some(tile),
            TileFetchResult::NoData
                if source == ElevationSource::Glo30
                    && config.assume_missing_glo30_tiles_are_ocean =>
            {
                // This is the same configured ocean fallback the solver uses.
                Some(Arc::new(TerrainTile {
                    bounds: coverage_unit_bounds(key),
                    width: 1,
                    height: 1,
                    storage: crate::engine::terrain::TerrainStorage::Dense(vec![0.0]),
                }))
            }
            _ => None,
        }
    }

    /// Whether one enabled bare-earth local raster has valid data across all of `region`.
    fn local_covers_coverage_region(
        &self,
        region: RasterBounds,
        config: &TerrainManagerConfig,
        active: &impl Fn() -> bool,
    ) -> bool {
        config.local_dem_sources.iter().any(|source| {
            source.enabled
                && source.role == crate::engine::local_raster::RasterRole::BareEarthDem
                && self.inner.local.get(source).is_some_and(|raster| {
                    coverage_tile_has_complete_data(&raster.tile, region, active)
                })
        })
    }

    /// Terrain tiles that a set of `(lat, lon, radius_m)` coverage discs
    /// touches, as `(bulk 10m, dynamic 3DEP, GLO-30)` key sets.
    ///
    /// Shared by the prefetcher and the pre-flight cache estimate so the two
    /// can never disagree about what a coverage run will need.
    fn coverage_tile_keys(
        &self,
        points: &[(f64, f64, f64)],
        config: &TerrainManagerConfig,
    ) -> CoverageTileKeys {
        use std::collections::HashSet;

        let mut bulk_keys: HashSet<(i32, i32)> = HashSet::new();
        let mut dep_keys: HashSet<(i32, i32)> = HashSet::new();
        let mut glo_keys: HashSet<(i32, i32)> = HashSet::new();

        for &(lat, lon, radius_m) in points {
            let dlat = radius_m / 111_320.0;
            let dlon = radius_m / (111_320.0 * lat.to_radians().cos().abs().max(0.1));

            // 1° cells the disc touches: the S3 bulk mirror for US cells,
            // GLO-30 for the rest (or for US too when both 3DEP sources are
            // disabled).
            {
                let kx0 = (lon - dlon).floor() as i32;
                let kx1 = (lon + dlon).floor() as i32;
                let ky0 = (lat - dlat).floor() as i32;
                let ky1 = (lat + dlat).floor() as i32;
                for kx in kx0..=kx1 {
                    for ky in ky0..=ky1 {
                        let nearest_lat = lat.clamp(ky as f64, (ky + 1) as f64);
                        let nearest_lon = lon.clamp(kx as f64, (kx + 1) as f64);
                        if haversine_distance_m(lat, lon, nearest_lat, nearest_lon) > radius_m {
                            continue;
                        }
                        let us = us3dep::Us3depProvider::is_probably_3dep_coverage(
                            ky as f64 + 0.5,
                            kx as f64 + 0.5,
                        );
                        if us {
                            if config.enable_3dep_s3_mirror {
                                bulk_keys.insert((kx, ky));
                            } else if !config.enable_3dep && config.enable_glo30 {
                                glo_keys.insert((kx, ky));
                            }
                        } else if config.enable_glo30 {
                            glo_keys.insert((kx, ky));
                        }
                    }
                }
            }

            // Fine-grained exportImage tiles over the same disc.
            if config.enable_3dep {
                let deg = us3dep::Us3depProvider::effective_tile_degrees(
                    config.three_dep_target_resolution_m,
                );
                let kx0 = ((lon - dlon) / deg).floor() as i32;
                let kx1 = ((lon + dlon) / deg).floor() as i32;
                let ky0 = ((lat - dlat) / deg).floor() as i32;
                let ky1 = ((lat + dlat) / deg).floor() as i32;
                for kx in kx0..=kx1 {
                    for ky in ky0..=ky1 {
                        let b = self.inner.us3dep.three_dep_bounds_for_key((kx, ky), config);
                        let nearest_lat = lat.clamp(b.south, b.north);
                        let nearest_lon = lon.clamp(b.west, b.east);
                        if haversine_distance_m(lat, lon, nearest_lat, nearest_lon) > radius_m {
                            continue;
                        }
                        let center_lat = (b.south + b.north) * 0.5;
                        let center_lon = (b.west + b.east) * 0.5;
                        if us3dep::Us3depProvider::is_probably_3dep_coverage(center_lat, center_lon)
                        {
                            dep_keys.insert((kx, ky));
                        }
                    }
                }
            }
        }

        CoverageTileKeys {
            bulk: bulk_keys,
            dep: dep_keys,
            glo: glo_keys,
        }
    }

    /// How much decoded terrain a coverage run must hold at once, against the
    /// per-source cache budget it will be held in.
    ///
    /// Sizes are nominal per-tile figures rather than measurements: the point
    /// is to catch a request that cannot fit before it starts, not to predict
    /// bytes exactly.
    pub fn coverage_cache_estimate(&self, points: &[(f64, f64, f64)]) -> CoverageCacheEstimate {
        let config = self.config_snapshot();
        let budget_bytes = if config.automatic_tile_cache() {
            crate::engine::decoded_memory::target_bytes().min(usize::MAX as u64) as usize
        } else {
            config.manual_cache_bytes()
        };
        let required_bytes = self.coverage_required_bytes(points, &config);

        // Largest uniform radius that fits, found by bisection. Only meaningful
        // when the request is actually over budget.
        let fitted_radius_m = if required_bytes > budget_bytes {
            let mut low = 0.0f64;
            let mut high = points
                .iter()
                .map(|&(_, _, r)| r)
                .fold(0.0f64, f64::max)
                .max(0.0);
            // Clamp rather than assign: a node whose range is already below the
            // candidate must not be widened by "shrink to fit".
            let fits = |radius: f64, this: &Self| {
                let clamped: Vec<(f64, f64, f64)> = points
                    .iter()
                    .map(|&(lat, lon, r)| (lat, lon, r.min(radius)))
                    .collect();
                this.coverage_required_bytes(&clamped, &config) <= budget_bytes
            };
            for _ in 0..24 {
                let mid = (low + high) * 0.5;
                if fits(mid, self) {
                    low = mid;
                } else {
                    high = mid;
                }
            }
            // `low` is the largest probed radius known to fit; zero means even
            // a single tile is bigger than the budget.
            if low > 0.0 { Some(low) } else { None }
        } else {
            None
        };

        CoverageCacheEstimate {
            required_bytes,
            budget_bytes,
            fitted_radius_m,
        }
    }

    /// Nominal decoded size of every tile the discs touch, summed over the three sources.
    fn coverage_required_bytes(
        &self,
        points: &[(f64, f64, f64)],
        config: &TerrainManagerConfig,
    ) -> usize {
        let keys = self.coverage_tile_keys(points, config);
        keys.bulk.len() * us3dep_s3::NOMINAL_TILE_DECODED_BYTES
            + keys.dep.len() * us3dep::nominal_tile_decoded_bytes()
            + keys.glo.len() * glo30::NOMINAL_TILE_DECODED_BYTES
    }

    /// Body of one prefetch pass; blocks until its workers finish. Stops early when the
    /// global download-cancel generation moves past `cancel_generation`.
    fn run_prefetch(
        &self,
        points: &[(f64, f64, f64)],
        config: &Arc<TerrainManagerConfig>,
        cancel_generation: u64,
    ) {
        use std::sync::atomic::Ordering;

        let CoverageTileKeys {
            bulk: bulk_keys,
            dep: dep_keys,
            glo: glo_keys,
        } = self.coverage_tile_keys(points, config);

        // Distance from the nearest node to the closest point of a tile —
        // used to strongly prioritize tiles near nodes, so an accidental
        // huge coverage set downloads the useful (near-node) tiles first and
        // drops the far ones at the cap.
        let nearest_node_dist = |bounds: RasterBounds| -> f64 {
            points
                .iter()
                .map(|&(lat, lon, _)| {
                    let nlat = lat.clamp(bounds.south, bounds.north);
                    let nlon = lon.clamp(bounds.west, bounds.east);
                    haversine_distance_m(lat, lon, nlat, nlon)
                })
                .fold(f64::INFINITY, f64::min)
        };

        // Only tiles that aren't on disk yet: prefetching must not churn
        // memory by decoding tiles that are already cached locally. Each job
        // carries (distance, source rank) so the queue drains nearest-first,
        // with bulk mirror tiles winning ties at a given locality (one covers
        // as much ground as ~400 dynamic tiles, so the area becomes usable at
        // 10 m fastest).
        let mut ranked: Vec<(f64, u8, PrefetchJob)> = Vec::new();
        for key in bulk_keys {
            if !self.inner.us3dep_s3.is_tile_on_disk(key) {
                let d = nearest_node_dist(RasterBounds {
                    west: key.0 as f64,
                    south: key.1 as f64,
                    east: key.0 as f64 + 1.0,
                    north: key.1 as f64 + 1.0,
                });
                ranked.push((d, 0, PrefetchJob::Bulk10m(key)));
            }
        }
        for key in dep_keys {
            if !self.inner.us3dep.is_tile_on_disk(key, config) {
                let d = nearest_node_dist(self.inner.us3dep.three_dep_bounds_for_key(key, config));
                ranked.push((d, 1, PrefetchJob::ThreeDep(key)));
            }
        }
        for key in glo_keys {
            if !self.inner.glo30.is_tile_on_disk(key) {
                let d = nearest_node_dist(RasterBounds {
                    west: key.0 as f64,
                    south: key.1 as f64,
                    east: key.0 as f64 + 1.0,
                    north: key.1 as f64 + 1.0,
                });
                ranked.push((d, 2, PrefetchJob::Glo30(key)));
            }
        }
        if ranked.is_empty() {
            eprintln!(
                "[Terrain] Coverage prefetch: all tiles within range of {} nodes are already cached",
                points.len()
            );
            return;
        }
        ranked.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.1.cmp(&b.1))
        });
        if ranked.len() > MAX_PREFETCH_TILES_PER_RUN {
            eprintln!(
                "[Terrain] Coverage prefetch wants {} tiles; capping this pass at the {} nearest to nodes",
                ranked.len(),
                MAX_PREFETCH_TILES_PER_RUN
            );
            ranked.truncate(MAX_PREFETCH_TILES_PER_RUN);
        }

        let jobs: std::collections::VecDeque<PrefetchJob> =
            ranked.into_iter().map(|(_, _, job)| job).collect();
        eprintln!(
            "[Terrain] Prefetching {} terrain tiles covering {} node coverage discs...",
            jobs.len(),
            points.len()
        );
        self.inner
            .prefetch
            .total
            .store(jobs.len(), Ordering::Relaxed);

        let queue = Arc::new(std::sync::Mutex::new(jobs));
        let mut handles = Vec::new();
        for _ in 0..PREFETCH_WORKERS {
            let manager = self.clone();
            let queue = queue.clone();
            let config = config.clone();
            handles.push(std::thread::spawn(move || {
                loop {
                    if !crate::engine::download_tracker::is_cancel_generation_current(
                        cancel_generation,
                    ) {
                        break;
                    }
                    let job = queue.lock().unwrap().pop_front();
                    let Some(job) = job else { break };
                    // Logged so a stalled pass can be traced to the tile it is stuck on.
                    let label = match job {
                        PrefetchJob::Bulk10m(k) => format!("10m S3 {k:?}"),
                        PrefetchJob::ThreeDep(k) => format!("3DEP {k:?}"),
                        PrefetchJob::Glo30(k) => format!("GLO-30 {k:?}"),
                        PrefetchJob::LegacyHgt(k) => format!("legacy HGT {k:?}"),
                    };
                    let started = std::time::Instant::now();
                    eprintln!("[Terrain] Prefetch job started: {label}");
                    crate::engine::download_tracker::with_download_trigger(
                        crate::engine::download_tracker::DownloadTrigger::AutomaticNodePrefetch,
                        || manager.run_job(job, &config),
                    );
                    eprintln!(
                        "[Terrain] Prefetch job finished: {label} ({} ms)",
                        started.elapsed().as_millis()
                    );
                    manager.inner.prefetch.done.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
        for handle in handles {
            let _ = handle.join();
        }
        eprintln!(
            "[Terrain] Coverage prefetch pass complete ({} tiles)",
            self.inner.prefetch.total.load(Ordering::Relaxed)
        );
    }

    /// Blocking fetch of one prefetch job's tile (disk cache or download).
    fn run_job(&self, job: PrefetchJob, config: &Arc<TerrainManagerConfig>) {
        match job {
            PrefetchJob::Bulk10m(key) => {
                let _ = self.inner.us3dep_s3.load_tile_by_key(key, true);
            }
            PrefetchJob::ThreeDep(key) => {
                let _ = self
                    .inner
                    .us3dep
                    .load_tile_by_key_snapshot(key, config, true);
            }
            PrefetchJob::Glo30(key) => {
                let _ = self.inner.glo30.load_tile_by_key(key, true);
            }
            PrefetchJob::LegacyHgt(key) => {
                let _ = self.inner.legacy_hgt.load_tile_by_key(key, config, true);
            }
        }
    }

    /// Missing-tile jobs (nearest the rectangle's centre first, capped at
    /// `MAX_AREA_TILES`) plus a per-resolution count. `None` means canceled, i.e.
    /// `cancel_flag` no longer equals `active_version`.
    fn site_finder_jobs(
        &self,
        bounds: RasterBounds,
        config: &TerrainManagerConfig,
        cancel_flag: Option<&std::sync::atomic::AtomicU64>,
        active_version: u64,
    ) -> Option<(Vec<PrefetchJob>, TerrainRequestEstimate)> {
        use std::sync::atomic::Ordering;

        let canceled =
            || cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed) != active_version);
        let west = bounds.west.min(bounds.east).clamp(-180.0, 180.0);
        let east = bounds.west.max(bounds.east).clamp(-180.0, 180.0);
        let south = bounds.south.min(bounds.north).clamp(-90.0, 90.0);
        let north = bounds.south.max(bounds.north).clamp(-90.0, 90.0);
        let center_lat = (south + north) * 0.5;
        let center_lon = (west + east) * 0.5;
        let cell_bounds = |key: (i32, i32)| RasterBounds {
            west: key.0 as f64,
            south: key.1 as f64,
            east: key.0 as f64 + 1.0,
            north: key.1 as f64 + 1.0,
        };
        let distance_to_center = |tile: RasterBounds| {
            let nearest_lat = center_lat.clamp(tile.south, tile.north);
            let nearest_lon = center_lon.clamp(tile.west, tile.east);
            haversine_distance_m(center_lat, center_lon, nearest_lat, nearest_lon)
        };

        let mut ranked = Vec::new();

        // Site Finder follows the same preferred-source cascade as blocking
        // profile sampling. Only the source expected to answer for a location
        // is counted; fallback sources are requested later only if it fails.
        for lon_key in west.floor() as i32..=east.floor() as i32 {
            for lat_key in south.floor() as i32..=north.floor() as i32 {
                if canceled() {
                    return None;
                }
                let key = (lon_key, lat_key);
                let in_3dep_coverage = us3dep::Us3depProvider::is_probably_3dep_coverage(
                    lat_key as f64 + 0.5,
                    lon_key as f64 + 0.5,
                );
                let job = if in_3dep_coverage && config.enable_3dep {
                    None // Fine dynamic tiles are enumerated below.
                } else if in_3dep_coverage && config.enable_3dep_s3_mirror {
                    (!self.inner.us3dep_s3.is_tile_on_disk(key))
                        .then_some(PrefetchJob::Bulk10m(key))
                } else if config.enable_glo30 {
                    (!self.inner.glo30.is_tile_on_disk(key)).then_some(PrefetchJob::Glo30(key))
                } else if config.enable_legacy_skadi_fallback {
                    let legacy_key = (lat_key, lon_key);
                    (!self.inner.legacy_hgt.is_tile_on_disk(legacy_key))
                        .then_some(PrefetchJob::LegacyHgt(legacy_key))
                } else {
                    None
                };
                if let Some(job) = job {
                    ranked.push((distance_to_center(cell_bounds(key)), job));
                }
            }
        }

        let mut extent_capped = false;
        if config.enable_3dep {
            let tile_degrees = us3dep::Us3depProvider::effective_tile_degrees(
                config.three_dep_target_resolution_m,
            );
            let mut lon_start = (west / tile_degrees).floor() as i32;
            let mut lon_end = (east / tile_degrees).floor() as i32;
            let mut lat_start = (south / tile_degrees).floor() as i32;
            let mut lat_end = (north / tile_degrees).floor() as i32;
            let lon_count = i64::from(lon_end) - i64::from(lon_start) + 1;
            let lat_count = i64::from(lat_end) - i64::from(lat_start) + 1;
            let candidate_count = lon_count.saturating_mul(lat_count);
            if candidate_count > MAX_AREA_TILES as i64 {
                // Avoid walking millions of fine-grid cells for an already
                // impractically large scan. Keep the nearest rectangular
                // subset; the estimate clearly reports that it was capped.
                let scale = (MAX_AREA_TILES as f64 / candidate_count as f64).sqrt();
                let keep_lon = ((lon_count as f64 * scale).floor() as i64).max(1);
                let keep_lat = ((lat_count as f64 * scale).floor() as i64).max(1);
                let center_lon_key = (center_lon / tile_degrees).floor() as i32;
                let center_lat_key = (center_lat / tile_degrees).floor() as i32;
                lon_start = lon_start.max(center_lon_key - (keep_lon / 2) as i32);
                lon_end = lon_end.min(lon_start + keep_lon as i32 - 1);
                lat_start = lat_start.max(center_lat_key - (keep_lat / 2) as i32);
                lat_end = lat_end.min(lat_start + keep_lat as i32 - 1);
                extent_capped = true;
            }
            for lon_key in lon_start..=lon_end {
                for lat_key in lat_start..=lat_end {
                    if canceled() {
                        return None;
                    }
                    let key = (lon_key, lat_key);
                    let tile = self.inner.us3dep.three_dep_bounds_for_key(key, config);
                    let tile_lat = (tile.south + tile.north) * 0.5;
                    let tile_lon = (tile.west + tile.east) * 0.5;
                    if us3dep::Us3depProvider::is_probably_3dep_coverage(tile_lat, tile_lon)
                        && !self.inner.us3dep.is_tile_on_disk(key, config)
                    {
                        ranked.push((distance_to_center(tile), PrefetchJob::ThreeDep(key)));
                    }
                }
            }
        }

        ranked.sort_by(|left, right| {
            left.0
                .partial_cmp(&right.0)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let capped = extent_capped || ranked.len() > MAX_AREA_TILES;
        ranked.truncate(MAX_AREA_TILES);
        let jobs = ranked.into_iter().map(|(_, job)| job).collect::<Vec<_>>();

        let mut counts = std::collections::HashMap::<u64, (f64, usize)>::new();
        for job in &jobs {
            let resolution_m = match job {
                PrefetchJob::ThreeDep(_) => config.three_dep_target_resolution_m,
                PrefetchJob::Bulk10m(_) => 10.0,
                PrefetchJob::Glo30(_) | PrefetchJob::LegacyHgt(_) => 30.0,
            };
            counts
                .entry(resolution_m.to_bits())
                .and_modify(|(_, count)| *count += 1)
                .or_insert((resolution_m, 1));
        }
        let mut requirements = counts
            .into_values()
            .map(|(resolution_m, count)| TerrainResolutionRequirement {
                resolution_m,
                count,
            })
            .collect::<Vec<_>>();
        requirements.sort_by(|left, right| {
            left.resolution_m
                .partial_cmp(&right.resolution_m)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        Some((
            jobs,
            TerrainRequestEstimate {
                requirements,
                capped,
            },
        ))
    }

    #[cfg(test)]
    pub fn estimate_site_finder_terrain(&self, bounds: RasterBounds) -> TerrainRequestEstimate {
        let config = self.config_snapshot();
        self.site_finder_jobs(bounds, &config, None, 0)
            .map(|(_, estimate)| estimate)
            .unwrap_or_default()
    }

    /// Estimate of the tiles Site Finder would download for `bounds`, `None` if
    /// canceled. Checks the disk only; starts no downloads.
    pub fn estimate_site_finder_terrain_cancellable(
        &self,
        bounds: RasterBounds,
        cancel_flag: &std::sync::atomic::AtomicU64,
        active_version: u64,
    ) -> Option<TerrainRequestEstimate> {
        let config = self.config_snapshot();
        self.site_finder_jobs(bounds, &config, Some(cancel_flag), active_version)
            .map(|(_, estimate)| estimate)
    }

    /// Downloads the missing tiles for `bounds` and blocks until done or canceled
    /// (worker thread only). `on_estimate` fires once, before any download starts.
    pub fn prepare_site_finder_terrain(
        &self,
        bounds: RasterBounds,
        cancel_flag: &Arc<std::sync::atomic::AtomicU64>,
        active_version: u64,
        on_estimate: impl FnOnce(&TerrainRequestEstimate),
    ) -> TerrainRequestEstimate {
        use std::sync::atomic::Ordering;

        let config = self.config_snapshot();
        let Some((jobs, estimate)) =
            self.site_finder_jobs(bounds, &config, Some(cancel_flag), active_version)
        else {
            return TerrainRequestEstimate::default();
        };
        on_estimate(&estimate);
        if jobs.is_empty() {
            return estimate;
        }

        let queue = Arc::new(std::sync::Mutex::new(
            jobs.into_iter().collect::<std::collections::VecDeque<_>>(),
        ));
        let mut workers = Vec::new();
        for _ in 0..PREFETCH_WORKERS {
            let manager = self.clone();
            let queue = queue.clone();
            let config = config.clone();
            let cancel_flag = cancel_flag.clone();
            workers.push(std::thread::spawn(move || {
                loop {
                    if cancel_flag.load(Ordering::Relaxed) != active_version {
                        break;
                    }
                    let Some(job) = queue.lock().unwrap().pop_front() else {
                        break;
                    };
                    crate::engine::download_tracker::with_download_trigger(
                        crate::engine::download_tracker::DownloadTrigger::SiteFinder,
                        || manager.run_job(job, &config),
                    );
                }
            }));
        }
        for worker in workers {
            let _ = worker.join();
        }
        estimate
    }

    /// Enumerate the not-yet-cached terrain tiles intersecting an arbitrary
    /// rectangle, ordered nearest-to-center first. Returns the ordered jobs
    /// plus whether the set was truncated at `MAX_AREA_TILES`.
    fn enumerate_area_jobs(
        &self,
        bounds: RasterBounds,
        config: &TerrainManagerConfig,
    ) -> (Vec<PrefetchJob>, bool) {
        use std::collections::HashSet;

        let west = bounds.west.min(bounds.east).clamp(-180.0, 180.0);
        let east = bounds.west.max(bounds.east).clamp(-180.0, 180.0);
        let south = bounds.south.min(bounds.north).clamp(-90.0, 90.0);
        let north = bounds.south.max(bounds.north).clamp(-90.0, 90.0);
        let center_lat = (south + north) * 0.5;
        let center_lon = (west + east) * 0.5;

        let mut bulk_keys: HashSet<(i32, i32)> = HashSet::new();
        let mut dep_keys: HashSet<(i32, i32)> = HashSet::new();
        let mut glo_keys: HashSet<(i32, i32)> = HashSet::new();

        // 1° cells intersecting the rect: bulk mirror for US, GLO-30 elsewhere.
        for kx in west.floor() as i32..=east.floor() as i32 {
            for ky in south.floor() as i32..=north.floor() as i32 {
                let us = us3dep::Us3depProvider::is_probably_3dep_coverage(
                    ky as f64 + 0.5,
                    kx as f64 + 0.5,
                );
                if us {
                    if config.enable_3dep_s3_mirror {
                        bulk_keys.insert((kx, ky));
                    } else if !config.enable_3dep && config.enable_glo30 {
                        glo_keys.insert((kx, ky));
                    }
                } else if config.enable_glo30 {
                    glo_keys.insert((kx, ky));
                }
            }
        }

        // Fine-grained exportImage tiles intersecting the rect.
        if config.enable_3dep {
            let deg = us3dep::Us3depProvider::effective_tile_degrees(
                config.three_dep_target_resolution_m,
            );
            let kx0 = (west / deg).floor() as i32;
            let kx1 = (east / deg).floor() as i32;
            let ky0 = (south / deg).floor() as i32;
            let ky1 = (north / deg).floor() as i32;
            for kx in kx0..=kx1 {
                for ky in ky0..=ky1 {
                    let b = self.inner.us3dep.three_dep_bounds_for_key((kx, ky), config);
                    let cl = (b.south + b.north) * 0.5;
                    let cn = (b.west + b.east) * 0.5;
                    if us3dep::Us3depProvider::is_probably_3dep_coverage(cl, cn) {
                        dep_keys.insert((kx, ky));
                    }
                }
            }
        }

        let dist_to_center = |b: RasterBounds| -> f64 {
            let nlat = center_lat.clamp(b.south, b.north);
            let nlon = center_lon.clamp(b.west, b.east);
            haversine_distance_m(center_lat, center_lon, nlat, nlon)
        };
        let cell_bounds = |key: (i32, i32)| RasterBounds {
            west: key.0 as f64,
            south: key.1 as f64,
            east: key.0 as f64 + 1.0,
            north: key.1 as f64 + 1.0,
        };

        let mut ranked: Vec<(f64, u8, PrefetchJob)> = Vec::new();
        for key in bulk_keys {
            if !self.inner.us3dep_s3.is_tile_on_disk(key) {
                ranked.push((
                    dist_to_center(cell_bounds(key)),
                    0,
                    PrefetchJob::Bulk10m(key),
                ));
            }
        }
        for key in dep_keys {
            if !self.inner.us3dep.is_tile_on_disk(key, config) {
                let d = dist_to_center(self.inner.us3dep.three_dep_bounds_for_key(key, config));
                ranked.push((d, 1, PrefetchJob::ThreeDep(key)));
            }
        }
        for key in glo_keys {
            if !self.inner.glo30.is_tile_on_disk(key) {
                ranked.push((dist_to_center(cell_bounds(key)), 2, PrefetchJob::Glo30(key)));
            }
        }
        ranked.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.1.cmp(&b.1))
        });

        let truncated = ranked.len() > MAX_AREA_TILES;
        ranked.truncate(MAX_AREA_TILES);
        (ranked.into_iter().map(|(_, _, j)| j).collect(), truncated)
    }

    /// How many not-yet-cached tiles a "download visible area" request would
    /// fetch for `bounds`, and whether that count was capped at
    /// `MAX_AREA_TILES` (meaning the area is too large to grab in one pass).
    pub fn count_area_missing_tiles(&self, bounds: RasterBounds) -> (usize, bool) {
        let (missing, capped, _) = self.inspect_area_tiles(bounds);
        (missing, capped)
    }

    /// The third field distinguishes an empty provider plan from an all-cached plan.
    pub(crate) fn inspect_area_tiles(&self, bounds: RasterBounds) -> (usize, bool, bool) {
        let config = self.config_snapshot();
        let west = bounds.west.min(bounds.east).clamp(-180.0, 180.0);
        let east = bounds.west.max(bounds.east).clamp(-180.0, 180.0);
        let south = bounds.south.min(bounds.north).clamp(-90.0, 90.0);
        let north = bounds.south.max(bounds.north).clamp(-90.0, 90.0);
        let mut missing = 0usize;
        let mut applicable = false;

        // Count directly and stop once the UI-facing cap is exceeded. The
        // previous implementation built and sorted every candidate job just
        // to obtain a count; a multi-state 3DEP view can contain millions of
        // fine-grid candidates.
        for kx in west.floor() as i32..=east.floor() as i32 {
            for ky in south.floor() as i32..=north.floor() as i32 {
                let us = us3dep::Us3depProvider::is_probably_3dep_coverage(
                    ky as f64 + 0.5,
                    kx as f64 + 0.5,
                );
                let tile_is_missing = if us {
                    if config.enable_3dep_s3_mirror {
                        Some(!self.inner.us3dep_s3.is_tile_on_disk((kx, ky)))
                    } else if !config.enable_3dep && config.enable_glo30 {
                        Some(!self.inner.glo30.is_tile_on_disk((kx, ky)))
                    } else {
                        None
                    }
                } else if config.enable_glo30 {
                    Some(!self.inner.glo30.is_tile_on_disk((kx, ky)))
                } else {
                    None
                };
                if let Some(tile_is_missing) = tile_is_missing {
                    applicable = true;
                    missing += usize::from(tile_is_missing);
                    if missing > MAX_AREA_TILES {
                        return (MAX_AREA_TILES, true, true);
                    }
                }
            }
        }

        if config.enable_3dep {
            let deg = us3dep::Us3depProvider::effective_tile_degrees(
                config.three_dep_target_resolution_m,
            );
            let kx0 = (west / deg).floor() as i32;
            let kx1 = (east / deg).floor() as i32;
            let ky0 = (south / deg).floor() as i32;
            let ky1 = (north / deg).floor() as i32;
            for kx in kx0..=kx1 {
                for ky in ky0..=ky1 {
                    let key = (kx, ky);
                    let tile_bounds = self.inner.us3dep.three_dep_bounds_for_key(key, &config);
                    let center_lat = (tile_bounds.south + tile_bounds.north) * 0.5;
                    let center_lon = (tile_bounds.west + tile_bounds.east) * 0.5;
                    if us3dep::Us3depProvider::is_probably_3dep_coverage(center_lat, center_lon) {
                        applicable = true;
                        missing += usize::from(!self.inner.us3dep.is_tile_on_disk(key, &config));
                        if missing > MAX_AREA_TILES {
                            return (MAX_AREA_TILES, true, true);
                        }
                    }
                }
            }
        }

        (missing, false, applicable)
    }

    /// Force a download of every not-yet-cached terrain tile in `bounds`,
    /// regardless of node coverage. Resets circuit breakers and clears
    /// transient failures first so a prior hiccup can't suppress the fetch.
    /// Non-blocking: work runs on a background worker pool and shows up in the
    /// downloads window.
    pub fn prefetch_area(&self, bounds: RasterBounds) {
        let manager = self.clone();
        let cancel_generation = crate::engine::download_tracker::cancel_all_generation();
        std::thread::spawn(move || {
            let config = manager.config_snapshot();
            manager.clear_failed_downloads();

            let (jobs, truncated) = manager.enumerate_area_jobs(bounds, &config);
            if jobs.is_empty() {
                eprintln!(
                    "[Terrain] Area download: all tiles in the visible area are already cached"
                );
                return;
            }
            eprintln!(
                "[Terrain] Area download: fetching {} terrain tiles for the visible area{}...",
                jobs.len(),
                if truncated {
                    format!(" (capped at {})", MAX_AREA_TILES)
                } else {
                    String::new()
                }
            );

            let queue = Arc::new(std::sync::Mutex::new(
                jobs.into_iter().collect::<std::collections::VecDeque<_>>(),
            ));
            let mut handles = Vec::new();
            for _ in 0..PREFETCH_WORKERS {
                let manager = manager.clone();
                let queue = queue.clone();
                let config = config.clone();
                handles.push(std::thread::spawn(move || {
                    loop {
                        if !crate::engine::download_tracker::is_cancel_generation_current(
                            cancel_generation,
                        ) {
                            break;
                        }
                        let job = queue.lock().unwrap().pop_front();
                        let Some(job) = job else { break };
                        crate::engine::download_tracker::with_download_trigger(
                            crate::engine::download_tracker::DownloadTrigger::UserRequestedArea,
                            || manager.run_job(job, &config),
                        );
                    }
                }));
            }
            for handle in handles {
                let _ = handle.join();
            }
            eprintln!("[Terrain] Area download complete");
        });
    }

    /// Clear transient-failure entries and circuit breakers across all sources
    /// so an explicit area download can re-attempt immediately.
    pub fn clear_failed_downloads(&self) {
        self.inner.us3dep.clear_failed();
        self.inner.us3dep.reset_circuit_breaker();
        self.inner.us3dep_s3.clear_failed();
        self.inner.us3dep_s3.reset_circuit_breaker();
        self.inner.glo30.clear_failed();
        self.inner.glo30.reset_circuit_breaker();
        self.inner.legacy_hgt.clear_failed();
        self.inner.legacy_hgt.reset_circuit_breaker();
    }

    // Endpoints and cancellation generation stay explicit at this boundary;
    // callers frequently mix synchronous and cancellable profile requests.
    /// Elevations in metres at `points` evenly spaced positions along the straight
    /// lat/lon line (not a great circle) from the first to the second endpoint,
    /// inclusive. Returns an empty vec if canceled (checked every 10 points), i.e.
    /// when `cancel_flag` no longer equals `active_version`. Blocking; worker only.
    #[allow(clippy::too_many_arguments)]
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
            let lat = lat1 + (lat2 - lat1) * t;
            let lon = lon1 + (lon2 - lon1) * t;
            profile.push(self.get_elevation_blocking(lat, lon));
        }
        profile
    }

    /// Like `generate_profile`, but keeps which source answered each point.
    #[allow(clippy::too_many_arguments)]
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
            let lat = lat1 + (lat2 - lat1) * t;
            let lon = lon1 + (lon2 - lon1) * t;
            profile.push(self.get_elevation_sample_blocking(lat, lon));
        }
        profile
    }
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
fn coverage_disc_bounds((lat, lon, radius_m): (f64, f64, f64)) -> Vec<RasterBounds> {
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
    if samples.is_empty() {
        return "Unknown".to_string();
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
            ElevationSource::Glo30 => "Copernicus GLO-30 (~30m)".to_string(),
            ElevationSource::LegacyHgt => "Legacy SRTM (~30m)".to_string(),
            ElevationSource::Fallback => "Fallback".to_string(),
        };
        parts.push(format!("{} ({:.0}%)", name, pct));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preparation_manager(root: &Path, dynamic: bool) -> TerrainManager {
        TerrainManager::with_config_prepared(
            Some(root.to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: dynamic,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        )
    }

    fn write_preparation_tile(path: &Path, bounds: RasterBounds, pixels: [f32; 4]) {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        use tiff::tags::Tag;

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = std::fs::File::create(path).unwrap();
        let mut encoder = TiffEncoder::new(&mut file).unwrap();
        let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
        image
            .encoder()
            .write_tag(
                Tag::ModelPixelScaleTag,
                &[
                    bounds.width_degrees() / 2.0,
                    bounds.height_degrees() / 2.0,
                    0.0,
                ][..],
            )
            .unwrap();
        image
            .encoder()
            .write_tag(
                Tag::ModelTiepointTag,
                &[0.0, 0.0, 0.0, bounds.west, bounds.north, 0.0][..],
            )
            .unwrap();
        image.write_data(&pixels).unwrap();
    }

    fn write_dynamic_preparation_tile(terrain: &TerrainManager, pixels: [f32; 4]) {
        let config = terrain.config();
        let key = terrain.inner.us3dep.three_dep_key(47.61, -122.33, &config);
        let b = terrain.inner.us3dep.three_dep_bounds_for_key(key, &config);
        write_preparation_tile(
            &terrain.cache_dir().join("3dep").join(format!(
                "3dep_v2_{:.5}_{:.5}_{:.5}_{:.5}.tif",
                b.west, b.south, b.east, b.north
            )),
            b,
            pixels,
        );
    }

    fn dynamic_preparation_job(terrain: &TerrainManager) -> CoverageTerrainJob {
        let config = terrain.config();
        CoverageTerrainJob::new(
            ElevationSource::Us3dep,
            terrain.inner.us3dep.three_dep_key(47.61, -122.33, &config),
            &config,
        )
    }

    #[test]
    fn link_workers_honor_the_configured_manual_cache_allowance() {
        let root = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().to_path_buf()),
            TerrainManagerConfig {
                tile_cache_budget_mb: 30_000,
                tile_cache_auto: Some(false),
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        );
        let worker = terrain.fork_for_link_cache();
        assert_eq!(
            worker.config().tile_cache_budget_mb,
            30_000,
            "link processing must not silently replace the user's cache allowance with 2 GiB"
        );
        assert!(!worker.config().automatic_tile_cache());
    }

    #[test]
    fn coverage_dependencies_keep_cached_tiles_without_warming_the_selection() {
        let root = tempfile::tempdir().unwrap();
        let terrain = preparation_manager(root.path(), true);
        write_dynamic_preparation_tile(&terrain, [120.0; 4]);
        let jobs = terrain.coverage_dependency_jobs(
            &[(47.61, -122.33, 100.0), (47.61, -122.33, 100.0)],
            &AtomicU64::new(1),
            1,
        );
        assert_eq!(jobs[0], vec![dynamic_preparation_job(&terrain)]);
        assert_eq!(jobs[0], jobs[1]);
        assert_eq!(terrain.inner.us3dep.ready_generation(), 0);
        assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
        assert!(
            terrain.coverage_dependency_jobs(&[(47.61, -122.33, 100.0)], &AtomicU64::new(2), 1)[0]
                .is_empty()
        );
    }

    #[test]
    fn coverage_dependencies_revalidate_a_tile_evicted_between_windows() {
        let root = tempfile::tempdir().unwrap();
        let terrain = preparation_manager(root.path(), true);
        write_dynamic_preparation_tile(&terrain, [120.0; 4]);
        let job = dynamic_preparation_job(&terrain);
        assert!(!terrain.coverage_resident_jobs().contains(&job));
        terrain.prepare_coverage_dependency(job);
        assert!(terrain.coverage_resident_jobs().contains(&job));
        let config = terrain.config();
        let bounds = terrain
            .inner
            .us3dep
            .three_dep_bounds_for_key(job.key, &config);
        terrain.inner.us3dep.forget_tile(bounds, &config);
        assert!(!terrain.coverage_resident_jobs().contains(&job));
        crate::engine::download_tracker::with_download_generation(u64::MAX, || {
            terrain.prepare_coverage_dependency(job);
        });
        assert!(terrain.coverage_resident_jobs().contains(&job));
        assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
    }

    #[test]
    fn release_coverage_job_grace_allows_immediate_eviction_of_finished_tiles() {
        let root = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: true,
                enable_legacy_skadi_fallback: false,
                tile_cache_auto: Some(false),
                ..Default::default()
            },
        );
        write_dynamic_preparation_tile(&terrain, [120.0; 4]);
        let job = dynamic_preparation_job(&terrain);
        terrain.prepare_coverage_dependency(job);
        assert!(terrain.coverage_resident_jobs().contains(&job));

        // While the tile is inside EVICTION_GRACE_SECS, lowering the budget and
        // trimming keeps it resident.
        terrain.inner.us3dep.set_budget_bytes_for_test(0);
        terrain.inner.us3dep.trim_idle_for_test();
        assert!(terrain.coverage_resident_jobs().contains(&job));

        // Releasing grace after a coverage node finishes lets trim evict it immediately.
        terrain.release_coverage_job_grace(job);
        terrain.inner.us3dep.trim_idle_for_test();
        assert!(!terrain.coverage_resident_jobs().contains(&job));
    }

    #[test]
    fn coverage_preparation_cached_complete_dependencies_need_no_download_worker() {
        let root = tempfile::tempdir().unwrap();
        let terrain = preparation_manager(root.path(), true);
        write_dynamic_preparation_tile(&terrain, [120.0; 4]);
        let jobs = terrain.coverage_preparation_jobs(
            &[(47.61, -122.33, 100.0), (47.61, -122.33, 100.0)],
            &AtomicU64::new(1),
            1,
        );
        assert_eq!(jobs, vec![vec![], vec![]]);
        assert!(terrain.inner.us3dep.ready_generation() > 0);
        assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
        assert_eq!(terrain.inner.us3dep_s3.ready_generation(), 0);
        assert_eq!(terrain.inner.glo30.ready_generation(), 0);
    }

    #[test]
    fn coverage_preparation_cached_blank_primary_and_complete_fallback_are_ready() {
        let root = tempfile::tempdir().unwrap();
        let terrain = preparation_manager(root.path(), true);
        write_dynamic_preparation_tile(&terrain, [f32::NAN; 4]);
        write_preparation_tile(
            &root.path().join("3dep13/USGS_13_n48w123.tif"),
            RasterBounds {
                west: -123.0,
                south: 47.0,
                east: -122.0,
                north: 48.0,
            },
            [80.0; 4],
        );
        assert!(
            terrain.coverage_preparation_jobs(&[(47.61, -122.33, 100.0)], &AtomicU64::new(1), 1)[0]
                .is_empty()
        );
        assert!(terrain.inner.us3dep_s3.ready_generation() > 0);
        assert_eq!(terrain.inner.glo30.download_attempts(), 0);
    }

    #[test]
    fn coverage_preparation_nominal_cells_ignore_neighbor_raster_overlap() {
        let root = tempfile::tempdir().unwrap();
        let terrain = preparation_manager(root.path(), false);
        write_preparation_tile(
            &root.path().join("3dep13/USGS_13_n48w123.tif"),
            RasterBounds {
                west: -123.0,
                south: 47.0,
                east: -121.5,
                north: 48.0,
            },
            [80.0; 4],
        );
        let jobs =
            terrain.coverage_preparation_jobs(&[(47.5, -122.0, 100.0)], &AtomicU64::new(1), 1);
        assert_eq!(jobs[0].len(), 1);
        assert_eq!(jobs[0][0].source, ElevationSource::Us3depS3);
        assert_eq!(jobs[0][0].key, (-122, 47));
    }

    #[test]
    fn coverage_preparation_corrupt_cached_tiles_remain_repairable() {
        let root = tempfile::tempdir().unwrap();
        let terrain = preparation_manager(root.path(), true);
        write_dynamic_preparation_tile(&terrain, [120.0; 4]);
        let dir = root.path().join("3dep");
        let path = std::fs::read_dir(&dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(&path, b"broken TIFF").unwrap();
        let jobs =
            terrain.coverage_preparation_jobs(&[(47.61, -122.33, 100.0)], &AtomicU64::new(1), 1);
        assert_eq!(jobs[0].len(), 1);
        assert!(!path.exists());
        assert!(
            terrain
                .inner
                .us3dep
                .tile_statuses(&terrain.config())
                .is_empty()
        );
        assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
    }

    #[test]
    fn coverage_preparation_disc_geometry_matches_spherical_edges_and_wraps() {
        let cancel = AtomicU64::new(1);
        assert_eq!(
            coverage_disc_tile_keys((0.5, 0.5, 55_610.0), 1.0, None, &cancel, 1),
            vec![(-1, 0), (0, -1), (0, 0), (0, 1), (1, 0)]
        );
        assert_eq!(
            coverage_disc_tile_keys((0.5, 179.999, 400.0), 1.0, None, &cancel, 1),
            vec![(-180, 0), (179, 0)]
        );
        assert_eq!(
            coverage_disc_tile_keys((89.8, 170.0, 30_000.0), 1.0, None, &cancel, 1).len(),
            360
        );
    }

    #[test]
    fn coverage_preparation_honors_disabled_sources_and_worker_cancellation() {
        let root = tempfile::tempdir().unwrap();
        let terrain = preparation_manager(root.path(), true);
        write_dynamic_preparation_tile(&terrain, [120.0; 4]);
        crate::engine::download_tracker::with_task_cancellation(
            Arc::new(AtomicU64::new(0)),
            || {
                terrain.prepare_coverage_job(dynamic_preparation_job(&terrain));
            },
        );
        assert_eq!(terrain.inner.us3dep.ready_generation(), 0);
        {
            let mut config = terrain.inner.config.write().unwrap();
            let config = Arc::make_mut(&mut config);
            config.enable_3dep = false;
            config.enable_3dep_s3_mirror = false;
            config.enable_glo30 = false;
        }
        terrain.prepare_coverage_job(dynamic_preparation_job(&terrain));
        assert!(
            terrain.coverage_preparation_jobs(&[(47.61, -122.33, 100.0)], &AtomicU64::new(1), 1)[0]
                .is_empty()
        );
        assert_eq!(terrain.inner.us3dep.ready_generation(), 0);
        assert_eq!(terrain.inner.glo30.download_attempts(), 0);
    }

    #[test]
    fn coverage_preparation_cached_sampling_honors_only_confirmed_ocean_policy() {
        let root = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: true,
                ..Default::default()
            },
        );
        assert_eq!(
            terrain.get_elevation_sample_cached_worker(0.5, 20.5).source,
            ElevationSource::Fallback,
            "a fresh cache miss is not a confirmed ocean tile"
        );
        write_preparation_tile(
            &root
                .path()
                .join("glo30/Copernicus_DSM_COG_10_N00_00_E020_00_DEM.tif"),
            RasterBounds {
                west: 20.0,
                south: 0.0,
                east: 21.0,
                north: 1.0,
            },
            [f32::NAN; 4],
        );
        terrain.prepare_coverage_job(CoverageTerrainJob::new(
            ElevationSource::Glo30,
            (20, 0),
            &terrain.config(),
        ));
        let ocean = terrain.get_elevation_sample_cached_worker(0.5, 20.5);
        assert_eq!(ocean.source, ElevationSource::Glo30);
        assert_eq!(ocean.elevation_m, 0.0);
        Arc::make_mut(&mut terrain.inner.config.write().unwrap())
            .assume_missing_glo30_tiles_are_ocean = false;
        assert_eq!(
            terrain.get_elevation_sample_cached_worker(0.5, 20.5).source,
            ElevationSource::Fallback
        );
        assert_eq!(terrain.inner.glo30.download_attempts(), 0);
    }

    #[test]
    fn coverage_preparation_plans_nominal_cells_and_shared_dependencies() {
        let root = tempfile::tempdir().unwrap();
        let terrain = preparation_manager(root.path(), false);
        let cancel = AtomicU64::new(7);
        let jobs = terrain.coverage_preparation_jobs(
            &[(47.0, -122.0, 100.0), (47.0, -122.0, 100.0)],
            &cancel,
            7,
        );
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0], jobs[1]);
        assert_eq!(
            jobs[0].len(),
            4,
            "all four touching nominal cells are needed"
        );
        let unique: std::collections::HashSet<_> = jobs.into_iter().flatten().collect();
        assert_eq!(unique.len(), 4, "shared nodes must share dependency keys");
    }

    #[test]
    fn coverage_preparation_has_no_background_prefetch_cap() {
        let root = tempfile::tempdir().unwrap();
        let terrain = preparation_manager(root.path(), true);
        let jobs = terrain.coverage_preparation_jobs(
            &[(47.61, -122.33, 150_000.0)],
            &AtomicU64::new(1),
            1,
        );
        assert!(
            jobs[0].len() > 512,
            "an explicit solve must prepare its entire disc"
        );
        assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
    }

    #[test]
    fn coverage_preparation_keeps_complete_preferred_tiles_without_loading_fallbacks() {
        let root = tempfile::tempdir().unwrap();
        let terrain = preparation_manager(root.path(), true);
        write_dynamic_preparation_tile(&terrain, [120.0; 4]);
        write_preparation_tile(
            &root.path().join("3dep13/USGS_13_n48w123.tif"),
            RasterBounds {
                west: -123.0,
                south: 47.0,
                east: -122.0,
                north: 48.0,
            },
            [80.0; 4],
        );
        terrain.prepare_coverage_job(dynamic_preparation_job(&terrain));
        assert!(terrain.inner.us3dep.ready_generation() > 0);
        assert_eq!(terrain.inner.us3dep_s3.ready_generation(), 0);
        assert_eq!(terrain.inner.glo30.ready_generation(), 0);
        assert_eq!(terrain.inner.glo30.download_attempts(), 0);
    }

    #[test]
    fn coverage_preparation_fills_blank_primary_pixels_on_download_worker() {
        let root = tempfile::tempdir().unwrap();
        let terrain = preparation_manager(root.path(), true);
        write_dynamic_preparation_tile(&terrain, [f32::NAN; 4]);
        write_preparation_tile(
            &root.path().join("3dep13/USGS_13_n48w123.tif"),
            RasterBounds {
                west: -123.0,
                south: 47.0,
                east: -122.0,
                north: 48.0,
            },
            [80.0; 4],
        );
        terrain.prepare_coverage_job(dynamic_preparation_job(&terrain));
        assert!(terrain.inner.us3dep_s3.ready_generation() > 0);
        assert_eq!(terrain.inner.glo30.ready_generation(), 0);
        assert_eq!(terrain.inner.glo30.download_attempts(), 0);
        assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
        let sample = terrain.get_elevation_sample_cached_worker(47.61, -122.33);
        assert_eq!(sample.source, ElevationSource::Us3depS3);
        assert_eq!(sample.elevation_m, 80.0);
    }

    #[test]
    fn coverage_preparation_local_first_avoids_remote_tiles_and_respects_cancellation() {
        use crate::engine::local_raster::{LocalRaster, LocalRasterSource, RasterRole};

        let root = tempfile::tempdir().unwrap();
        let terrain = preparation_manager(root.path(), true);
        let bounds = RasterBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        };
        let source = LocalRasterSource {
            sha256: "preparation-local-dem".into(),
            name: "survey".into(),
            original_path: root.path().join("survey.tif"),
            cached_path: root.path().join("survey.tif"),
            role: RasterRole::BareEarthDem,
            bounds,
            width: 2,
            height: 2,
            vertical_units: "metres".into(),
            vertical_datum: "survey datum".into(),
            vertical_offset_m: 0.0,
            enabled: true,
        };
        terrain
            .local_source_store()
            .insert(LocalRaster {
                source: source.clone(),
                tile: Arc::new(TerrainTile {
                    bounds,
                    width: 2,
                    height: 2,
                    storage: crate::engine::terrain::TerrainStorage::Dense(vec![42.0; 4]),
                }),
            })
            .unwrap();
        Arc::make_mut(&mut terrain.inner.config.write().unwrap())
            .local_dem_sources
            .push(source);
        let other_root = tempfile::tempdir().unwrap();
        let replacement = terrain
            .prepare_cache_replacement(other_root.path().to_path_buf(), terrain.config())
            .unwrap();
        let retained = replacement.get_elevation_sample_cached_worker(47.61, -122.33);
        assert_eq!(retained.source, ElevationSource::LocalDem);
        assert_eq!(retained.elevation_m, 42.0);
        let discs = [(47.61, -122.33, 100.0)];
        assert!(terrain.coverage_preparation_jobs(&discs, &AtomicU64::new(1), 1)[0].is_empty());
        Arc::make_mut(&mut terrain.inner.config.write().unwrap()).local_dem_first = false;
        assert!(!terrain.coverage_preparation_jobs(&discs, &AtomicU64::new(1), 1)[0].is_empty());
        Arc::make_mut(&mut terrain.inner.config.write().unwrap()).local_dem_first = true;
        // A larger disc crosses the survey boundary. Nominal remote jobs in
        // the surveyed part must still be excluded before disk decoding.
        write_dynamic_preparation_tile(&terrain, [120.0; 4]);
        let partial =
            terrain.coverage_preparation_jobs(&[(47.61, -122.33, 40_000.0)], &AtomicU64::new(1), 1);
        assert!(!partial[0].is_empty());
        assert_eq!(
            terrain.inner.us3dep.ready_generation(),
            0,
            "remote data inside the survey is unused and must not be decoded"
        );
        assert!(terrain.coverage_preparation_jobs(&discs, &AtomicU64::new(2), 1)[0].is_empty());
    }

    #[test]
    fn test_geodesic_destination_matches_haversine() {
        let test_cases = [
            (47.6062, -122.3321), // Seattle
            (0.0, 0.0),           // Equator
            (80.0, 10.0),         // High North
            (-45.0, 170.0),       // South Pacific
        ];
        let distances = [0.0, 100.0, 1_000.0, 50_000.0, 200_000.0];
        let bearings = [
            0.0,
            std::f64::consts::FRAC_PI_4,
            std::f64::consts::FRAC_PI_2,
            std::f64::consts::PI,
            std::f64::consts::PI * 1.5,
        ];

        for &(lat, lon) in &test_cases {
            for &dist in &distances {
                for &bearing in &bearings {
                    let (dlat, dlon) = geodesic_destination(lat, lon, bearing, dist);
                    if dist == 0.0 {
                        assert_eq!((dlat, dlon), (lat, lon));
                    } else {
                        let measured = haversine_distance_m(lat, lon, dlat, dlon);
                        assert!(
                            (measured - dist).abs() < 1e-3,
                            "Mismatch at ({lat}, {lon}) bearing {bearing} dist {dist}: got {measured}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn coverage_cache_estimate_flags_and_shrinks_oversized_requests() {
        // The shape that thrashed in practice: a 50 km disc over Seattle spans
        // four 1° bulk cells (~467 MB each) against a 1 GB budget.
        let config = TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: true,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            tile_cache_budget_mb: 1024,
            ..Default::default()
        };
        let tm = TerrainManager::with_config_prepared(
            Some(std::env::temp_dir().join("ridgecast-coverage-estimate-test")),
            config,
        );

        let oversized = tm.coverage_cache_estimate(&[(47.61, -122.33, 50_000.0)]);
        assert!(
            oversized.exceeds_budget(),
            "a 50 km disc spanning four bulk tiles ({:.1} GB) must not fit a {:.1} GB budget",
            oversized.required_gb(),
            oversized.budget_gb()
        );

        let radius = oversized
            .fitted_radius_m
            .expect("some smaller radius fits, so one must be offered");
        assert!(radius < 50_000.0, "the suggestion must actually be smaller");

        let fitted = tm.coverage_cache_estimate(&[(47.61, -122.33, radius)]);
        assert!(
            !fitted.exceeds_budget(),
            "the suggested {:.1} km radius still needs {:.1} GB",
            radius / 1000.0,
            fitted.required_gb()
        );
        assert!(
            fitted.fitted_radius_m.is_none(),
            "a request that fits should not suggest shrinking"
        );
    }

    #[test]
    fn coverage_cache_estimate_accepts_requests_that_fit() {
        let config = TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: true,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            tile_cache_budget_mb: 1024,
            ..Default::default()
        };
        let tm = TerrainManager::with_config_prepared(
            Some(std::env::temp_dir().join("ridgecast-coverage-estimate-test")),
            config,
        );

        // Well inside one 1° cell: a single bulk tile, comfortably under budget.
        let small = tm.coverage_cache_estimate(&[(47.61, -122.33, 5_000.0)]);
        assert!(!small.exceeds_budget());
    }

    #[test]
    fn site_finder_request_message_names_resolution_and_count() {
        let estimate = TerrainRequestEstimate {
            requirements: vec![TerrainResolutionRequirement {
                resolution_m: 3.0,
                count: 5,
            }],
            capped: false,
        };
        assert_eq!(
            estimate.site_finder_message(),
            "Site Finder will need to request 5 more 3m tiles to complete."
        );
    }

    #[test]
    fn site_finder_estimate_uses_the_configured_preferred_resolution() {
        let cache_dir = std::env::temp_dir().join(format!(
            "test_site_finder_estimate_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = TerrainManagerConfig {
            enable_3dep: true,
            three_dep_target_resolution_m: 3.0,
            ..Default::default()
        };
        let terrain = TerrainManager::with_config_prepared(Some(cache_dir.clone()), config);
        let estimate = terrain.estimate_site_finder_terrain(RasterBounds {
            west: -122.10,
            south: 47.35,
            east: -122.00,
            north: 47.42,
        });
        assert!(estimate.total_tiles() > 0);
        assert!(!estimate.capped);
        assert_eq!(estimate.requirements.len(), 1);
        assert_eq!(estimate.requirements[0].resolution_m, 3.0);
        let _ = std::fs::remove_dir_all(cache_dir);
    }

    #[test]
    fn stale_site_finder_estimate_stops_before_enumerating_the_view() {
        let cache_dir = std::env::temp_dir().join(format!(
            "test_site_finder_estimate_cancel_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let terrain =
            TerrainManager::with_config_prepared(Some(cache_dir.clone()), Default::default());
        let generation = std::sync::atomic::AtomicU64::new(2);
        let estimate = terrain.estimate_site_finder_terrain_cancellable(
            RasterBounds {
                west: -180.0,
                south: -85.0,
                east: 180.0,
                north: 85.0,
            },
            &generation,
            1,
        );
        assert!(estimate.is_none());
        let _ = std::fs::remove_dir_all(cache_dir);
    }

    #[test]
    fn test_default_source_is_10m_mirror_and_config_roundtrips() {
        // 10m S3 mirror is the first-run default; dynamic 3m is opt-in.
        let default = TerrainManagerConfig::default();
        assert!(
            default.enable_3dep_s3_mirror,
            "10m S3 mirror should default on"
        );
        assert!(!default.enable_3dep, "dynamic 3m 3DEP should default off");
        assert!(
            default.enable_glo30,
            "GLO-30 global fallback should default on"
        );

        // The persistence layer round-trips the config through JSON; a user's
        // custom selection must survive save+load unchanged.
        let custom = TerrainManagerConfig {
            enable_3dep: true,
            enable_glo30: false,
            three_dep_target_resolution_m: 1.0,
            ..Default::default()
        };
        let json = serde_json::to_string(&custom).unwrap();
        let restored: TerrainManagerConfig = serde_json::from_str(&json).unwrap();
        assert!(restored.enable_3dep);
        assert!(!restored.enable_glo30);
        assert!(restored.enable_3dep_s3_mirror);
        assert_eq!(restored.three_dep_target_resolution_m, 1.0);
    }

    #[test]
    fn test_area_tile_enumeration_and_cap() {
        // count_area_missing_tiles only enumerates + checks disk; no network.
        let cache_dir = std::env::temp_dir().join(format!(
            "test_area_enum_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        // Enable the dynamic 3DEP grid so a continental area enumerates enough
        // fine tiles to exceed the per-request cap.
        let config = TerrainManagerConfig {
            enable_3dep: true,
            ..Default::default()
        };
        let tm = TerrainManager::with_config_prepared(Some(cache_dir.clone()), config);

        // A small US viewport with a fresh cache: some missing tiles, not capped.
        let small = RasterBounds {
            west: -122.10,
            south: 47.35,
            east: -122.00,
            north: 47.42,
        };
        let (count, capped) = tm.count_area_missing_tiles(small);
        assert!(
            count > 0,
            "expected missing tiles for a fresh small US area"
        );
        assert!(!capped, "a small area must not hit the tile cap");
        let config = tm.config();
        let (jobs, jobs_capped) = tm.enumerate_area_jobs(small, &config);
        assert_eq!(count, jobs.len());
        assert_eq!(capped, jobs_capped);

        // The whole conterminous US must exceed the per-request cap.
        let huge = RasterBounds {
            west: -125.0,
            south: 24.0,
            east: -66.0,
            north: 50.0,
        };
        let (count, capped) = tm.count_area_missing_tiles(huge);
        assert!(capped, "a continental area must be capped");
        assert_eq!(count, MAX_AREA_TILES, "capped count should equal the cap");

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn test_cache_only_never_downloads() {
        // A fresh cache dir + a point that has never been fetched: the
        // cache-only path must return immediately with the fallback elevation
        // and must not create any tile files on disk (i.e. no download).
        let cache_dir = std::env::temp_dir().join(format!(
            "test_cache_only_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = TerrainManagerConfig::default();
        let fallback = config.fallback_elevation_m;
        let tm = TerrainManager::with_config_prepared(Some(cache_dir.clone()), config);

        let start = std::time::Instant::now();
        let z = tm.get_elevation_cached_only(40.0, -111.0);
        let elapsed = start.elapsed();

        assert_eq!(
            z, fallback,
            "cache-only miss should read the fallback elevation"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "cache-only query took {:?}; it must not have performed a network download",
            elapsed
        );

        // Give any (erroneously) spawned background download a moment, then
        // confirm nothing landed on disk.
        std::thread::sleep(Duration::from_secs(3));
        for sub in ["3dep", "3dep13", "glo30", "legacy_hgt"] {
            let dir = cache_dir.join(sub);
            let count = std::fs::read_dir(&dir)
                .map(|d| {
                    d.flatten()
                        .filter(|e| {
                            let n = e.file_name();
                            let n = n.to_string_lossy();
                            n.ends_with(".tif") || n.ends_with(".hgt")
                        })
                        .count()
                })
                .unwrap_or(0);
            assert_eq!(count, 0, "cache-only query downloaded tiles into {}", sub);
        }

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn test_terrain_data_version_advances_on_load() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // A fresh manager with an empty cache reports version 0; after a
        // blocking sample loads a tile, the version must advance so the UI
        // knows higher-detail data arrived.
        let tm = TerrainManager::with_config_prepared(None, Default::default());
        let before = tm.terrain_data_version();

        // Downtown Seattle uses a real 3DEP tile. ExportImage and mirror tiles
        // are exercised separately. This sample can also load from disk cache.
        let sample = tm.get_elevation_sample_blocking(47.61, -122.33);
        assert!(
            matches!(
                sample.source,
                ElevationSource::Us3dep | ElevationSource::Us3depS3
            ),
            "Expected a 3DEP source for downtown Seattle, got {:?}",
            sample.source
        );

        let after = tm.terrain_data_version();
        assert!(
            after > before,
            "terrain_data_version should advance after a tile loads ({} -> {})",
            before,
            after
        );
    }

    #[test]
    #[ignore = "downloads live 3DEP tiles through the dynamic exportImage path"]
    fn test_coverage_prefetch_downloads_missing_tiles() {
        let cache_dir = std::env::temp_dir().join(format!(
            "test_coverage_prefetch_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        // Exercise the dynamic exportImage path specifically (small tiles into
        // the "3dep" dir); disable the 10m mirror so the test doesn't pull a
        // ~400 MB bulk tile.
        let config = TerrainManagerConfig {
            enable_3dep: true,
            enable_3dep_s3_mirror: false,
            ..Default::default()
        };
        let tm = TerrainManager::with_config(Some(cache_dir.clone()), config);

        // A tiny disc so the pass downloads only the tile(s) under the point.
        tm.prefetch_coverage_tiles(&[(47.61, -122.33, 100.0)]);

        let tile_dir = cache_dir.join("3dep");
        let deadline = std::time::Instant::now() + Duration::from_secs(180);
        loop {
            let cached = std::fs::read_dir(&tile_dir)
                .map(|d| {
                    d.flatten()
                        .filter(|e| e.file_name().to_string_lossy().ends_with(".tif"))
                        .count()
                })
                .unwrap_or(0);
            if cached >= 1 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "Prefetch did not download any 3DEP tiles within the deadline"
            );
            std::thread::sleep(Duration::from_millis(500));
        }

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    /// A thread that never registered must be free to download and to use
    /// Rayon. This is asserted because the failure mode is silent: a headless
    /// caller that registered its own thread would see empty terrain and no
    /// error, rather than anything that looks like a bug.
    #[test]
    fn a_thread_that_did_not_register_is_not_treated_as_the_ui_thread() {
        let answer = std::thread::spawn(is_main_thread)
            .join()
            .expect("probe thread should not panic");
        assert!(
            !answer,
            "an unregistered thread must be allowed to block on downloads"
        );
    }
}
