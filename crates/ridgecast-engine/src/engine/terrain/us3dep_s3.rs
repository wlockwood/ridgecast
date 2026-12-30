use super::fetcher::{
    self, Downloader, FetchLimits, FetchOutcome, MirrorSnapshot, SourceTileKey, TileFetchResult,
    TileLookup, TileSlot, TileStatusKind, TileStore,
};
use super::overview::{OverviewLookup, OverviewStore};
use super::{RasterBounds, TerrainTile, geotiff, inventory};
use crate::engine::geodata_sources::MirrorEndpoint;
use reqwest::blocking::Client;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

const LOG_LABEL: &str = "Terrain 3DEP-10m";
/// A 1° staged 1/3 arc-second tile decodes to a 10812² `f32` grid (~467 MB).
/// Used for pre-flight cache estimates; the real size comes from the file.
pub const NOMINAL_TILE_DECODED_BYTES: usize = 10812 * 10812 * 4;
/// Pixels per axis in a staged 1/3 arc-second tile.
pub(crate) const TILE_PX: u32 = 10812;
/// Directory under the terrain cache root that holds this source's tiles.
pub(crate) const CACHE_SUBDIR: &str = "3dep13";
/// Directory beside it holding the derived ~100 m overviews; see `overview`.
pub(crate) const OVERVIEW_SUBDIR: &str = "3dep13_overview";
/// Independent hosts of the same USGS staged 1/3 arc-second products, tried in
/// order for failover. All serve identical GeoTIFFs at the same path layout.
/// 1: AWS us-east-1 (The National Map); 2: USGS's own delivery host (separate
/// infra); 3: AWS us-west-2 regional endpoint.
const S3_BASE_URLS: &[&str] = &[
    "https://prd-tnm.s3.amazonaws.com/StagedProducts/Elevation/13/TIFF/current",
    "https://rockyweb.usgs.gov/vdelivery/Datasets/Staged/Elevation/13/TIFF/current",
    "https://prd-tnm.s3.us-west-2.amazonaws.com/StagedProducts/Elevation/13/TIFF/current",
];

type LastTile = Option<(u64, [u8; 32], Arc<TerrainTile>)>;

thread_local! {
    static LAST_S3_TILE: std::cell::RefCell<LastTile> = const { std::cell::RefCell::new(None) };
}

/// Static mirror of USGS 3DEP: the seamless 1/3 arc-second (~10 m) DEM as
/// 1°x1° Cloud-Optimized GeoTIFFs on the public `prd-tnm` S3 bucket.
///
/// Each tile is ~400-450 MB but covers the same area as ~400 exportImage
/// tiles, downloads without the rate limits of the dynamic USGS ArcGIS
/// service, and never changes underneath us. Used as bulk-prefetch and as the
/// fallback when exportImage fails.
///
/// Key is (lon_floor, lat_floor) of the 1° cell.
#[derive(Clone)]
pub struct Us3depS3Provider {
    cache_dir: PathBuf,
    store: Arc<TileStore<SourceTileKey, TerrainTile>>,
    downloader: Arc<Downloader>,
    mirrors: Arc<RwLock<Arc<MirrorSnapshot>>>,
    overview: Arc<OverviewStore>,
}

impl Us3depS3Provider {
    /// Keep shared download limits and claims, but discard resident samples.
    pub(super) fn fork_for_link_cache(&self, budget_bytes: usize) -> Self {
        LAST_S3_TILE.with(|cell| *cell.borrow_mut() = None);
        let mut fresh = self.fork_for_site_scan();
        fresh.store = self
            .store
            .fork_with_current_disk_tiles(budget_bytes)
            .managed();
        fresh
    }

    pub(super) fn adopt_current_disk_tiles(&self, worker: &Self) {
        self.store.adopt_current_disk_tiles(&worker.store);
    }

    /// Shares the store but pins the current mirror set, so a concurrent `set_mirrors`
    /// cannot change the cache key or URLs partway through one load.
    pub(super) fn fork_for_site_scan(&self) -> Self {
        let mut frozen = self.clone();
        frozen.mirrors = Arc::new(RwLock::new(self.mirrors.read().unwrap().clone()));
        frozen
    }

    fn cache_key(&self, key: (i32, i32)) -> SourceTileKey {
        (key, self.mirrors.read().unwrap().identity)
    }

