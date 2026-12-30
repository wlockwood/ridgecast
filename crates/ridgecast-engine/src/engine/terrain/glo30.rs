use super::fetcher::{
    self, Downloader, FetchLimits, FetchOutcome, MirrorSnapshot, SourceTileKey, TileFetchResult,
    TileLookup, TileSlot, TileStatusKind, TileStore,
};
use super::{RasterBounds, TerrainManagerConfig, TerrainTile, geotiff, inventory};
use crate::engine::geodata_sources::MirrorEndpoint;
use reqwest::blocking::Client;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

const LOG_LABEL: &str = "Terrain GLO-30";
/// A 1° GLO-30 tile decodes to a 3600² `f32` grid (~52 MB).
pub const NOMINAL_TILE_DECODED_BYTES: usize = 3600 * 3600 * 4;
/// Pixels per axis in a GLO-30 tile: 1 arc-second over one degree.
pub(crate) const TILE_PX: u32 = 3600;
/// Directory under the terrain cache root that holds this source's tiles.
pub(crate) const CACHE_SUBDIR: &str = "glo30";

/// (store identity, mirror-set identity, tile).
type LastTile = Option<(u64, [u8; 32], Arc<TerrainTile>)>;

thread_local! {
    // Per-thread memo of the last tile sampled: consecutive samples along a path land
    // in the same tile, so this skips the store's locks. It is checked against the
    // store and mirror identities so a forked or re-configured provider never reuses it.
    static LAST_GLO30_TILE: std::cell::RefCell<LastTile> = const { std::cell::RefCell::new(None) };
}

/// Copernicus GLO-30 (30 m, global) tile provider with mirror failover.
///
/// Tiles are keyed by (lon_floor, lat_floor) of the 1° tile, paired with the mirror-set
/// identity so changing mirrors never serves tiles fetched under the old set.
#[derive(Clone)]
pub struct Glo30Provider {
    cache_dir: PathBuf,
    store: Arc<TileStore<SourceTileKey, TerrainTile>>,
    downloader: Arc<Downloader>,
    mirrors: Arc<RwLock<Arc<MirrorSnapshot>>>,
}

impl Glo30Provider {
    /// Keep shared download limits and claims, but discard resident samples.
    pub(super) fn fork_for_link_cache(&self, budget_bytes: usize) -> Self {
        LAST_GLO30_TILE.with(|cell| *cell.borrow_mut() = None);
        let mut fresh = self.fork_for_site_scan();
        fresh.store = self
            .store
            .fork_with_current_disk_tiles(budget_bytes)
            .managed();
        fresh
    }

    /// Keeps the tiles `worker` decoded from unchanged files for later forks.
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

    pub fn new(
        cache_dir: PathBuf,
        client: impl Into<Option<Client>>,
        limits: FetchLimits,
        mirrors: Vec<MirrorEndpoint>,
    ) -> Self {
        std::fs::create_dir_all(cache_dir.join(CACHE_SUBDIR)).unwrap_or_default();
        Self {
            cache_dir,
            store: TileStore::with_limits(LOG_LABEL, limits),
            downloader: Arc::new(Downloader::new(
                LOG_LABEL,
                "GLO-30",
                client,
                limits.max_concurrent_downloads,
            )),
            mirrors: Arc::new(RwLock::new(Arc::new(MirrorSnapshot::new(mirrors)))),
        }
    }

    /// Elevation in metres, or `None` when the tile is unavailable. With
    /// `allow_blocking_download` a worker thread waits for the download; the UI thread
    /// never does (see `load_tile_by_key`).
    pub fn get_elevation(
        &self,
        lat: f64,
        lon: f64,
        config: &TerrainManagerConfig,
        allow_blocking_download: bool,
    ) -> Option<f64> {
        match self.load_tile_for_point(lat, lon, allow_blocking_download) {
            TileFetchResult::Ready(tile) => tile.sample(lat, lon),
            // Only a *confirmed* missing tile means ocean. A failed or pending
            // download must not silently report 0 m.
            TileFetchResult::NoData if config.assume_missing_glo30_tiles_are_ocean => Some(0.0),
            _ => None,
        }
    }

