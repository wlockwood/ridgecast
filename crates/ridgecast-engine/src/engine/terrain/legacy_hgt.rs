use super::fetcher::{
    self, Downloader, FetchLimits, FetchOutcome, TileFetchResult, TileLookup, TileSlot,
    TileStatusKind, TileStore,
};
use super::{RasterBounds, TerrainManagerConfig, inventory};
use flate2::read::GzDecoder;
use reqwest::blocking::Client;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const LOG_LABEL: &str = "Terrain SRTM";
/// Directory under the terrain cache root that holds this source's tiles.
pub(crate) const CACHE_SUBDIR: &str = "legacy_hgt";

/// Largest supported grid: 1-arc-second SRTM, big-endian i16 samples.
const MAX_HGT_BYTES: usize = 3601 * 3601 * 2;

thread_local! {
    static LAST_HGT_TILE: std::cell::RefCell<Option<CachedHgtTile>> = const { std::cell::RefCell::new(None) };
}

type CachedHgtTile = (u64, i32, i32, Arc<Vec<i16>>);

/// SRTM `.hgt` tile provider (the Skadi mirror), the last-resort global source.
///
/// **Key order differs from the other providers.** The key is `(lat_floor, lon_floor)` of the
/// 1° tile, the reverse of the GLO-30 and 3DEP providers' `(lon, lat)`. Callers that share
/// tile coordinates between providers (for example `coverage_source_tile_on_disk` and
/// `PrefetchJob::LegacyHgt`) must swap the pair. It is kept because the key is only ever
/// held in memory and mirrors the `N47W123` file name order. Tiles are big-endian `i16` metres, row-major from the
/// north edge, with -32768 marking voids.
#[derive(Clone)]
pub struct LegacyHgtProvider {
    cache_dir: PathBuf,
    store: Arc<TileStore<(i32, i32), Vec<i16>>>,
    downloader: Arc<Downloader>,
}

impl LegacyHgtProvider {
    /// Keep shared download limits and claims, but discard resident samples.
    pub(super) fn fork_for_link_cache(&self, budget_bytes: usize) -> Self {
        LAST_HGT_TILE.with(|cell| *cell.borrow_mut() = None);
        let mut fresh = self.clone();
        fresh.store = self.store.fork_empty(budget_bytes).managed();
        fresh
    }

    pub(super) fn fork_for_site_scan(&self) -> Self {
        self.clone()
    }

    pub fn new(cache_dir: PathBuf, client: impl Into<Option<Client>>, limits: FetchLimits) -> Self {
        std::fs::create_dir_all(cache_dir.join(CACHE_SUBDIR)).unwrap_or_default();
        Self {
            cache_dir,
            store: TileStore::with_limits(LOG_LABEL, limits),
            downloader: Arc::new(Downloader::new(
                LOG_LABEL,
                "SRTM",
                client,
                limits.max_concurrent_downloads,
            )),
        }
    }

    /// Bilinear elevation in metres, or `None` when the tile is unavailable.
    pub fn get_elevation(
        &self,
        lat: f64,
        lon: f64,
        config: &TerrainManagerConfig,
        allow_blocking_download: bool,
    ) -> Option<f64> {
        self.get_tile(lat, lon, config, allow_blocking_download)
            .map(|tile_data| Self::interpolate_legacy_hgt_elevation(&tile_data, lat, lon))
    }

    /// Copies a `.bil` file into the cache as the `.hgt` of the same stem (the
    /// stem must already be an SRTM tile name). Blocking file copy; `false` on any
    /// failure, including a non-`.bil` path. The content is not validated here.
    pub fn import_legacy_bil(&self, bil_path: &PathBuf) -> bool {
        if let Some(filename) = bil_path.file_name() {
            let name_str = filename.to_string_lossy();
            if name_str.to_lowercase().ends_with(".bil") {
                let Ok(metadata) = std::fs::metadata(bil_path) else {
                    return false;
                };
                let len = metadata.len();
                if len != 3601 * 3601 * 2 && len != 1201 * 1201 * 2 {
                    return false;
                }
                let hgt_name = name_str[0..name_str.len() - 4].to_string() + ".hgt";
                let target_path = self.cache_dir.join(CACHE_SUBDIR).join(&hgt_name);

                let start_time = std::time::Instant::now();
                if let Ok(mut src) = File::open(bil_path)
                    && let Ok(mut dst) = File::create(&target_path)
                {
                    let res = std::io::copy(&mut src, &mut dst).is_ok();
                    eprintln!(
                        "[{}] Imported BIL to HGT from {:?} to {:?} (took {} ms)",
                        LOG_LABEL,
                        bil_path,
                        target_path,
                        start_time.elapsed().as_millis()
                    );
                    return res;
                }
            }
        }
        false
    }