    pub fn new(cache_dir: PathBuf, limits: FetchLimits, mirrors: Vec<MirrorEndpoint>) -> Self {
        let overview_dir = cache_dir.join(OVERVIEW_SUBDIR);
        std::fs::create_dir_all(cache_dir.join(CACHE_SUBDIR)).unwrap_or_default();
        // Own HTTP client: reqwest's timeout covers the whole request, and a
        // ~400 MB body needs far longer than the small dynamic tiles get.
        let client = Client::builder()
            .timeout(Duration::from_secs(1800))
            .user_agent("ridgecast-terrain/1.0")
            .build()
            .inspect_err(|e| {
                eprintln!(
                    "Could not initialize 3DEP S3 downloads. Cached data remains available. {e}"
                )
            })
            .ok();
        Self {
            cache_dir,
            store: TileStore::with_limits(LOG_LABEL, limits),
            // Bulk files saturate bandwidth quickly; more than 2 at once just
            // slows them all down.
            downloader: Arc::new(Downloader::new(
                LOG_LABEL,
                "3DEP-10m",
                client,
                limits.max_concurrent_downloads.min(2),
            )),
            mirrors: Arc::new(RwLock::new(Arc::new(MirrorSnapshot::new(mirrors)))),
            overview: Arc::new(OverviewStore::new(overview_dir)),
        }
    }

    /// Elevation in metres, or `None` unless the 1° tile is ready. A blocking
    /// download (~400 MB) only happens off the main thread.
    pub fn get_elevation(&self, lat: f64, lon: f64, allow_blocking_download: bool) -> Option<f64> {
        match self.load_tile_for_point(lat, lon, allow_blocking_download) {
            TileFetchResult::Ready(tile) => tile.sample(lat, lon),
            _ => None,
        }
    }

    /// Sample from locally available data only — RAM, or a background decode
    /// of an already-downloaded tile. Never starts a network download: this
    /// runs while the primary source is still downloading, where kicking off
    /// a 400 MB fetch would be wildly disproportionate.
    pub fn get_elevation_cached(&self, lat: f64, lon: f64) -> Option<f64> {
        if let Some((store_id, source_id, ref tile)) =
            LAST_S3_TILE.with(|cell| cell.borrow().clone())
            && store_id == self.store.identity()
            && source_id == self.mirrors.read().unwrap().identity
            && tile.bounds.contains(lat, lon)
        {
            return tile.sample(lat, lon);
        }
        let key = (lon.floor() as i32, lat.floor() as i32);
        let cache_key = self.cache_key(key);
        match self.store.lookup(&cache_key) {
            TileLookup::Ready(tile) => {
                LAST_S3_TILE.with(|cell| {
                    *cell.borrow_mut() = Some((self.store.identity(), cache_key.1, tile.clone()));
                });
                tile.sample(lat, lon)
            }
            TileLookup::Miss
                if self
                    .store
                    .file_on_disk(&cache_key, || self.is_tile_on_disk(key)) =>
            {
                // Decode it in the background so upcoming frames can use it.
                let this = self.fork_for_site_scan();
                let cache_key = this.cache_key(key);
                let _ = fetcher::load_or_fetch(&self.store, cache_key, false, move || {
                    this.fetch_tile_local(key)
                });
                None
            }
            _ => None,
        }
    }

    fn load_tile_for_point(
        &self,
        lat: f64,
        lon: f64,
        allow_blocking_download: bool,
    ) -> TileFetchResult<TerrainTile> {
        if let Some((store_id, source_id, ref tile)) =
            LAST_S3_TILE.with(|cell| cell.borrow().clone())
            && store_id == self.store.identity()
            && source_id == self.mirrors.read().unwrap().identity
            && tile.bounds.contains(lat, lon)
        {
            return TileFetchResult::Ready(tile.clone());
        }

        let key = (lon.floor() as i32, lat.floor() as i32);
        let frozen = self.fork_for_site_scan();
        let cache_key = frozen.cache_key(key);
        let loaded = frozen.load_tile_by_key(key, allow_blocking_download);
        if let TileFetchResult::Ready(ref t) = loaded {
            LAST_S3_TILE.with(|cell| {
                *cell.borrow_mut() = Some((self.store.identity(), cache_key.1, t.clone()));
            });
        }
        loaded
    }

    /// Worker-only disk inspection, including cold-cache decoding.
    pub(crate) fn get_elevation_cached_worker(&self, lat: f64, lon: f64) -> Option<f64> {
        let key = (lon.floor() as i32, lat.floor() as i32);
        self.load_tile_cached_worker(key)?.sample(lat, lon)
    }