    /// Sample from locally available data only — RAM, or a background decode
    /// of an already-downloaded tile. Never starts a network download.
    /// Returns `Some(0.0)` for a confirmed-missing (ocean) tile so map
    /// rendering shows sea level rather than fallback there.
    pub fn get_elevation_cached(
        &self,
        lat: f64,
        lon: f64,
        config: &TerrainManagerConfig,
    ) -> Option<f64> {
        if let Some((store_id, source_id, ref tile)) =
            LAST_GLO30_TILE.with(|cell| cell.borrow().clone())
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
                LAST_GLO30_TILE.with(|cell| {
                    *cell.borrow_mut() = Some((self.store.identity(), cache_key.1, tile.clone()))
                });
                tile.sample(lat, lon)
            }
            TileLookup::NoData if config.assume_missing_glo30_tiles_are_ocean => Some(0.0),
            TileLookup::Miss
                if self
                    .store
                    .file_on_disk(&cache_key, || self.tile_path(key).exists()) =>
            {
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
            LAST_GLO30_TILE.with(|cell| cell.borrow().clone())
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
            LAST_GLO30_TILE.with(|cell| {
                *cell.borrow_mut() = Some((self.store.identity(), cache_key.1, t.clone()));
            });
        }
        loaded
    }

    /// Worker-only disk inspection: decodes an on-disk tile inline (blocking) but never
    /// downloads. Missing/ocean assumptions are not sampled data, so a missing tile is
    /// `None` here, not 0 m.
    pub(crate) fn get_elevation_cached_worker(&self, lat: f64, lon: f64) -> Option<f64> {
        let key = (lon.floor() as i32, lat.floor() as i32);
        self.load_tile_cached_worker(key)?.sample(lat, lon)
    }

    pub(super) fn resident_tile(&self, key: (i32, i32)) -> Option<Arc<TerrainTile>> {
        match self.store.lookup(&self.cache_key(key)) {
            TileLookup::Ready(tile) => Some(tile),
            _ => None,
        }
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
            .file_on_disk(&cache_key, || self.tile_path(key).is_file())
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

    /// Loads the tile for a (lon_floor, lat_floor) key. Blocks only when asked to and
    /// when not on the main thread.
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

    pub(crate) fn is_tile_on_disk(&self, key: (i32, i32)) -> bool {
        self.tile_path(key).exists()
    }

    pub(super) fn tile_path(&self, key: (i32, i32)) -> std::path::PathBuf {
        self.cache_dir
            .join(CACHE_SUBDIR)
            .join(format!("{}.tif", Self::glo30_base_name(key.1, key.0)))
    }

    /// The tile a cached file name describes, or `None` when the name is not
    /// one this provider writes. Lets the tile manager recover a tile's extent
    /// from the cache directory alone, without decoding the raster.
    pub(crate) fn bounds_from_cache_file_name(name: &str) -> Option<RasterBounds> {
        let corner = name
            .strip_prefix("Copernicus_DSM_COG_10_")?
            .strip_suffix("_DEM.tif")?;
        // `N47_00_W123_00`: the `00` fields are the fractional arc-minutes of
        // the corner, which are always zero for the 1° products.
        let (latitude, longitude) = corner.split_once("_00_")?;
        let longitude = longitude.strip_suffix("_00")?;
        let lat_floor = inventory::signed_degrees(latitude, 'N', 'S')?;
        let lon_floor = inventory::signed_degrees(longitude, 'E', 'W')?;
        Some(Self::bounds_for_key((lon_floor, lat_floor)))
    }

    /// Where a cached tile was downloaded from: the first enabled configured
    /// mirror, which is the one a re-download would try first. Falls back to
    /// the compiled default when the user has disabled or cleared every entry,
    /// so the tile manager still names a plausible origin.
    pub(crate) fn source_uri(bounds: RasterBounds, mirrors: &[MirrorEndpoint]) -> String {
        let key = Self::key_for_bounds(bounds);
        let cog_name = Self::glo30_base_name(key.1, key.0);
        mirrors
            .iter()
            .find_map(|mirror| Self::render_mirror(mirror, &cog_name))
            .unwrap_or_else(|| Self::mirror_urls(&cog_name).remove(0))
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
        let base_name = Self::glo30_base_name(key.1, key.0);
        let path = self.tile_path(key);

        if let Some(result) = self.try_decode_disk(key) {
            return result;
        }

        let urls = self.configured_mirror_urls(&base_name);
        if urls.is_empty() {
            eprintln!("[{LOG_LABEL}] No enabled GLO-30 mirrors are configured.");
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
            "30m (3600x3600)",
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
            // Copernicus simply has no tile for open ocean — a 404 is the
            // normal "this is water" answer.
            FetchOutcome::NoData => (TileSlot::NoData, 0),
            FetchOutcome::Transient { retry_after } => (TileSlot::Failed { retry_after }, 0),
        }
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

    /// Copernicus tile stem for a 1° cell's south-west corner, e.g.
    /// `Copernicus_DSM_COG_10_N47_00_W123_00_DEM`.
    fn glo30_base_name(lat_floor: i32, lon_floor: i32) -> String {
        let ns = if lat_floor >= 0 { 'N' } else { 'S' };
        let ew = if lon_floor >= 0 { 'E' } else { 'W' };
        let lat = lat_floor.abs();
        let lon = lon_floor.abs();
        format!(
            "Copernicus_DSM_COG_10_{}{:02}_00_{}{:03}_00_DEM",
            ns, lat, ew, lon
        )
    }

    /// Independent hosts of the identical Copernicus GLO-30 tiles, tried in
    /// order for failover. AWS names tiles `Copernicus_DSM_COG_10_...`;
    /// OpenTopography drops the `COG_` segment, so its filename differs.
    fn mirror_urls(cog_name: &str) -> Vec<String> {
        let ot_name = cog_name.replace("_COG_", "_");
        vec![
            // 1: AWS Open Data (us-east-1)
            format!("https://copernicus-dem-30m.s3.amazonaws.com/{cog_name}/{cog_name}.tif"),
            // 2: same bucket via its home region (eu-central-1) edge
            format!(
                "https://copernicus-dem-30m.s3.eu-central-1.amazonaws.com/{cog_name}/{cog_name}.tif"
            ),
            // 3: OpenTopography (SDSC) — independent host
            format!("https://opentopography.s3.sdsc.edu/raster/COP30/COP30_hh/{ot_name}.tif"),
        ]
    }

    fn configured_mirror_urls(&self, cog_name: &str) -> Vec<String> {
        self.mirrors
            .read()
            .unwrap()
            .endpoints
            .iter()
            .filter_map(|mirror| Self::render_mirror(mirror, cog_name))
            .collect()
    }

    /// The placeholders a GLO-30 endpoint template may use. Shared so the tile
    /// manager's reported origin cannot drift from the URL actually fetched.
    fn render_mirror(mirror: &MirrorEndpoint, cog_name: &str) -> Option<String> {
        let cop30_name = cog_name.replace("_COG_", "_");
        mirror.render(&[("{cog}", cog_name), ("{cop30}", &cop30_name)])
    }

    /// Forget any cached failure for the tile and try again within provider limits.
    /// Blocking; call off the GUI thread.
    pub fn retry_tile_blocking(&self, lat: f64, lon: f64) {
        let key = (lon.floor() as i32, lat.floor() as i32);
        let cache_key = self.cache_key(key);
        self.store.clear(&cache_key);
        let _ = self.load_tile_by_key(key, true);
    }

    /// Status of tiles under the current mirror set only.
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

    #[test]
    fn test_glo30_mirror_urls() {
        // N47 W123 tile across all three mirrors. AWS uses the COG name;
        // OpenTopography drops the COG_ segment.
        let cog = Glo30Provider::glo30_base_name(47, -123);
        assert_eq!(cog, "Copernicus_DSM_COG_10_N47_00_W123_00_DEM");
        let urls = Glo30Provider::mirror_urls(&cog);
        assert_eq!(urls.len(), 3);
        assert_eq!(
            urls[0],
            "https://copernicus-dem-30m.s3.amazonaws.com/Copernicus_DSM_COG_10_N47_00_W123_00_DEM/Copernicus_DSM_COG_10_N47_00_W123_00_DEM.tif"
        );
        assert!(urls[1].contains("s3.eu-central-1.amazonaws.com"));
        assert_eq!(
            urls[2],
            "https://opentopography.s3.sdsc.edu/raster/COP30/COP30_hh/Copernicus_DSM_10_N47_00_W123_00_DEM.tif"
        );
    }

    /// Verifies mirror rollover end-to-end: a bogus first host (DNS failure ⇒
    /// retryable) must roll over to a working mirror and still commit the tile.
    /// Ignored by default (network + a real tile download); run with:
    ///   cargo test test_mirror_failover_rolls_over -- --ignored --nocapture
    #[test]
    #[ignore]
    fn test_mirror_failover_rolls_over() {
        let dir = std::env::temp_dir().join(format!(
            "test_glo30_failover_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("failover.tif");
        let bounds = Glo30Provider::bounds_for_key((-123, 47));

        let downloader = super::Downloader::new(
            "Terrain GLO-30 (failover test)",
            "GLO-30",
            reqwest::blocking::Client::new(),
            2,
        );

        // Mirror 1: a host that can't resolve → connection error → retryable.
        // Mirror 2: the real AWS tile.
        let urls = vec![
            "https://this-mirror-does-not-exist.invalid/tile.tif".to_string(),
            "https://copernicus-dem-30m.s3.amazonaws.com/Copernicus_DSM_COG_10_N47_00_W123_00_DEM/Copernicus_DSM_COG_10_N47_00_W123_00_DEM.tif".to_string(),
        ];

        let outcome = downloader.fetch_mirrors(&urls, &dest, bounds, "30m", None, &|tmp| {
            geotiff::load_geotiff_tile(tmp, bounds, "failover")
        });

        assert!(
            matches!(outcome, FetchOutcome::Committed(_)),
            "expected rollover to the working mirror to commit the tile"
        );
        assert!(dest.exists(), "committed tile should be on disk");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
