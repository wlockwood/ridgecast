use super::fetcher::{
    self, Downloader, FetchLimits, FetchOutcome, SourceTileKey, TileFetchResult, TileLookup,
    TileSlot, TileStatusKind, TileStore,
};
use super::{RasterBounds, TerrainManagerConfig, TerrainTile, geotiff};
use reqwest::blocking::Client;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const LOG_LABEL: &str = "Terrain 3DEP";

/// Target pixel budget per axis for one dynamic 3DEP tile. The exportImage
/// service reliably generates a raster of about this size within its ~90s
/// gateway timeout via the two-step (f=json) export; larger requests 500/504.
/// The dynamic tile size in degrees is derived from this and the target
/// resolution so every tile stays near — but under — the reliable ceiling,
/// and so there is only ever one tile grid (no redundant re-downloads at a
/// different chunking).
const THREE_DEP_TILE_PX: u32 = 4000;

/// Directory under the terrain cache root that holds this source's tiles.
pub(crate) const CACHE_SUBDIR: &str = "3dep";
/// Filename prefix of a dynamic tile. v2: tiles downloaded before
/// `adjustAspectRatio=false` have distorted georeferencing, so they must not be
/// reused — see `purge_stale_v1_tiles`.
const TILE_FILE_PREFIX: &str = "3dep_v2_";

/// A dynamic exportImage tile decodes to a `THREE_DEP_TILE_PX`² `f32` grid
/// (~64 MB). Tile extent varies with the target resolution, but the pixel
/// count is held constant, so the decoded size is not.
pub fn nominal_tile_decoded_bytes() -> usize {
    THREE_DEP_TILE_PX as usize * THREE_DEP_TILE_PX as usize * 4
}

type LastTile = Option<(u64, [u8; 32], Arc<TerrainTile>)>;

thread_local! {
    static LAST_3DEP_TILE: std::cell::RefCell<LastTile> = const { std::cell::RefCell::new(None) };
}

/// Floors after rounding to 1e-9, so a coordinate that is a tile edge up to
/// floating-point noise (e.g. `0.3 / 0.1`) lands in the tile it belongs to.
fn floor_with_epsilon(val: f64) -> f64 {
    ((val * 1e9).round() / 1e9).floor()
}

/// Coarse rectangles where 3DEP publishes data: conterminous US, Alaska, Hawaii,
/// Puerto Rico/USVI, Guam/CNMI and American Samoa.
///
/// The single source for both the point test
/// ([`Us3depProvider::is_probably_3dep_coverage`]) and the rectangle
/// partitioning in `terrain::coverage_3dep_regions`, so they cannot drift apart.
pub(super) const COVERAGE_REGIONS: [RasterBounds; 6] = [
    RasterBounds {
        west: -125.0,
        south: 24.0,
        east: -66.0,
        north: 50.0,
    },
    RasterBounds {
        west: -170.0,
        south: 51.0,
        east: -129.0,
        north: 72.5,
    },
    RasterBounds {
        west: -161.0,
        south: 18.0,
        east: -154.0,
        north: 23.0,
    },
    RasterBounds {
        west: -68.5,
        south: 17.0,
        east: -64.0,
        north: 19.0,
    },
    RasterBounds {
        west: 144.0,
        south: 13.0,
        east: 146.5,
        north: 22.0,
    },
    RasterBounds {
        west: -172.0,
        south: -15.0,
        east: -168.0,
        north: -10.0,
    },
];

/// USGS 3DEP provider using dynamically sized `exportImage` tiles.
///
/// Tile keys are integer indices on a grid whose spacing depends on the target
/// resolution (`effective_tile_degrees`), so the cache key also carries a resolution
/// identity and a changed resolution never serves tiles cut on the old grid.
#[derive(Clone)]
pub struct Us3depProvider {
    cache_dir: PathBuf,
    store: Arc<TileStore<SourceTileKey, TerrainTile>>,
    downloader: Arc<Downloader>,
}