    pub(super) fn scene_dependency(
        &self,
        key: (i32, i32),
        spacing_m: f64,
    ) -> TileFetchResult<TerrainTile> {
        fetcher::load_scene_tiff_dependency(
            &self.store,
            self.cache_key(key),
            &self.tile_path(key),
            Self::bounds_for_key(key),
            spacing_m,
        )
    }

    pub(super) fn load_tile_cached_worker(&self, key: (i32, i32)) -> Option<Arc<TerrainTile>> {
        let cache_key = self.cache_key(key);
        match self.store.lookup(&cache_key) {
            TileLookup::Ready(tile) => return Some(tile),
            TileLookup::Miss => {}
            _ => return None,
        }
        if !self
            .store
            .file_on_disk(&cache_key, || self.is_tile_on_disk(key))
        {
            return None;
        }
        let this = self.fork_for_site_scan();
        let cache_key = this.cache_key(key);
        match fetcher::load_or_fetch(&self.store, cache_key, true, move || {
            this.fetch_tile_local(key)
        }) {
            TileFetchResult::Ready(tile) => Some(tile),
            _ => None,
        }
    }

    /// Loads the 1° tile for a (lon_floor, lat_floor) key. Blocks only when asked to
    /// and when not on the main thread.
    pub(crate) fn load_tile_by_key(
        &self,
        key: (i32, i32),
        allow_blocking_download: bool,
    ) -> TileFetchResult<TerrainTile> {
        // The GUI thread must never block on network/disk.
        let allow_blocking = allow_blocking_download && !crate::engine::terrain::is_main_thread();

        let this = self.fork_for_site_scan();
        let cache_key = this.cache_key(key);
        fetcher::load_or_fetch(&self.store, cache_key, allow_blocking, move || {
            this.fetch_tile(key)
        })
    }