    /// Sample from locally available data only — RAM, or a background decode
    /// of an already-downloaded tile. Never starts a network download.
    pub fn get_elevation_cached(&self, lat: f64, lon: f64) -> Option<f64> {
        let lat_floor = lat.floor() as i32;
        let lon_floor = lon.floor() as i32;
        if let Some((store_id, l_lat, l_lon, ref tile)) =
            LAST_HGT_TILE.with(|cell| cell.borrow().clone())
            && store_id == self.store.identity()
            && l_lat == lat_floor
            && l_lon == lon_floor
        {
            return Some(Self::interpolate_legacy_hgt_elevation(tile, lat, lon));
        }
        let key = (lat_floor, lon_floor);
        match self.store.lookup(&key) {
            TileLookup::Ready(tile) => {
                LAST_HGT_TILE.with(|cell| {
                    *cell.borrow_mut() =
                        Some((self.store.identity(), lat_floor, lon_floor, tile.clone()))
                });
                Some(Self::interpolate_legacy_hgt_elevation(&tile, lat, lon))
            }
            TileLookup::Miss
                if self
                    .store
                    .file_on_disk(&key, || self.hgt_path(key).exists()) =>
            {
                let this = self.clone();
                let _ = fetcher::load_or_fetch(&self.store, key, false, move || {
                    this.fetch_tile_local(key)
                });
                None
            }
            _ => None,
        }
    }

    pub(super) fn scene_dependency(&self, key: (i32, i32)) -> TileFetchResult<Vec<i16>> {
        fetcher::load_scene_dependency(
            &self.store,
            key,
            || self.hgt_path(key).is_file(),
            || Some(self.fetch_tile_local(key)),
        )
    }

    pub(super) fn hgt_path(&self, key: (i32, i32)) -> PathBuf {
        self.cache_dir
            .join(CACHE_SUBDIR)
            .join(Self::get_hgt_filename(key.0, key.1))
    }

    /// Worker-only disk inspection. Never queues the legacy remote fallback.
    pub(crate) fn get_elevation_cached_worker(&self, lat: f64, lon: f64) -> Option<f64> {
        let key = (lat.floor() as i32, lon.floor() as i32);
        match self.store.lookup(&key) {
            TileLookup::Ready(tile) => {
                return Some(Self::interpolate_legacy_hgt_elevation(&tile, lat, lon));
            }
            TileLookup::Miss => {}
            _ => return None,
        }
        if !self
            .store
            .file_on_disk(&key, || self.hgt_path(key).is_file())
        {
            return None;
        }
        let this = self.clone();
        match fetcher::load_or_fetch(&self.store, key, true, move || this.fetch_tile_local(key)) {
            TileFetchResult::Ready(tile) => {
                Some(Self::interpolate_legacy_hgt_elevation(&tile, lat, lon))
            }
            _ => None,
        }
    }

    /// The tile a cached file name describes, or `None` when the name is not
    /// one this provider writes. Lets the tile manager recover a tile's extent
    /// from the cache directory alone, without decoding the raster.
    pub(crate) fn bounds_from_cache_file_name(name: &str) -> Option<RasterBounds> {
        let corner = name.strip_suffix(".hgt")?;
        let (lat_floor, lon_floor) = inventory::corner_degrees(corner)?;
        Some(Self::bounds_for_key((lat_floor, lon_floor)))
    }

    /// Where a cached tile was downloaded from.
    pub(crate) fn source_uri(bounds: RasterBounds) -> String {
        let key = Self::key_for_bounds(bounds);
        Self::skadi_url(key.0, key.1)
    }

    /// Drops the decoded copy of a tile, so the next sample reloads it from
    /// disk or re-downloads it rather than serving data that is no longer there.
    pub(crate) fn forget_tile(&self, bounds: RasterBounds) {
        self.store.clear(&Self::key_for_bounds(bounds));
    }