impl Us3depProvider {
    /// Keep shared download limits and claims, but discard resident samples.
    pub(super) fn fork_for_link_cache(&self, budget_bytes: usize) -> Self {
        LAST_3DEP_TILE.with(|cell| *cell.borrow_mut() = None);
        let mut fresh = self.clone();
        fresh.store = self
            .store
            .fork_with_current_disk_tiles(budget_bytes)
            .managed();
        fresh
    }

    pub(super) fn adopt_current_disk_tiles(&self, worker: &Self) {
        self.store.adopt_current_disk_tiles(&worker.store);
    }

    pub(super) fn fork_for_site_scan(&self) -> Self {
        self.clone()
    }

    /// Identity of the settings that change the tile grid: today only the (clamped)
    /// target resolution, in the first 8 bytes.
    fn source_identity(config: &TerrainManagerConfig) -> [u8; 32] {
        let mut identity = [0; 32];
        identity[..8].copy_from_slice(
            &config
                .three_dep_target_resolution_m
                .max(0.5)
                .to_bits()
                .to_le_bytes(),
        );
        identity
    }

    fn cache_key(key: (i32, i32), config: &TerrainManagerConfig) -> SourceTileKey {
        (key, Self::source_identity(config))
    }

    pub fn new(cache_dir: PathBuf, client: impl Into<Option<Client>>, limits: FetchLimits) -> Self {
        let tile_dir = cache_dir.join(CACHE_SUBDIR);
        std::fs::create_dir_all(&tile_dir).unwrap_or_default();
        if !crate::offline_verification::inspecting() {
            Self::purge_stale_v1_tiles(&tile_dir);
        }
        Self {
            cache_dir,
            store: TileStore::with_limits(LOG_LABEL, limits),
            downloader: Arc::new(Downloader::new(
                LOG_LABEL,
                "3DEP",
                client,
                limits.max_concurrent_downloads,
            )),
        }
    }