    /// Decode the on-disk copy of `key`, if any. `None` means "not usable
    /// from disk" (missing, or corrupt and now deleted).
    fn try_decode_disk(&self, key: (i32, i32)) -> Option<(TileSlot<TerrainTile>, usize)> {
        let bounds = Self::bounds_for_key(key);
        let path = self.tile_path(key);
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
                        .record_decoded_from(self.cache_key(key), &path, stamp);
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
    fn fetch_tile_local(&self, key: (i32, i32)) -> (TileSlot<TerrainTile>, usize) {
        if let Some(result) = self.try_decode_disk(key) {
            return result;
        }
        // File vanished between the caller's disk check and now. Brief
        // negative cache; the download-allowed path retries after it expires.
        (
            TileSlot::Failed {
                retry_after: fetcher::current_time_secs() + 30,
            },
            0,
        )
    }

    /// Runs with the in-flight claim held: disk cache first, then download.
    fn fetch_tile(&self, key: (i32, i32)) -> (TileSlot<TerrainTile>, usize) {
        let bounds = Self::bounds_for_key(key);
        let path = self.tile_path(key);

        if let Some(result) = self.try_decode_disk(key) {
            return result;
        }

        let base = Self::tile_base_name(key);
        let urls: Vec<String> = self
            .mirrors
            .read()
            .unwrap()
            .endpoints
            .iter()
            .filter_map(|mirror| mirror.render(&[("{tile}", &base)]))
            .collect();
        if urls.is_empty() {
            eprintln!("[{LOG_LABEL}] No enabled 3DEP S3 mirrors are configured.");
            return (
                TileSlot::Failed {
                    retry_after: fetcher::current_time_secs() + 30,
                },
                0,
            );
        }
        let outcome = self.downloader.fetch_mirrors(
            &urls,
            &path,
            bounds,
            "10m (1/3 arc-second)",
            None, // S3 provides Content-Length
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
            // No staged product for this cell (open ocean, non-US territory).
            FetchOutcome::NoData => (TileSlot::NoData, 0),
            FetchOutcome::Transient { retry_after } => (TileSlot::Failed { retry_after }, 0),
        }
    }

    /// USGS names 1/3" tiles by their north-west corner: the cell spanning
    /// 47..48N, 123..122W is `n48w123`.
    fn tile_base_name(key: (i32, i32)) -> String {
        let (lon_floor, lat_floor) = key;
        let north_corner = lat_floor + 1;
        let ns = if north_corner >= 0 { 'n' } else { 's' };
        let ew = if lon_floor >= 0 { 'e' } else { 'w' };
        format!(
            "{}{:02}{}{:03}",
            ns,
            north_corner.abs(),
            ew,
            lon_floor.abs()
        )
    }

    /// The full 1° cell whose south-west corner is the integer `(lon, lat)` key.
    fn bounds_for_key(key: (i32, i32)) -> RasterBounds {
        RasterBounds {
            west: key.0 as f64,
            south: key.1 as f64,
            east: key.0 as f64 + 1.0,
            north: key.1 as f64 + 1.0,
        }
    }

    pub(super) fn tile_path(&self, key: (i32, i32)) -> PathBuf {
        self.cache_dir
            .join(CACHE_SUBDIR)
            .join(format!("USGS_13_{}.tif", Self::tile_base_name(key)))
    }

    /// The tile a cached file name describes, or `None` when the name is not
    /// one this provider writes. Lets the tile manager recover a tile's extent
    /// from the cache directory alone, without decoding the raster.
    pub(crate) fn bounds_from_cache_file_name(name: &str) -> Option<RasterBounds> {
        let base = name.strip_prefix("USGS_13_")?.strip_suffix(".tif")?;
        let (north_corner, lon_floor) = inventory::corner_degrees(base)?;
        Some(Self::bounds_for_key((lon_floor, north_corner - 1)))
    }

    /// Where a cached tile was downloaded from: the first enabled configured
    /// mirror, which is the one a re-download would try first. Falls back to
    /// the compiled default when the user has disabled or cleared every entry,
    /// so the tile manager still names a plausible origin.
    pub(crate) fn source_uri(bounds: RasterBounds, mirrors: &[MirrorEndpoint]) -> String {
        let base = Self::tile_base_name(Self::key_for_bounds(bounds));
        mirrors
            .iter()
            .find_map(|mirror| mirror.render(&[("{tile}", &base)]))
            .unwrap_or_else(|| format!("{}/{}/USGS_13_{}.tif", S3_BASE_URLS[0], base, base))
    }

    /// Drops the decoded copy of a tile, so the next sample reloads it from
    /// disk or re-downloads it rather than serving data that is no longer there.
    pub(crate) fn forget_tile(&self, bounds: RasterBounds) {
        self.store
            .clear(&self.cache_key(Self::key_for_bounds(bounds)));
    }

    pub(crate) fn release_tile_grace(&self, key: (i32, i32)) {
        self.store.release_grace(&self.cache_key(key));
    }

    fn key_for_bounds(bounds: RasterBounds) -> (i32, i32) {
        (bounds.west.floor() as i32, bounds.south.floor() as i32)
    }

    pub(crate) fn is_tile_on_disk(&self, key: (i32, i32)) -> bool {
        self.tile_path(key).exists()
    }

    /// Forget any cached failure for the tile and try again within provider limits.
    /// Blocking; call off the GUI thread.
    pub fn retry_tile_blocking(&self, lat: f64, lon: f64) {
        let key = (lon.floor() as i32, lat.floor() as i32);
        let cache_key = self.cache_key(key);
        self.store.clear(&cache_key);
        let _ = self.load_tile_by_key(key, true);
    }

    pub fn tile_statuses(&self) -> Vec<(RasterBounds, TileStatusKind)> {
        let identity = self.mirrors.read().unwrap().identity;
        self.store
            .statuses()
            .into_iter()
            .filter(|(key, _)| key.1 == identity)
            .map(|(key, kind)| (Self::bounds_for_key(key.0), kind))
            .collect()
    }

    pub(super) fn set_automatic_cache(&self, automatic: bool) {
        self.store.set_automatic_cache(automatic);
    }

    pub fn set_cache_budget_bytes(&self, bytes: usize) {
        self.store.set_budget_bytes(bytes);
    }

    /// Replaces the mirror list. Tiles cached under the old list stop being served.
    pub fn set_mirrors(&self, mirrors: Vec<MirrorEndpoint>) {
        *self.mirrors.write().unwrap() = Arc::new(MirrorSnapshot::new(mirrors));
    }

    pub fn cached_bytes(&self) -> usize {
        self.store.cached_bytes()
    }

    pub fn ready_generation(&self) -> u64 {
        self.store.ready_generation() + self.overview.generation()
    }

    /// The ~100 m overview of the 1° tile `key`, for views whose pixels are far coarser than
    /// the 10 m source. Reads only the tile already on disk; never downloads, and the build
    /// runs on a background thread.
    pub(crate) fn overview(&self, key: (i32, i32)) -> OverviewLookup {
        self.overview.lookup(key, &self.tile_path(key))
    }

    /// Cache-only exact minimum elevation for a 1° tile (from resident RAM or a v2 `.ovr` header).
    /// Returns `None` if the tile is missing, tiled, or contains any NoData pixels.
    pub(super) fn cached_tile_exact_min(&self, key: (i32, i32)) -> Option<f64> {
        let cache_key = self.cache_key(key);
        if let TileLookup::Ready(tile) = self.store.lookup(&cache_key)
            && let Some(min_z) = tile.complete_min_elevation()
        {
            return Some(min_z);
        }
        self.overview.exact_min_cached(key, &self.tile_path(key))
    }

    pub(super) fn cached_min_grid(&self, key: (i32, i32)) -> Option<Arc<super::MinElevationGrid>> {
        let cache_key = self.cache_key(key);
        if let TileLookup::Ready(tile) = self.store.lookup(&cache_key)
            && let Some(grid) = super::MinElevationGrid::from_dense_tile(&tile, 180)
        {
            return Some(Arc::new(grid));
        }
        self.overview.min_grid_cached(key, &self.tile_path(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tile_naming() {
        // Seattle area: 47..48N, 123..122W → n48w123
        assert_eq!(Us3depS3Provider::tile_base_name((-123, 47)), "n48w123");
        // Guam: 13..14N, 144..145E → n14e144
        assert_eq!(Us3depS3Provider::tile_base_name((144, 13)), "n14e144");
        // American Samoa: 15..14S, 171..170W → s14w171
        assert_eq!(Us3depS3Provider::tile_base_name((-171, -15)), "s14w171");
        // Equator edge: 0..1N → n01
        assert_eq!(Us3depS3Provider::tile_base_name((-100, 0)), "n01w100");
    }

    #[test]
    fn test_mirror_hosts() {
        // Three independent hosts, all sharing the same staged-products layout.
        assert_eq!(S3_BASE_URLS.len(), 3);
        assert!(S3_BASE_URLS[0].contains("prd-tnm.s3.amazonaws.com"));
        assert!(S3_BASE_URLS[1].contains("rockyweb.usgs.gov"));
        assert!(S3_BASE_URLS[2].contains("s3.us-west-2.amazonaws.com"));
        for host in S3_BASE_URLS {
            assert!(host.ends_with("/Elevation/13/TIFF/current"));
        }
    }

    /// Decode a local file named by the TIFF_DEBUG_PATH env var. Diagnostic
    /// helper for compatibility issues with upstream TIFF encodings.
    #[test]
    #[ignore]
    fn test_decode_local_tiff() {
        let path = std::path::PathBuf::from(
            std::env::var("TIFF_DEBUG_PATH").expect("set TIFF_DEBUG_PATH"),
        );
        let bounds = RasterBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        };
        let tile = geotiff::load_geotiff_tile(&path, bounds, LOG_LABEL);
        match &tile {
            Some(t) => println!(
                "[Test] Decoded {}x{}, bounds {:?}, sample at downtown Seattle: {:?}",
                t.width,
                t.height,
                t.bounds,
                t.sample(47.61, -122.33)
            ),
            None => println!("[Test] Decode failed (see log above)"),
        }
        assert!(tile.is_some());
    }

    /// Full end-to-end pull of one real ~430 MB S3 tile. Ignored by default;
    /// run explicitly with:
    ///   cargo test test_s3_tile_download_and_decode -- --ignored --nocapture
    #[test]
    #[ignore]
    fn test_s3_tile_download_and_decode() {
        let cache_dir = std::env::temp_dir().join(format!(
            "test_us3dep_s3_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let provider = Us3depS3Provider::new(
            cache_dir.clone(),
            FetchLimits::default(),
            crate::engine::geodata_sources::default_us3dep_s3_mirrors(),
        );

        // Downtown Seattle is in the tile USGS_13_n48w123.tif.
        let elev = provider.get_elevation(47.61, -122.33, true);
        println!("[Test] 3DEP-10m elevation at downtown Seattle: {:?}", elev);
        assert!(
            elev.is_some(),
            "Expected an elevation from the S3 1/3 arc-second tile"
        );
        let z = elev.unwrap();
        assert!(
            z > 50.0 && z < 400.0,
            "Elevation {} m is implausible for downtown Seattle",
            z
        );

        let _ = std::fs::remove_dir_all(&cache_dir);
    }
}