    pub(crate) fn release_tile_grace(&self, key: (i32, i32)) {
        self.store.release_grace(&key);
    }

    fn key_for_bounds(bounds: RasterBounds) -> (i32, i32) {
        (bounds.south.floor() as i32, bounds.west.floor() as i32)
    }

    fn skadi_url(lat_floor: i32, lon_floor: i32) -> String {
        let ns = if lat_floor >= 0 { 'N' } else { 'S' };
        format!(
            "https://s3.amazonaws.com/elevation-tiles-prod/skadi/{}{:02}/{}.gz",
            ns,
            lat_floor.abs(),
            Self::get_hgt_filename(lat_floor, lon_floor)
        )
    }

    /// Disk-only fetch used by `get_elevation_cached`: never downloads.
    fn fetch_tile_local(&self, key: (i32, i32)) -> (TileSlot<Vec<i16>>, usize) {
        let path = self.hgt_path(key);
        if path.exists() {
            if let Some(data) = Self::decode_hgt_file(&path) {
                let bytes = data.len() * 2;
                return (TileSlot::Ready(Arc::new(data)), bytes);
            }
            if !crate::offline_verification::inspecting() {
                let _ = std::fs::remove_file(&path);
            }
        }
        (
            TileSlot::Failed {
                retry_after: fetcher::current_time_secs() + 30,
            },
            0,
        )
    }

    /// The raw sample grid for the tile containing the point, or `None` unless it is
    /// ready now. Remembers the last tile per thread for consecutive lookups.
    pub fn get_tile(
        &self,
        lat: f64,
        lon: f64,
        config: &TerrainManagerConfig,
        allow_blocking_download: bool,
    ) -> Option<Arc<Vec<i16>>> {
        let lat_floor = lat.floor() as i32;
        let lon_floor = lon.floor() as i32;

        if let Some((store_id, l_lat, l_lon, ref tile)) =
            LAST_HGT_TILE.with(|cell| cell.borrow().clone())
            && store_id == self.store.identity()
            && l_lat == lat_floor
            && l_lon == lon_floor
        {
            return Some(tile.clone());
        }

        let loaded =
            match self.load_tile_by_key((lat_floor, lon_floor), config, allow_blocking_download) {
                TileFetchResult::Ready(t) => Some(t),
                _ => None,
            };
        if let Some(ref t) = loaded {
            LAST_HGT_TILE.with(|cell| {
                *cell.borrow_mut() = Some((self.store.identity(), lat_floor, lon_floor, t.clone()));
            });
        }
        loaded
    }

    /// Loads a tile by (lat_floor, lon_floor). Downloads only when
    /// `enable_legacy_skadi_fallback` is set; otherwise a tile missing from disk is
    /// cached as `NoData`.
    pub(crate) fn load_tile_by_key(
        &self,
        key: (i32, i32),
        config: &TerrainManagerConfig,
        allow_blocking_download: bool,
    ) -> TileFetchResult<Vec<i16>> {
        // The GUI thread must never block on network/disk.
        let allow_blocking = allow_blocking_download && !crate::engine::terrain::is_main_thread();

        let this = self.clone();
        let download_enabled = config.enable_legacy_skadi_fallback;
        fetcher::load_or_fetch(&self.store, key, allow_blocking, move || {
            this.fetch_tile(key, download_enabled)
        })
    }

    pub(crate) fn is_tile_on_disk(&self, key: (i32, i32)) -> bool {
        let filename = Self::get_hgt_filename(key.0, key.1);
        self.cache_dir.join(CACHE_SUBDIR).join(filename).exists()
    }