    /// Pre-v2 tiles were downloaded without adjustAspectRatio=false, so their
    /// pixel data covers a taller latitude range than their filename claims.
    fn purge_stale_v1_tiles(tile_dir: &Path) {
        let Ok(entries) = std::fs::read_dir(tile_dir) else {
            return;
        };
        let mut purged = 0usize;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("3dep_")
                && !name.starts_with("3dep_v2_")
                && std::fs::remove_file(entry.path()).is_ok()
            {
                purged += 1;
            }
        }
        if purged > 0 {
            eprintln!(
                "[{}] Purged {} stale v1 cache tiles with distorted georeferencing",
                LOG_LABEL, purged
            );
        }
    }

    /// Coarse bounding-box test for where 3DEP publishes data (US states and
    /// territories). It includes some Canadian/Mexican/ocean area, so a tile can still
    /// come back empty; use it to prefer 3DEP, not to trust it.
    pub fn is_probably_3dep_coverage(lat: f64, lon: f64) -> bool {
        COVERAGE_REGIONS.iter().any(|region| {
            (region.south..=region.north).contains(&lat)
                && (region.west..=region.east).contains(&lon)
        })
    }

    // The manager consumes `load_tile_for_point` directly (it needs the fetch
    // state for mirror gating); this plain form is kept for tests.
    pub fn get_elevation(
        &self,
        lat: f64,
        lon: f64,
        config: &TerrainManagerConfig,
        allow_blocking_download: bool,
    ) -> Option<f64> {
        match self.load_tile_for_point(lat, lon, config, allow_blocking_download) {
            TileFetchResult::Ready(tile) => tile.sample(lat, lon),
            _ => None,
        }
    }

    /// Sample from locally available data only — RAM, or a background decode
    /// of an already-downloaded tile. Never starts a network download. Used by
    /// map rendering so that panning/zooming never queues downloads for the
    /// visible area; downloads are driven only by the coverage prefetcher and
    /// explicit calculations.
    pub fn get_elevation_cached(
        &self,
        lat: f64,
        lon: f64,
        config: &TerrainManagerConfig,
    ) -> Option<f64> {
        self.get_elevation_cached_with_snapshot(lat, lon, config, || {
            Arc::new(super::clone_owned_config(config))
        })
    }

    /// `get_elevation_cached` for callers that already hold a shared config snapshot.
    pub(super) fn get_elevation_cached_snapshot(
        &self,
        lat: f64,
        lon: f64,
        config: &Arc<TerrainManagerConfig>,
    ) -> Option<f64> {
        self.get_elevation_cached_with_snapshot(lat, lon, config, || Arc::clone(config))
    }

    // Lazily capture only when a fetch closure is needed. The public borrowed
    // config API keeps its old behavior; manager snapshots share the same value
    // without copying owned strings/vectors or carrying a read lock into I/O.
    fn get_elevation_cached_with_snapshot(
        &self,
        lat: f64,
        lon: f64,
        config: &TerrainManagerConfig,
        capture_config: impl FnOnce() -> Arc<TerrainManagerConfig>,
    ) -> Option<f64> {
        if let Some((store_id, source_id, ref tile)) =
            LAST_3DEP_TILE.with(|cell| cell.borrow().clone())
            && store_id == self.store.identity()
            && source_id == Self::source_identity(config)
            && tile.bounds.contains(lat, lon)
        {
            return tile.sample(lat, lon);
        }
        let key = self.three_dep_key(lat, lon, config);
        let cache_key = Self::cache_key(key, config);
        match self.store.lookup(&cache_key) {
            TileLookup::Ready(tile) => {
                LAST_3DEP_TILE.with(|cell| {
                    *cell.borrow_mut() = Some((self.store.identity(), cache_key.1, tile.clone()))
                });
                tile.sample(lat, lon)
            }
            TileLookup::Miss
                if self.store.file_on_disk(&cache_key, || {
                    self.tile_path(self.three_dep_bounds_for_key(key, config))
                        .exists()
                }) =>
            {
                // Decode it in the background so upcoming frames can use it.
                let this = self.clone();
                let config = capture_config();
                let _ = fetcher::load_or_fetch(&self.store, cache_key, false, move || {
                    #[cfg(test)]
                    super::config_snapshot_tests::record_fetch(&config);
                    this.fetch_tile_local(key, &config)
                });
                None
            }
            _ => None,
        }
    }

    /// Fetch state of the tile containing the point. Blocks only when asked to and
    /// when not on the main thread.
    pub(crate) fn load_tile_for_point(
        &self,
        lat: f64,
        lon: f64,
        config: &TerrainManagerConfig,
        allow_blocking_download: bool,
    ) -> TileFetchResult<TerrainTile> {
        self.load_tile_for_point_with_snapshot(lat, lon, config, allow_blocking_download, || {
            Arc::new(super::clone_owned_config(config))
        })
    }

    pub(super) fn load_tile_for_point_snapshot(
        &self,
        lat: f64,
        lon: f64,
        config: &Arc<TerrainManagerConfig>,
        allow_blocking_download: bool,
    ) -> TileFetchResult<TerrainTile> {
        self.load_tile_for_point_with_snapshot(lat, lon, config, allow_blocking_download, || {
            Arc::clone(config)
        })
    }

    fn load_tile_for_point_with_snapshot(
        &self,
        lat: f64,
        lon: f64,
        config: &TerrainManagerConfig,
        allow_blocking_download: bool,
        capture_config: impl FnOnce() -> Arc<TerrainManagerConfig>,
    ) -> TileFetchResult<TerrainTile> {
        if let Some((store_id, source_id, ref tile)) =
            LAST_3DEP_TILE.with(|cell| cell.borrow().clone())
            && store_id == self.store.identity()
            && source_id == Self::source_identity(config)
            && tile.bounds.contains(lat, lon)
        {
            return TileFetchResult::Ready(tile.clone());
        }

        let key = self.three_dep_key(lat, lon, config);
        let cache_key = Self::cache_key(key, config);
        let loaded =
            self.load_tile_by_key_with_snapshot(key, allow_blocking_download, capture_config);
        if let TileFetchResult::Ready(ref t) = loaded {
            LAST_3DEP_TILE.with(|cell| {
                *cell.borrow_mut() = Some((self.store.identity(), cache_key.1, t.clone()));
            });
        }
        loaded
    }

    /// Worker-only disk inspection with an immutable capture; never downloads.
    pub(super) fn scene_dependency(
        &self,
        key: (i32, i32),
        config: &TerrainManagerConfig,
        spacing_m: f64,
    ) -> TileFetchResult<TerrainTile> {
        let bounds = self.three_dep_bounds_for_key(key, config);
        fetcher::load_scene_tiff_dependency(
            &self.store,
            Self::cache_key(key, config),
            &self.tile_path(bounds),
            bounds,
            spacing_m,
        )
    }

    /// Worker-only disk inspection with an immutable capture; never downloads.
    pub(super) fn load_tile_cached_worker_snapshot(
        &self,
        key: (i32, i32),
        config: &Arc<TerrainManagerConfig>,
    ) -> Option<Arc<TerrainTile>> {
        let cache_key = Self::cache_key(key, config);
        match self.store.lookup(&cache_key) {
            TileLookup::Ready(tile) => return Some(tile),
            TileLookup::Miss => {}
            _ => return None,
        }
        if !self.store.file_on_disk(&cache_key, || {
            self.tile_path(self.three_dep_bounds_for_key(key, config))
                .is_file()
        }) {
            return None;
        }
        let this = self.clone();
        let config = Arc::clone(config);
        match fetcher::load_or_fetch(&self.store, cache_key, true, move || {
            #[cfg(test)]
            super::config_snapshot_tests::record_fetch(&config);
            this.fetch_tile_local(key, &config)
        }) {
            TileFetchResult::Ready(tile) => Some(tile),
            _ => None,
        }
    }

    pub(crate) fn load_tile_by_key(
        &self,
        key: (i32, i32),
        config: &TerrainManagerConfig,
        allow_blocking_download: bool,
    ) -> TileFetchResult<TerrainTile> {
        self.load_tile_by_key_with_snapshot(key, allow_blocking_download, || {
            Arc::new(super::clone_owned_config(config))
        })
    }

    pub(super) fn load_tile_by_key_snapshot(
        &self,
        key: (i32, i32),
        config: &Arc<TerrainManagerConfig>,
        allow_blocking_download: bool,
    ) -> TileFetchResult<TerrainTile> {
        self.load_tile_by_key_with_snapshot(key, allow_blocking_download, || Arc::clone(config))
    }

    fn load_tile_by_key_with_snapshot(
        &self,
        key: (i32, i32),
        allow_blocking_download: bool,
        capture_config: impl FnOnce() -> Arc<TerrainManagerConfig>,
    ) -> TileFetchResult<TerrainTile> {
        // The GUI thread must never block on network/disk.
        let allow_blocking = allow_blocking_download && !crate::engine::terrain::is_main_thread();

        let this = self.clone();
        let config = capture_config();
        let cache_key = Self::cache_key(key, &config);
        fetcher::load_or_fetch(&self.store, cache_key, allow_blocking, move || {
            #[cfg(test)]
            super::config_snapshot_tests::record_fetch(&config);
            this.fetch_tile(key, &config)
        })
    }

    /// Decode the on-disk copy of `key`, if any. `None` means "not usable
    /// from disk" (missing, or corrupt and now deleted).
    fn try_decode_disk(
        &self,
        key: (i32, i32),
        config: &TerrainManagerConfig,
    ) -> Option<(TileSlot<TerrainTile>, usize)> {
        let bounds = self.three_dep_bounds_for_key(key, config);
        let path = self.tile_path(bounds);
        if !path.exists() {
            return None;
        }
        let start_time = std::time::Instant::now();
        let stamp = fetcher::FileStamp::of(&path);
        match geotiff::load_geotiff_tile(&path, bounds, LOG_LABEL) {
            Some(tile) if tile.has_any_valid_data() => {
                fetcher::note_disk_decode(start_time.elapsed());
                if let Some(stamp) = stamp {
                    self.store
                        .record_decoded_from(Self::cache_key(key, config), &path, stamp);
                }
                let bytes = tile.mem_bytes();
                Some((TileSlot::Ready(Arc::new(tile)), bytes))
            }
            Some(_) => Some((TileSlot::NoData, 0)),
            None if crate::offline_verification::inspecting() => None,
            None => {
                eprintln!(
                    "[{}] Cached tile {:?} is corrupt; deleting",
                    LOG_LABEL,
                    path.file_name().unwrap_or_default()
                );
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }

    /// Disk-only fetch used by `get_elevation_cached`: never downloads.
    fn fetch_tile_local(
        &self,
        key: (i32, i32),
        config: &TerrainManagerConfig,
    ) -> (TileSlot<TerrainTile>, usize) {
        if let Some(result) = self.try_decode_disk(key, config) {
            return result;
        }
        (
            TileSlot::Failed {
                retry_after: fetcher::current_time_secs() + 30,
            },
            0,
        )
    }

    /// Runs with the in-flight claim held: disk cache first, then download.
    fn fetch_tile(
        &self,
        key: (i32, i32),
        config: &TerrainManagerConfig,
    ) -> (TileSlot<TerrainTile>, usize) {
        let bounds = self.three_dep_bounds_for_key(key, config);
        let path = self.tile_path(bounds);

        if let Some(result) = self.try_decode_disk(key, config) {
            return result;
        }

        let target_resolution_m = config.three_dep_target_resolution_m.max(0.5);
        let (url, width_px, height_px) = Self::usgs_3dep_url(bounds, target_resolution_m);
        let resolution = format!("{:.1}m ({}x{})", target_resolution_m, width_px, height_px);
        // The generated file streams without a Content-Length, so seed the
        // progress bar with the raster's raw size.
        let expected_bytes = width_px as usize * height_px as usize * 4;

        let outcome = self.downloader.fetch_arcgis_json_export(
            &url,
            &path,
            bounds,
            &resolution,
            Some(expected_bytes),
            &|tmp| geotiff::load_geotiff_tile(tmp, bounds, LOG_LABEL),
        );

        match outcome {
            FetchOutcome::Committed(tile) => {
                if tile.has_any_valid_data() {
                    let bytes = tile.mem_bytes();
                    (TileSlot::Ready(Arc::new(tile)), bytes)
                } else {
                    (TileSlot::NoData, 0)
                }
            }
            FetchOutcome::NoData => (TileSlot::NoData, 0),
            FetchOutcome::Transient { retry_after } => (TileSlot::Failed { retry_after }, 0),
        }
    }

    /// Whether the key's tile file exists at the current resolution's grid.
    pub(crate) fn is_tile_on_disk(&self, key: (i32, i32), config: &TerrainManagerConfig) -> bool {
        self.tile_path(self.three_dep_bounds_for_key(key, config))
            .exists()
    }

    /// The file name embeds the extent (5 decimals, about 1 m) so each tile is
    /// self-describing; see `bounds_from_cache_file_name`.
    pub(super) fn tile_path(&self, bounds: RasterBounds) -> PathBuf {
        self.cache_dir.join(CACHE_SUBDIR).join(format!(
            "{TILE_FILE_PREFIX}{:.5}_{:.5}_{:.5}_{:.5}.tif",
            bounds.west, bounds.south, bounds.east, bounds.north
        ))
    }

    /// The tile a cached file name describes, or `None` when the name is not
    /// one this provider writes. Unlike the fixed-grid sources, a dynamic tile
    /// carries its own extent in its name, so it needs no reference to the
    /// current target resolution.
    pub(crate) fn bounds_from_cache_file_name(name: &str) -> Option<RasterBounds> {
        let extent = name.strip_prefix(TILE_FILE_PREFIX)?.strip_suffix(".tif")?;
        let mut edges = extent.split('_').map(|edge| edge.parse::<f64>());
        let mut next = || edges.next()?.ok();
        let bounds = RasterBounds {
            west: next()?,
            south: next()?,
            east: next()?,
            north: next()?,
        };
        // A fifth field would mean this is some other file that happens to
        // share the prefix.
        edges.next().is_none().then_some(bounds)
    }

    /// Where a cached tile was downloaded from.
    pub(crate) fn source_uri(bounds: RasterBounds) -> String {
        Self::usgs_3dep_url(bounds, Self::resolution_from_tile_extent(bounds)).0
    }

    /// Pixel grid of a tile already on disk, as `(width, height)`.
    pub(crate) fn cached_tile_grid(bounds: RasterBounds) -> (u32, u32) {
        Self::export_image_size(bounds, Self::resolution_from_tile_extent(bounds))
    }

    /// The target resolution a cached tile was downloaded at, recovered from
    /// its extent.
    ///
    /// `effective_tile_degrees` derives the extent from the resolution, so
    /// inverting it recovers what the tile was requested at — which is what the
    /// file holds, and not necessarily what the config asks for now. The
    /// inversion is exact except for a tile whose size hit that function's
    /// clamp, where it yields the clamped size's resolution instead.
    fn resolution_from_tile_extent(bounds: RasterBounds) -> f64 {
        (bounds.height_degrees().abs() * 111_320.0 / f64::from(THREE_DEP_TILE_PX)).max(0.5)
    }

    /// Drops the decoded copy of a tile, so the next sample reloads it from
    /// disk or re-downloads it rather than serving data that is no longer there.
    pub(crate) fn forget_tile(&self, bounds: RasterBounds, config: &TerrainManagerConfig) {
        let center_lat = (bounds.south + bounds.north) * 0.5;
        let center_lon = (bounds.west + bounds.east) * 0.5;
        self.store.clear(&Self::cache_key(
            self.three_dep_key(center_lat, center_lon, config),
            config,
        ));
    }

    pub(crate) fn release_tile_grace(&self, key: (i32, i32), config: &TerrainManagerConfig) {
        self.store.release_grace(&Self::cache_key(key, config));
    }

    #[cfg(test)]
    pub(super) fn set_budget_bytes_for_test(&self, budget: usize) {
        self.store.set_budget_bytes(budget);
    }

    #[cfg(test)]
    pub(super) fn trim_idle_for_test(&self) {
        self.store.trim_idle();
    }

    /// Dynamic 3DEP tile size in degrees, derived so the tile's latitude axis
    /// (the binding one, since a degree of latitude is the most meters) needs
    /// ~`THREE_DEP_TILE_PX` pixels at the current target resolution. Coarser
    /// target resolution ⇒ larger tiles; finer ⇒ smaller, always near the
    /// reliable generation ceiling. No longer user-configurable.
    pub fn effective_tile_degrees(target_res_m: f64) -> f64 {
        let target = target_res_m.max(0.5);
        (THREE_DEP_TILE_PX as f64 * target / 111_320.0).clamp(0.005, 0.5)
    }

    /// Grid index `(lon, lat)` of the tile containing the point at the configured
    /// resolution.
    pub(crate) fn three_dep_key(
        &self,
        lat: f64,
        lon: f64,
        config: &TerrainManagerConfig,
    ) -> (i32, i32) {
        let tile_deg = Self::effective_tile_degrees(config.three_dep_target_resolution_m);
        let scale = 1.0 / tile_deg;
        (
            floor_with_epsilon(lon * scale) as i32,
            floor_with_epsilon(lat * scale) as i32,
        )
    }

    /// Extent of a grid tile; the inverse of `three_dep_key`.
    pub(crate) fn three_dep_bounds_for_key(
        &self,
        key: (i32, i32),
        config: &TerrainManagerConfig,
    ) -> RasterBounds {
        let tile_deg = Self::effective_tile_degrees(config.three_dep_target_resolution_m);
        RasterBounds {
            west: key.0 as f64 * tile_deg,
            south: key.1 as f64 * tile_deg,
            east: (key.0 + 1) as f64 * tile_deg,
            north: (key.1 + 1) as f64 * tile_deg,
        }
    }

    /// Pixel `(width, height)` to request: extent in metres over the target
    /// resolution, scaled uniformly down if either axis passes `THREE_DEP_TILE_PX`,
    /// and never under 32 px. Longitude metres use the mid-latitude cosine.
    fn export_image_size(bounds: RasterBounds, target_resolution_m: f64) -> (u32, u32) {
        let mid_lat = (bounds.south + bounds.north) * 0.5;
        let width_m =
            111_320.0 * mid_lat.to_radians().cos().abs().max(0.01) * bounds.width_degrees().abs();
        let height_m = 111_320.0 * bounds.height_degrees().abs();
        let target = target_resolution_m.max(0.5);
        // Hard cap at the reliable generation ceiling regardless of tile size.
        let max_px = THREE_DEP_TILE_PX;

        let unconstrained_w = ((width_m / target).ceil() as u32).max(32);
        let unconstrained_h = ((height_m / target).ceil() as u32).max(32);

        let scale = if unconstrained_w > max_px || unconstrained_h > max_px {
            let scale_w = max_px as f64 / unconstrained_w as f64;
            let scale_h = max_px as f64 / unconstrained_h as f64;
            scale_w.min(scale_h)
        } else {
            1.0
        };

        let width_px = (((unconstrained_w as f64) * scale).round() as u32).clamp(32, max_px);
        let height_px = (((unconstrained_h as f64) * scale).round() as u32).clamp(32, max_px);
        (width_px, height_px)
    }

    /// The `exportImage` JSON-request URL for `bounds`, plus the pixel size it asks for.
    pub(crate) fn usgs_3dep_url(
        bounds: RasterBounds,
        target_resolution_m: f64,
    ) -> (String, u32, u32) {
        let (width_px, height_px) = Self::export_image_size(bounds, target_resolution_m);

        let mut url = reqwest::Url::parse(
            "https://elevation.nationalmap.gov/arcgis/rest/services/3DEPElevation/ImageServer/exportImage"
        ).expect("valid 3DEP export URL");
        url.query_pairs_mut()
            .append_pair(
                "bbox",
                &format!(
                    "{:.6},{:.6},{:.6},{:.6}",
                    bounds.west, bounds.south, bounds.east, bounds.north
                ),
            )
            .append_pair("bboxSR", "4326")
            .append_pair("imageSR", "4326")
            .append_pair("size", &format!("{},{}", width_px, height_px))
            // Without this the server expands the bbox to match the pixel aspect
            // ratio, so the image covers more latitude than requested and tiles
            // get vertically squashed/duplicated at seams.
            .append_pair("adjustAspectRatio", "false")
            .append_pair("format", "tiff")
            .append_pair("pixelType", "F32")
            .append_pair("interpolation", "RSP_BilinearInterpolation")
            // Two-step export: ask for JSON so the server generates the file and
            // returns its href, which the downloader then fetches. Inline
            // f=image rejects rasters past ~2048px; this reliably reaches the
            // generation ceiling (~4000px).
            .append_pair("f", "json");
        (url.to_string(), width_px, height_px)
    }

    /// Forget any cached failure for the tile and try again within provider limits.
    /// Blocking; call off the GUI thread.
    pub fn retry_tile_blocking(&self, lat: f64, lon: f64, config: &TerrainManagerConfig) {
        let key = self.three_dep_key(lat, lon, config);
        let cache_key = Self::cache_key(key, config);
        self.store.clear(&cache_key);
        let _ = self.load_tile_by_key(key, config, true);
    }

    /// `retry_tile_blocking` with a shared config snapshot. Blocking; off the UI thread.
    pub(super) fn retry_tile_blocking_snapshot(
        &self,
        lat: f64,
        lon: f64,
        config: &Arc<TerrainManagerConfig>,
    ) {
        let key = self.three_dep_key(lat, lon, config);
        let cache_key = Self::cache_key(key, config);
        self.store.clear(&cache_key);
        let _ = self.load_tile_by_key_snapshot(key, config, true);
    }

    pub fn tile_statuses(
        &self,
        config: &TerrainManagerConfig,
    ) -> Vec<(RasterBounds, TileStatusKind)> {
        self.store
            .statuses()
            .into_iter()
            .filter(|(key, _)| key.1 == Self::source_identity(config))
            .map(|(key, kind)| (self.three_dep_bounds_for_key(key.0, config), kind))
            .collect()
    }

    pub(super) fn set_automatic_cache(&self, automatic: bool) {
        self.store.set_automatic_cache(automatic);
    }

    pub fn set_cache_budget_bytes(&self, bytes: usize) {
        self.store.set_budget_bytes(bytes);
    }

    pub fn cached_bytes(&self) -> usize {
        self.store.cached_bytes()
    }

    pub fn ready_generation(&self) -> u64 {
        self.store.ready_generation()
    }

    #[cfg(test)]
    pub fn download_attempts(&self) -> usize {
        self.downloader
            .download_attempts
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::terrain::{ElevationSource, TerrainManager};

    #[test]
    #[ignore = "downloads live 3DEP tiles"]
    fn test_seattle_link_crosses_3dep_tiles() {
        // Exercise the dynamic exportImage source specifically.
        let config = TerrainManagerConfig {
            enable_3dep: true,
            enable_3dep_s3_mirror: false,
            ..Default::default()
        };
        let tm = TerrainManager::with_config(None, config);

        // About 12 km from Beacon Hill to Phinney Ridge, crossing the dynamic
        // 3DEP tile grid within Seattle.
        let lat1 = 47.575;
        let lon1 = -122.315;
        let lat2 = 47.680;
        let lon2 = -122.355;

        println!("[Test] Starting 12 km link profile calculation in Seattle...");
        let profile = tm.generate_profile_samples(lat1, lon1, lat2, lon2, 100, None, 0);

        assert_eq!(profile.len(), 100);

        // Verify that we are hitting 3DEP source for these US points
        let count_3dep = profile
            .iter()
            .filter(|p| p.source == ElevationSource::Us3dep)
            .count();
        println!(
            "[Test] Generated 100 profile points. 3DEP points: {}",
            count_3dep
        );

        // We expect successful 3DEP downloads/caches
        assert!(
            count_3dep > 0,
            "Expected at least some 3DEP terrain elevation samples"
        );

        // Verify that the correct tiles covering the endpoints were downloaded or loaded from cache
        let config = tm.config();
        let provider = Us3depProvider::new(
            tm.cache_dir().to_path_buf(),
            reqwest::blocking::Client::new(),
            FetchLimits::default(),
        );
        let bounds_a =
            provider.three_dep_bounds_for_key(provider.three_dep_key(lat1, lon1, &config), &config);
        let bounds_b =
            provider.three_dep_bounds_for_key(provider.three_dep_key(lat2, lon2, &config), &config);

        let path1 = provider.tile_path(bounds_a);
        let path2 = provider.tile_path(bounds_b);
        assert_ne!(path1, path2, "Seattle endpoints must span two 3DEP tiles");

        assert!(
            path1.exists(),
            "Tile for point A ({:?}) should exist on disk at {:?}",
            bounds_a,
            path1
        );
        assert!(
            path2.exists(),
            "Tile for point B ({:?}) should exist on disk at {:?}",
            bounds_b,
            path2
        );
    }

    /// Covers the in-flight collapse in the shared [`Downloader`], which every
    /// tile provider reaches through `self.downloader`. The GLO30 and legacy-HGT
    /// providers used to carry byte-identical copies of this test; they add no
    /// coverage, because the guard they exercise lives here.
    ///
    /// Not part of the default run: it downloads a real 3DEP tile, and it reads
    /// `download_attempts` through the process-wide `DOWNLOAD_CONTROL`
    /// singleton, which the `download_tracker` pause/offline tests mutate
    /// concurrently. A refused ticket short-circuits before the attempt counter
    /// is incremented, so the count is a function of test scheduling.
    #[test]
    #[ignore = "downloads a real 3DEP tile; attempt count races the global download control"]
    fn test_us3dep_deduplication() {
        let config = TerrainManagerConfig::default();

        let cache_dir = std::env::temp_dir().join(format!(
            "test_us3dep_dedup_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let provider = Us3depProvider::new(
            cache_dir.clone(),
            reqwest::blocking::Client::new(),
            FetchLimits::default(),
        );

        let lat = 47.61;
        let lon = -122.33;

        let mut handles = Vec::new();
        for _ in 0..20 {
            let p = provider.clone();
            let c = config.clone();
            handles.push(std::thread::spawn(move || {
                p.get_elevation(lat, lon, &c, true);
            }));
        }

        for h in handles {
            let _ = h.join();
        }

        let attempts = provider.download_attempts();
        assert_eq!(
            attempts, 1,
            "Expected exactly 1 download attempt for concurrent requests for the same tile"
        );

        let _ = std::fs::remove_dir_all(&cache_dir);
    }
}