    /// Runs with the in-flight claim held: disk cache first, then download.
    fn fetch_tile(&self, key: (i32, i32), download_enabled: bool) -> (TileSlot<Vec<i16>>, usize) {
        let (lat_floor, lon_floor) = key;
        let filename = Self::get_hgt_filename(lat_floor, lon_floor);
        let path = self.cache_dir.join(CACHE_SUBDIR).join(&filename);

        if path.exists() {
            match Self::decode_hgt_file(&path) {
                Some(data) => {
                    let bytes = data.len() * 2;
                    return (TileSlot::Ready(Arc::new(data)), bytes);
                }
                None => {
                    eprintln!(
                        "[{}] Cached tile {:?} is corrupt; deleting",
                        LOG_LABEL,
                        path.file_name().unwrap_or_default()
                    );
                    let _ = std::fs::remove_file(&path);
                }
            }
        }

        if !download_enabled {
            // Not an error: the source is simply disabled. Cache as NoData so
            // repeated queries don't re-check the disk.
            return (TileSlot::NoData, 0);
        }

        let url = Self::skadi_url(lat_floor, lon_floor);
        let bounds = RasterBounds {
            west: lon_floor as f64,
            south: lat_floor as f64,
            east: (lon_floor + 1) as f64,
            north: (lat_floor + 1) as f64,
        };

        // The body arrives gzipped; the validator decompresses it in place so
        // the committed cache file is the raw .hgt.
        let outcome = self
            .downloader
            .fetch(&url, &path, bounds, "30m (3601x3601)", None, &|tmp| {
                Self::decompress_and_validate(tmp)
            });

        match outcome {
            FetchOutcome::Committed(data) => {
                let bytes = data.len() * 2;
                (TileSlot::Ready(Arc::new(data)), bytes)
            }
            FetchOutcome::NoData => (TileSlot::NoData, 0),
            FetchOutcome::Transient { retry_after } => (TileSlot::Failed { retry_after }, 0),
        }
    }

    /// Gunzip the downloaded temp file, validate its shape, and rewrite the
    /// temp file with the decompressed bytes so that is what gets committed.
    fn decompress_and_validate(tmp: &Path) -> Option<Vec<i16>> {
        // Stream the downloaded body instead of first allocating a copy of
        // it; the decoded byte cap applies even to an unknown gzip size.
        let mut decoder = GzDecoder::new(File::open(tmp).ok()?);
        let hgt_bytes = super::blob::read_limited(&mut decoder, MAX_HGT_BYTES).ok()?;

        let data = Self::decode_hgt_bytes(&hgt_bytes)?;

        crate::engine::terrain::blob::write(tmp, &hgt_bytes).ok()?;
        Some(data)
    }

    fn decode_hgt_file(path: &Path) -> Option<Vec<i16>> {
        // Keeps the disk budget's LRU ordering aware of cached tiles that are
        // read again without being re-downloaded.
        crate::engine::disk_cache::touch(path);
        // Transparently unwraps a tile compressed at rest, and passes an
        // older uncompressed one straight through.
        let buf = super::blob::read_with_limit(path, MAX_HGT_BYTES).ok()?;
        Self::decode_hgt_bytes(&buf)
    }

    /// Accepts only the 1-arc-second (3601x3601) and 3-arc-second (1201x1201) sizes.
    fn decode_hgt_bytes(buf: &[u8]) -> Option<Vec<i16>> {
        if buf.len() != 3601 * 3601 * 2 && buf.len() != 1201 * 1201 * 2 {
            return None;
        }
        Some(
            buf.as_chunks::<2>()
                .0
                .iter()
                .map(|chunk| i16::from_be_bytes([chunk[0], chunk[1]]))
                .collect(),
        )
    }

    fn get_hgt_filename(lat_floor: i32, lon_floor: i32) -> String {
        let ns = if lat_floor >= 0 { 'N' } else { 'S' };
        let ew = if lon_floor >= 0 { 'E' } else { 'W' };
        format!(
            "{}{:02}{}{:03}.hgt",
            ns,
            lat_floor.abs(),
            ew,
            lon_floor.abs()
        )
    }

    /// Note the key order here is (lat, lon).
    fn bounds_for_key(key: (i32, i32)) -> RasterBounds {
        RasterBounds {
            west: key.1 as f64,
            south: key.0 as f64,
            east: key.1 as f64 + 1.0,
            north: key.0 as f64 + 1.0,
        }
    }

    /// Forget any cached failure for the tile and try again within provider limits.
    /// Blocking; call off the GUI thread.
    pub fn retry_tile_blocking(&self, lat: f64, lon: f64, config: &TerrainManagerConfig) {
        let key = (lat.floor() as i32, lon.floor() as i32);
        self.store.clear(&key);
        let _ = self.load_tile_by_key(key, config, true);
    }

    pub fn tile_statuses(&self) -> Vec<(RasterBounds, TileStatusKind)> {
        self.store
            .statuses()
            .into_iter()
            .map(|(key, kind)| (Self::bounds_for_key(key), kind))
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

    /// Bilinear elevation in metres at `lat`/`lon` within the tile `data` covers.
    /// Void samples (-32768) drop out and the remaining corners are re-weighted; a
    /// patch that is all void reads as 0.0. Row 0 is the tile's north edge.
    pub fn interpolate_legacy_hgt_elevation(data: &[i16], lat: f64, lon: f64) -> f64 {
        Self::sample_elevation(data, lat, lon).unwrap_or(0.0)
    }

    pub(super) fn sample_elevation(data: &[i16], lat: f64, lon: f64) -> Option<f64> {
        let resolution = if data.len() == 3601 * 3601 {
            3601
        } else {
            1201
        };

        let lat_frac = lat - lat.floor();
        let lon_frac = lon - lon.floor();

        let row_f = (1.0 - lat_frac) * (resolution - 1) as f64;
        let col_f = lon_frac * (resolution - 1) as f64;

        let r1 = row_f.floor() as usize;
        let c1 = col_f.floor() as usize;
        let r2 = (r1 + 1).min(resolution - 1);
        let c2 = (c1 + 1).min(resolution - 1);

        let r_frac = row_f - r1 as f64;
        let c_frac = col_f - c1 as f64;

        let get_val = |r: usize, c: usize| -> Option<f64> {
            let idx = r * resolution + c;
            let v = *data.get(idx)?;
            if v == -32768 { None } else { Some(v as f64) }
        };

        let samples = [
            (get_val(r1, c1), (1.0 - c_frac) * (1.0 - r_frac)),
            (get_val(r1, c2), c_frac * (1.0 - r_frac)),
            (get_val(r2, c1), (1.0 - c_frac) * r_frac),
            (get_val(r2, c2), c_frac * r_frac),
        ];

        let mut weighted_sum = 0.0;
        let mut weight_sum = 0.0;
        for (value, weight) in samples {
            if let Some(v) = value {
                weighted_sum += v * weight;
                weight_sum += weight;
            }
        }

        if weight_sum > 0.0 {
            Some(weighted_sum / weight_sum)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn supported_hgt_grids_decode_from_raw_and_compressed_cache() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("N43W079.hgt");
        for side in [1201, 3601] {
            let mut bytes = vec![0; side * side * 2];
            bytes[..2].copy_from_slice(&123i16.to_be_bytes());
            let end = bytes.len();
            bytes[end - 2..].copy_from_slice(&(-50i16).to_be_bytes());
            for stored in [bytes.clone(), super::super::blob::compress(&bytes).unwrap()] {
                std::fs::write(&path, stored).unwrap();
                let samples = LegacyHgtProvider::decode_hgt_file(&path).unwrap();
                assert_eq!(samples.len(), side * side);
                assert_eq!(samples[0], 123);
                assert_eq!(samples[samples.len() - 1], -50);
            }
        }
    }

    #[test]
    fn gzip_download_is_validated_and_published_as_a_readable_cache() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("download.tmp");
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&vec![0; 1201 * 1201 * 2]).unwrap();
        std::fs::write(&path, encoder.finish().unwrap()).unwrap();
        let samples = LegacyHgtProvider::decompress_and_validate(&path).unwrap();
        assert_eq!(samples, vec![0; 1201 * 1201]);
        assert_eq!(LegacyHgtProvider::decode_hgt_file(&path).unwrap(), samples);
    }

    #[test]
    fn oversized_hgt_cache_and_gzip_download_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("oversized.hgt");
        // A 26 MB grid is modest enough to exercise the actual HGT-specific
        // cap. Larger GeoTIFF limits are covered with small injected budgets.
        let bytes = vec![0; MAX_HGT_BYTES + 1];
        super::super::blob::write(&path, &bytes).unwrap();
        assert!(LegacyHgtProvider::decode_hgt_file(&path).is_none());

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&bytes).unwrap();
        let gzip = encoder.finish().unwrap();
        std::fs::write(&path, &gzip).unwrap();
        assert!(LegacyHgtProvider::decompress_and_validate(&path).is_none());
        assert_eq!(std::fs::read(path).unwrap(), gzip);
    }
}
