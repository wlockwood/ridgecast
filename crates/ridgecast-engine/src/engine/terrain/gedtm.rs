//! Global Ensemble Digital Terrain Model (GEDTM30) support.
//!
//! The source is a single global BigTIFF. Only the requested window may be
//! read; downloading or decoding the complete source is not feasible.

use super::fetcher::{
    self, FetchLimits, SourceTileKey, TileFetchResult, TileLookup, TileSlot, TileStore,
};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tiff::decoder::{ChunkType, Decoder, DecodingResult};

pub(super) const SOURCE_URL: &str = "https://s3.opengeohub.org/global/edtm/gedtm_rf_m_30m_s_20060101_20151231_go_epsg.4326.3855_v20250611.tif";
pub(super) const CACHE_SUBDIR: &str = "gedtm30";
const SOURCE_SIZE: (u32, u32) = (1_440_010, 600_010);
/// One source crop needs 64 MB of output plus decoder, transfer and staging
/// memory. Limit simultaneously active crops and honor the configured budget.
const CROP_WORKING_BYTES: usize = 128 * 1024 * 1024;

struct AcquisitionGate {
    active: std::sync::Mutex<usize>,
    changed: std::sync::Condvar,
    max_concurrent: std::sync::atomic::AtomicUsize,
    cache_budget: std::sync::atomic::AtomicUsize,
    automatic: std::sync::atomic::AtomicBool,
}

struct AcquisitionPermit<'a>(&'a AcquisitionGate);
impl Drop for AcquisitionPermit<'_> {
    fn drop(&mut self) {
        let mut active = self.0.active.lock().unwrap_or_else(|e| e.into_inner());
        *active -= 1;
        self.0.changed.notify_one();
    }
}

impl AcquisitionGate {
    fn new(limits: FetchLimits) -> Self {
        Self {
            active: std::sync::Mutex::new(0),
            changed: std::sync::Condvar::new(),
            max_concurrent: std::sync::atomic::AtomicUsize::new(
                limits.max_concurrent_downloads.max(1),
            ),
            cache_budget: std::sync::atomic::AtomicUsize::new(limits.cache_budget_bytes),
            automatic: std::sync::atomic::AtomicBool::new(limits.automatic_cache),
        }
    }

    fn current_limit(&self) -> usize {
        use std::sync::atomic::Ordering;
        let budget = if self.automatic.load(Ordering::Relaxed) {
            crate::engine::decoded_memory::target_bytes().min(usize::MAX as u64) as usize
        } else {
            self.cache_budget.load(Ordering::Relaxed)
        };
        self.max_concurrent
            .load(Ordering::Relaxed)
            .clamp(1, 2)
            .min((budget / CROP_WORKING_BYTES).max(1))
    }

    fn acquire(&self, active: impl Fn() -> bool) -> Option<AcquisitionPermit<'_>> {
        let mut count = self.active.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if !active() {
                return None;
            }
            if *count < self.current_limit() {
                *count += 1;
                return Some(AcquisitionPermit(self));
            }
            let (next, _) = self
                .changed
                .wait_timeout(count, std::time::Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner());
            count = next;
        }
    }
}

fn expected_transform(scale: &[f64], tie: &[f64], west: f64, north: f64) -> bool {
    scale.len() >= 2
        && tie.len() >= 6
        && scale
            .iter()
            .chain(tie.iter())
            .all(|value| value.is_finite())
        && (scale[0] - 0.00025).abs() <= 1e-12
        && (scale[1] - 0.00025).abs() <= 1e-12
        && tie[..3] == [0.0, 0.0, 0.0]
        && (tie[3] - west).abs() <= 1e-8
        && (tie[4] - north).abs() <= 1e-8
}

/// Verify the exact source grid and numeric interpretation before applying
/// precomputed pixel windows. A changed provider object must fail closed.
fn validate_source<R: Read + Seek>(reader: &mut R) -> Result<(), String> {
    use std::io::SeekFrom;
    use tiff::tags::Tag;
    reader.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut decoder = Decoder::new(&mut *reader).map_err(|e| e.to_string())?;
    if decoder.dimensions().map_err(|e| e.to_string())? != SOURCE_SIZE {
        return Err("GEDTM source dimensions changed".into());
    }
    if decoder
        .find_tag(Tag::ModelTransformationTag)
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err("GEDTM source has an unsupported transformation".into());
    }
    let scale = decoder
        .get_tag_f64_vec(Tag::ModelPixelScaleTag)
        .map_err(|e| e.to_string())?;
    let tie = decoder
        .get_tag_f64_vec(Tag::ModelTiepointTag)
        .map_err(|e| e.to_string())?;
    let keys = decoder
        .get_tag_u16_vec(Tag::GeoKeyDirectoryTag)
        .map_err(|e| e.to_string())?;
    if !keys
        .get(4..)
        .unwrap_or_default()
        .as_chunks::<4>()
        .0
        .contains(&[2048, 0, 1, 4326])
        || !keys
            .get(4..)
            .unwrap_or_default()
            .as_chunks::<4>()
            .0
            .contains(&[1025, 0, 1, 1])
    {
        return Err("GEDTM source is not an area-registered WGS84 raster".into());
    }
    if !expected_transform(&scale, &tie, -180.00125, 85.00125) {
        return Err("GEDTM source georeferencing changed".into());
    }
    let metadata = decoder
        .get_tag_ascii_string(Tag::Unknown(42112))
        .map_err(|e| e.to_string())?;
    let nodata = decoder
        .get_tag_ascii_string(Tag::GdalNodata)
        .map_err(|e| e.to_string())?;
    if !metadata.contains("VERTICAL_DATUM\">EGM2008/EPSG:3855")
        || !metadata.contains("role=\"offset\">0")
        || !metadata.contains("role=\"scale\">0.100000000000000006")
        || nodata.trim_matches(char::from(0)).trim() != "-2147483648"
    {
        return Err("GEDTM source scale, datum or NoData metadata changed".into());
    }
    drop(decoder);
    reader.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(Debug)]
enum CachedTileError {
    Invalid(String),
    Unverified,
    Io(String),
}

const RECEIPT_PREFIX: &str = "RidgeCast GEDTM30 v1 samples SHA256:";

fn update_digest(digest: &mut Sha256, values: &[f32]) {
    // Canonical little-endian IEEE bits retain finite values, infinities and
    // every NaN payload exactly, independent of the host's native byte order.
    let mut buffer = [0u8; 16 * 1024];
    for chunk in values.chunks(buffer.len() / 4) {
        for (sample, bytes) in chunk.iter().zip(buffer.as_chunks_mut::<4>().0.iter_mut()) {
            bytes.copy_from_slice(&sample.to_bits().to_le_bytes());
        }
        digest.update(&buffer[..chunk.len() * 4]);
    }
}

fn digest_hex(digest: Sha256) -> String {
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl From<std::io::Error> for CachedTileError {
    fn from(error: std::io::Error) -> Self {
        // A short read can be transient (for example on a disconnected
        // network filesystem). Only structure proven by the file length or a
        // checksum mismatch is sufficient to remove a managed tile.
        Self::Io(error.to_string())
    }
}
impl From<tiff::TiffError> for CachedTileError {
    fn from(error: tiff::TiffError) -> Self {
        match error {
            tiff::TiffError::IoError(error) => Self::from(error),
            other => Self::Invalid(other.to_string()),
        }
    }
}

/// Validate a generated cache file before handing it to the general terrain
/// decoder, whose input limits are deliberately much larger for USGS tiles.
fn validate_cached_tile(
    path: &std::path::Path,
    key: (i32, i32),
    active: impl Fn() -> bool,
) -> Result<(), CachedTileError> {
    use tiff::tags::Tag;
    let file = std::fs::File::open(path)?;
    let file_len = file.metadata()?.len();
    if !(64_000_000..=65_000_000).contains(&file_len) {
        return Err(CachedTileError::Invalid(
            "GEDTM cached tile has an invalid size".into(),
        ));
    }
    let mut decoder = Decoder::new(file)?;
    if decoder.dimensions()? != (4000, 4000)
        || decoder.colortype()? != tiff::ColorType::Gray(32)
        || decoder.get_tag_unsigned::<u16>(Tag::SampleFormat)? != 3
    {
        return Err(CachedTileError::Invalid(
            "GEDTM cached tile dimensions or sample type changed".into(),
        ));
    }
    if decoder.find_tag(Tag::ModelTransformationTag)?.is_some() {
        return Err(CachedTileError::Invalid(
            "GEDTM cached tile has an unsupported transformation".into(),
        ));
    }
    // The terrain decoder uses this tag to mask samples. A pixel checksum
    // alone would not catch a changed tag that hides legitimate elevations.
    if decoder
        .get_tag_ascii_string(Tag::GdalNodata)?
        .trim_matches(char::from(0))
        != "nan"
    {
        return Err(CachedTileError::Invalid(
            "GEDTM cached tile has a changed NoData marker".into(),
        ));
    }
    let scale = decoder.get_tag_f64_vec(Tag::ModelPixelScaleTag)?;
    let tie = decoder.get_tag_f64_vec(Tag::ModelTiepointTag)?;
    let keys = decoder.get_tag_u16_vec(Tag::GeoKeyDirectoryTag)?;
    if !expected_transform(&scale, &tie, f64::from(key.0), f64::from(key.1 + 1))
        || !keys
            .get(4..)
            .unwrap_or_default()
            .as_chunks::<4>()
            .0
            .contains(&[2048, 0, 1, 4326])
        || !keys
            .get(4..)
            .unwrap_or_default()
            .as_chunks::<4>()
            .0
            .contains(&[1025, 0, 1, 1])
    {
        return Err(CachedTileError::Invalid(
            "GEDTM cached tile georeferencing changed".into(),
        ));
    }
    let receipt = match decoder.get_tag_ascii_string(Tag::ImageDescription) {
        Ok(value) => value,
        Err(tiff::TiffError::FormatError(tiff::TiffFormatError::RequiredTagNotFound(_))) => {
            return Err(CachedTileError::Unverified);
        }
        Err(error) => return Err(error.into()),
    };
    let Some(expected) = receipt
        .trim_matches(char::from(0))
        .strip_prefix(RECEIPT_PREFIX)
    else {
        return Err(CachedTileError::Unverified);
    };
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CachedTileError::Invalid(
            "GEDTM cached digest is invalid".into(),
        ));
    }
    let (chunk_width, chunk_height) = decoder.chunk_dimensions();
    if decoder.get_chunk_type() != ChunkType::Strip
        || chunk_width != 4000
        || chunk_height == 0
        || chunk_height > 64
    {
        return Err(CachedTileError::Invalid(
            "GEDTM cached chunk dimensions are invalid".into(),
        ));
    }
    let offsets = decoder.get_tag_u64_vec(Tag::StripOffsets)?;
    let sizes = decoder.get_tag_u64_vec(Tag::StripByteCounts)?;
    if offsets.len() != 4000usize.div_ceil(chunk_height as usize)
        || offsets.len() != sizes.len()
        || offsets.iter().zip(&sizes).any(|(&offset, &size)| {
            size == 0 || offset.checked_add(size).is_none_or(|end| end > file_len)
        })
    {
        return Err(CachedTileError::Invalid(
            "GEDTM cached strip extends beyond the file".into(),
        ));
    }
    let across = 4000u32.div_ceil(chunk_width);
    let down = 4000u32.div_ceil(chunk_height);
    let mut digest = Sha256::new();
    for index in 0..across.saturating_mul(down) {
        if !active() {
            return Err(CachedTileError::Io(
                "GEDTM cache validation canceled".into(),
            ));
        }
        let (width, height) = decoder.chunk_data_dimensions(index);
        let values = match decoder.read_chunk(index)? {
            DecodingResult::F32(values) => values,
            _ => {
                return Err(CachedTileError::Invalid(
                    "GEDTM cached samples are not f32".into(),
                ));
            }
        };
        if values.len() != width as usize * height as usize {
            return Err(CachedTileError::Invalid(
                "GEDTM cached sample count changed".into(),
            ));
        }
        update_digest(&mut digest, &values);
    }
    if !digest_hex(digest).eq_ignore_ascii_case(expected) {
        return Err(CachedTileError::Invalid(
            "GEDTM cached sample digest mismatch".into(),
        ));
    }
    Ok(())
}

/// Pixel window for a one-degree tile in the published GEDTM30 v1.1 grid.
/// The five-pixel border is part of the dataset's documented georeference.
pub(super) fn pixel_window(key: (i32, i32)) -> Option<[u32; 4]> {
    let (lon, lat) = key;
    if !(-180..180).contains(&lon) || !(-65..85).contains(&lat) {
        return None;
    }
    let left = 5 + (lon + 180) as u32 * 4000;
    let top = 5 + (84 - lat) as u32 * 4000;
    Some([left, top, left + 4000, top + 4000])
}

/// Acquire one native-degree terrain tile using bounded remote COG ranges.
/// Call on a worker; the range reader enforces the captured download policy,
/// cancellation generation, response identity and transfer ceilings.
fn read_remote_tile(
    key: (i32, i32),
    context: &crate::engine::lidar::remote::ReadContext,
    cache_root: &std::path::Path,
) -> Result<super::TerrainTile, String> {
    use crate::engine::lidar::remote::{AssetSpec, RemoteDataClass, io::HttpRangeReader};
    let bounds = pixel_window(key).ok_or("GEDTM has no coverage at this location")?;
    let asset = AssetSpec::new(SOURCE_URL)
        .with_data_class(RemoteDataClass::Terrain)
        .with_cache_root(cache_root.to_path_buf());
    let mut reader = HttpRangeReader::open(&asset, context).map_err(|e| e.to_string())?;
    reader.enable_raster_header_readahead();
    validate_source(&mut reader)?;
    let values = read_numeric_window(reader, bounds, || context.check().is_err())?;
    let extent = super::RasterBounds {
        west: f64::from(key.0),
        east: f64::from(key.0 + 1),
        south: f64::from(key.1),
        north: f64::from(key.1 + 1),
    };
    Ok(super::TerrainTile::from_dense(extent, 4000, 4000, values))
}

/// Cached, worker-only access to one-degree GEDTM30 crops. The identity byte
/// distinguishes the fixed v1.1 source and scaling from other terrain data.
#[derive(Clone)]
pub(super) struct GedtmProvider {
    cache_dir: PathBuf,
    store: Arc<TileStore<SourceTileKey, super::TerrainTile>>,
    admission: Arc<AcquisitionGate>,
    verified: Arc<std::sync::Mutex<std::collections::HashMap<(i32, i32), fetcher::FileStamp>>>,
}

impl GedtmProvider {
    pub(super) fn new(cache_dir: PathBuf, limits: FetchLimits) -> Self {
        std::fs::create_dir_all(cache_dir.join(CACHE_SUBDIR)).unwrap_or_default();
        Self {
            cache_dir,
            store: TileStore::with_limits("Terrain GEDTM30", limits),
            admission: Arc::new(AcquisitionGate::new(limits)),
            verified: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        }
    }

    fn key(key: (i32, i32)) -> SourceTileKey {
        (key, [1; 32])
    }

    pub(super) fn fork_for_site_scan(&self) -> Self {
        self.clone()
    }

    pub(super) fn fork_for_link_cache(&self, budget_bytes: usize) -> Self {
        Self {
            cache_dir: self.cache_dir.clone(),
            store: self
                .store
                .fork_with_current_disk_tiles(budget_bytes)
                .managed(),
            admission: self.admission.clone(),
            verified: self.verified.clone(),
        }
    }

    pub(super) fn adopt_current_disk_tiles(&self, worker: &Self) {
        self.store.adopt_current_disk_tiles(&worker.store);
    }

    pub(super) fn set_cache_budget_bytes(&self, bytes: usize) {
        self.store.set_budget_bytes(bytes);
        self.admission
            .cache_budget
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
        self.admission.changed.notify_all();
    }
    pub(super) fn set_automatic_cache(&self, automatic: bool) {
        self.store.set_automatic_cache(automatic);
        self.admission
            .automatic
            .store(automatic, std::sync::atomic::Ordering::Relaxed);
        self.admission.changed.notify_all();
    }
    pub(super) fn set_max_concurrent(&self, maximum: usize) {
        self.admission
            .max_concurrent
            .store(maximum.max(1), std::sync::atomic::Ordering::Relaxed);
        self.admission.changed.notify_all();
    }
    pub(super) fn cached_bytes(&self) -> usize {
        self.store.cached_bytes()
    }
    pub(super) fn ready_generation(&self) -> u64 {
        self.store.ready_generation()
    }
    pub(super) fn is_tile_on_disk(&self, key: (i32, i32)) -> bool {
        let path = self.tile_path(key);
        if super::is_main_thread() {
            return path.is_file();
        }
        self.validate_disk(&path, key).is_ok()
    }
    fn validate_disk(
        &self,
        path: &std::path::Path,
        key: (i32, i32),
    ) -> Result<(), CachedTileError> {
        let generation = crate::engine::download_tracker::current_download_generation();
        let active = || {
            crate::engine::download_tracker::current_task_active()
                && crate::engine::download_tracker::is_cancel_generation_current(generation)
        };
        if !active() {
            return Err(CachedTileError::Io(
                "GEDTM cache validation canceled".into(),
            ));
        }
        let stamp = fetcher::FileStamp::of(path)
            .ok_or_else(|| CachedTileError::Io("could not stat GEDTM tile".into()))?;
        if self
            .verified
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            == Some(&stamp)
        {
            return if active() {
                Ok(())
            } else {
                Err(CachedTileError::Io(
                    "GEDTM cache validation canceled".into(),
                ))
            };
        }
        validate_cached_tile(path, key, active)?;
        if !active() {
            return Err(CachedTileError::Io(
                "GEDTM cache validation canceled".into(),
            ));
        }
        if fetcher::FileStamp::of(path) != Some(stamp) {
            return Err(CachedTileError::Io(
                "GEDTM tile changed during validation".into(),
            ));
        }
        let mut verified = self.verified.lock().unwrap_or_else(|e| e.into_inner());
        if verified.len() >= 4096 {
            verified.clear();
        }
        verified.insert(key, stamp);
        Ok(())
    }
    pub(super) fn release_tile_grace(&self, key: (i32, i32)) {
        self.store.release_grace(&Self::key(key));
    }
    pub(super) fn forget_tile(&self, bounds: super::RasterBounds) {
        self.store.clear(&Self::key((
            bounds.west.floor() as i32,
            bounds.south.floor() as i32,
        )));
    }
    pub(super) fn tile_statuses(&self) -> Vec<(super::RasterBounds, super::TileStatusKind)> {
        self.store
            .statuses()
            .into_iter()
            .map(|((key, _), status)| {
                (
                    super::RasterBounds {
                        west: key.0 as f64,
                        east: key.0 as f64 + 1.0,
                        south: key.1 as f64,
                        north: key.1 as f64 + 1.0,
                    },
                    status,
                )
            })
            .collect()
    }

    pub(super) fn get_elevation(&self, lat: f64, lon: f64, allow_blocking: bool) -> Option<f64> {
        if !lat.is_finite()
            || !lon.is_finite()
            || !(-65.0..85.0).contains(&lat)
            || !(-180.0..180.0).contains(&lon)
        {
            return None;
        }
        match self.load_tile_by_key((lon.floor() as i32, lat.floor() as i32), allow_blocking) {
            TileFetchResult::Ready(tile) => tile.sample(lat, lon),
            _ => None,
        }
    }

    pub(super) fn get_elevation_cached(&self, lat: f64, lon: f64) -> Option<f64> {
        if !lat.is_finite()
            || !lon.is_finite()
            || !(-65.0..85.0).contains(&lat)
            || !(-180.0..180.0).contains(&lon)
        {
            return None;
        }
        let key = (lon.floor() as i32, lat.floor() as i32);
        let cache_key = Self::key(key);
        match self.store.lookup(&cache_key) {
            TileLookup::Ready(tile) => tile.sample(lat, lon),
            TileLookup::Miss
                if self
                    .store
                    .file_on_disk(&cache_key, || self.tile_path(key).is_file()) =>
            {
                let this = self.clone();
                let _ = fetcher::load_or_fetch(&self.store, cache_key, false, move || {
                    this.read_disk_bounded(key)
                });
                None
            }
            _ => None,
        }
    }

    pub(super) fn tile_path(&self, key: (i32, i32)) -> PathBuf {
        self.cache_dir
            .join(CACHE_SUBDIR)
            .join(format!("gedtm30_v1_{}_{}.tif", key.0, key.1))
    }

    pub(super) fn bounds_from_cache_file_name(name: &str) -> Option<super::RasterBounds> {
        let stem = name.strip_prefix("gedtm30_v1_")?.strip_suffix(".tif")?;
        let (lon, lat) = stem.split_once('_')?;
        let key = (lon.parse::<i32>().ok()?, lat.parse::<i32>().ok()?);
        pixel_window(key)?;
        Some(super::RasterBounds {
            west: f64::from(key.0),
            east: f64::from(key.0 + 1),
            south: f64::from(key.1),
            north: f64::from(key.1 + 1),
        })
    }

    pub(super) fn load_tile_by_key(
        &self,
        key: (i32, i32),
        allow_blocking: bool,
    ) -> TileFetchResult<super::TerrainTile> {
        if pixel_window(key).is_none() {
            return TileFetchResult::NoData;
        }
        let this = self.clone();
        fetcher::load_or_fetch(
            &self.store,
            Self::key(key),
            allow_blocking && !super::is_main_thread(),
            move || this.fetch_tile(key),
        )
    }

    pub(super) fn resident_tile(&self, key: (i32, i32)) -> Option<Arc<super::TerrainTile>> {
        match self.store.lookup(&Self::key(key)) {
            TileLookup::Ready(tile) => Some(tile),
            _ => None,
        }
    }

    pub(super) fn scene_dependency(
        &self,
        key: (i32, i32),
        spacing_m: f64,
    ) -> TileFetchResult<super::TerrainTile> {
        let bounds = super::RasterBounds {
            west: f64::from(key.0),
            south: f64::from(key.1),
            east: f64::from(key.0) + 1.0,
            north: f64::from(key.1) + 1.0,
        };
        fetcher::load_scene_tiff_dependency(
            &self.store,
            Self::key(key),
            &self.tile_path(key),
            bounds,
            spacing_m,
        )
    }

    pub(super) fn load_tile_cached_worker(
        &self,
        key: (i32, i32),
    ) -> Option<Arc<super::TerrainTile>> {
        let cache_key = Self::key(key);
        if let TileLookup::Ready(tile) = self.store.lookup(&cache_key) {
            return Some(tile);
        }
        if !self
            .store
            .file_on_disk(&cache_key, || self.tile_path(key).is_file())
        {
            return None;
        }
        let this = self.clone();
        match fetcher::load_or_fetch(&self.store, cache_key, true, move || {
            this.read_disk_bounded(key)
        }) {
            TileFetchResult::Ready(tile) => Some(tile),
            _ => None,
        }
    }

    fn read_disk_bounded(&self, key: (i32, i32)) -> (TileSlot<super::TerrainTile>, usize) {
        let generation = crate::engine::download_tracker::current_download_generation();
        let Some(_permit) = self.admission.acquire(|| {
            crate::engine::download_tracker::current_task_active()
                && crate::engine::download_tracker::is_cancel_generation_current(generation)
        }) else {
            return (
                TileSlot::Failed {
                    retry_after: fetcher::current_time_secs(),
                },
                0,
            );
        };
        self.read_disk(key).unwrap_or_else(|| {
            let delay = if self.tile_path(key).exists() { 30 } else { 0 };
            (
                TileSlot::Failed {
                    retry_after: fetcher::current_time_secs() + delay,
                },
                0,
            )
        })
    }

    fn read_disk(&self, key: (i32, i32)) -> Option<(TileSlot<super::TerrainTile>, usize)> {
        let path = self.tile_path(key);
        let stamp = fetcher::FileStamp::of(&path)?;
        match self.validate_disk(&path, key) {
            Ok(()) => {}
            Err(CachedTileError::Unverified) => return None,
            Err(CachedTileError::Io(error)) => {
                eprintln!("[Terrain GEDTM30] cached tile is temporarily unreadable: {error}");
                return None;
            }
            Err(CachedTileError::Invalid(error)) => {
                eprintln!("[Terrain GEDTM30] invalid cached tile: {error}");
                if crate::offline_verification::inspecting() {
                    return None;
                }
                let _guard = crate::engine::disk_cache::mutation_guard(&path);
                if fetcher::FileStamp::of(&path) == Some(stamp)
                    && std::fs::remove_file(&path).is_ok()
                {
                    crate::engine::disk_cache::note_file_removed(&path);
                }
                return None;
            }
        }
        let bounds = super::RasterBounds {
            west: key.0 as f64,
            east: key.0 as f64 + 1.0,
            south: key.1 as f64,
            north: key.1 as f64 + 1.0,
        };
        // The decoder reports transient I/O failures and malformed files with
        // the same None result. Preserve the user's offline copy until those
        // cases can be distinguished, rather than deleting on an access error.
        let tile = super::geotiff::load_geotiff_tile(&path, bounds, "Terrain GEDTM30")?;
        self.store.record_decoded_from(Self::key(key), &path, stamp);
        if !tile.has_any_valid_data() {
            return Some((TileSlot::NoData, 0));
        }
        let bytes = tile.mem_bytes();
        Some((TileSlot::Ready(Arc::new(tile)), bytes))
    }

    fn fetch_tile(&self, key: (i32, i32)) -> (TileSlot<super::TerrainTile>, usize) {
        let generation = crate::engine::download_tracker::current_download_generation();
        let context = crate::engine::lidar::remote::ReadContext {
            resolution_m: Some(30.0),
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation,
            bounds: super::RasterBounds {
                west: key.0 as f64,
                east: key.0 as f64 + 1.0,
                south: key.1 as f64,
                north: key.1 as f64 + 1.0,
            },
        };
        let Some(_permit) = self.admission.acquire(|| context.check().is_ok()) else {
            return (
                TileSlot::Failed {
                    retry_after: fetcher::current_time_secs(),
                },
                0,
            );
        };
        if let Some(tile) = self.read_disk(key) {
            return tile;
        }
        if self.tile_path(key).exists() {
            // A legacy tile without a receipt cannot be trusted, but remains
            // in place until a fully validated replacement is ready.
            if !matches!(
                self.validate_disk(&self.tile_path(key), key),
                Err(CachedTileError::Unverified)
            ) {
                eprintln!("[Terrain GEDTM30] cached terrain tile could not be read; preserving it");
                return (
                    TileSlot::Failed {
                        retry_after: fetcher::current_time_secs() + 30,
                    },
                    0,
                );
            }
        }
        let result =
            read_remote_tile(key, &context, &self.cache_dir.join(CACHE_SUBDIR)).and_then(|tile| {
                self.write_tile(key, &tile, &context)?;
                Ok(tile)
            });
        match result {
            Ok(tile) if tile.has_any_valid_data() => {
                let bytes = tile.mem_bytes();
                (TileSlot::Ready(Arc::new(tile)), bytes)
            }
            Ok(_) => (TileSlot::NoData, 0),
            Err(error) => {
                eprintln!("[Terrain GEDTM30] {error}");
                let wait = if context.check().is_ok() {
                    let dataset = crate::engine::lidar::remote::RemoteDataClass::Terrain;
                    let cooldown = crate::engine::source_health::Source::new(
                        dataset.tracker_type(),
                        SOURCE_URL,
                    )
                    .remaining();
                    if cooldown.is_zero() {
                        Duration::from_secs(30)
                    } else {
                        cooldown
                    }
                } else {
                    Duration::ZERO
                };
                (
                    TileSlot::Failed {
                        retry_after: fetcher::retry_time(wait),
                    },
                    0,
                )
            }
        }
    }

    fn write_tile(
        &self,
        key: (i32, i32),
        tile: &super::TerrainTile,
        context: &crate::engine::lidar::remote::ReadContext,
    ) -> Result<(), String> {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        use tiff::tags::Tag;
        let path = self.tile_path(key);
        let parent = path.parent().ok_or("invalid terrain cache path")?;
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        // Reserve the entire staged crop before allocating disk space. The
        // reservation remains held through publication and is cancelable.
        let _reservation = crate::engine::disk_cache::reserve_storage(
            crate::engine::disk_cache::CacheCategory::Terrain,
            &path,
            65_000_000,
            || context.check().is_ok(),
        )
        .map_err(|error| format!("terrain cache admission failed: {error:?}"))?;
        let values = tile.dense_pixels().ok_or("expected dense terrain data")?;
        let mut digest = Sha256::new();
        for chunk in values.chunks(16 * 1024) {
            context.check().map_err(|e| e.to_string())?;
            update_digest(&mut digest, chunk);
        }
        let receipt = format!("{RECEIPT_PREFIX}{}", digest_hex(digest));
        let mut staged = tempfile::Builder::new()
            .prefix(".gedtm30-")
            .suffix(".tif")
            .tempfile_in(parent)
            .map_err(|e| e.to_string())?;
        {
            let mut encoder = TiffEncoder::new(staged.as_file_mut()).map_err(|e| e.to_string())?;
            let mut image = encoder
                .new_image::<Gray32Float>(4000, 4000)
                .map_err(|e| e.to_string())?;
            image.rows_per_strip(64).map_err(|e| e.to_string())?;
            image
                .encoder()
                .write_tag(Tag::ModelPixelScaleTag, &[0.00025f64, 0.00025, 0.0][..])
                .map_err(|e| e.to_string())?;
            image
                .encoder()
                .write_tag(
                    Tag::ModelTiepointTag,
                    &[0.0f64, 0.0, 0.0, key.0 as f64, (key.1 + 1) as f64, 0.0][..],
                )
                .map_err(|e| e.to_string())?;
            image
                .encoder()
                .write_tag(
                    Tag::GeoKeyDirectoryTag,
                    &[
                        1u16, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326,
                    ][..],
                )
                .map_err(|e| e.to_string())?;
            image
                .encoder()
                .write_tag(Tag::GdalNodata, "nan")
                .map_err(|e| e.to_string())?;
            image
                .encoder()
                .write_tag(Tag::ImageDescription, receipt.as_str())
                .map_err(|e| e.to_string())?;
            let mut offset = 0;
            while offset < values.len() {
                context.check().map_err(|e| e.to_string())?;
                let count = image.next_strip_sample_count() as usize;
                image
                    .write_strip(&values[offset..offset + count])
                    .map_err(|e| e.to_string())?;
                offset += count;
            }
        }
        staged.as_file().sync_all().map_err(|e| e.to_string())?;
        context.check().map_err(|e| e.to_string())?;
        let _guard = crate::engine::disk_cache::mutation_guard(&path);
        staged.persist(&path).map_err(|e| e.to_string())?;
        self.verified
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        crate::engine::disk_cache::note_file_written(
            &path,
            std::fs::metadata(&path).map_or(0, |m| m.len()),
        );
        Ok(())
    }
}

/// Read a native, half-open pixel window. The published GEDTM30 samples are
/// signed integers in decimetres; the minimum integer denotes missing data.
fn read_numeric_window<R: Read + Seek>(
    reader: R,
    bounds: [u32; 4],
    canceled: impl Fn() -> bool,
) -> Result<Vec<f32>, String> {
    let mut decoder = Decoder::new(reader).map_err(|e| e.to_string())?;
    let (width, height) = decoder.dimensions().map_err(|e| e.to_string())?;
    if decoder.colortype().map_err(|e| e.to_string())? != tiff::ColorType::Gray(32)
        || decoder.get_chunk_type() != ChunkType::Tile
    {
        return Err("expected a tiled, single-channel 32-bit terrain raster".into());
    }
    let [left, top, right, bottom] = bounds;
    if left >= right || top >= bottom || right > width || bottom > height {
        return Err("terrain window is outside the raster".into());
    }
    let out_width = right - left;
    let count = (out_width as usize)
        .checked_mul((bottom - top) as usize)
        .filter(|count| *count <= 16_000_000)
        .ok_or("terrain window exceeds the pixel limit")?;
    let (chunk_width, chunk_height) = decoder.chunk_dimensions();
    if chunk_width == 0
        || chunk_height == 0
        || u64::from(chunk_width) * u64::from(chunk_height) > 16_000_000
    {
        return Err("terrain TIFF chunk exceeds the pixel limit".into());
    }
    let chunks_across = width.div_ceil(chunk_width);
    let mut result = Vec::new();
    result
        .try_reserve_exact(count)
        .map_err(|_| "could not allocate the terrain crop")?;
    result.resize(count, f32::NAN);
    for chunk_y in top / chunk_height..=(bottom - 1) / chunk_height {
        for chunk_x in left / chunk_width..=(right - 1) / chunk_width {
            if canceled() {
                return Err("terrain acquisition canceled".into());
            }
            let index = chunk_y
                .checked_mul(chunks_across)
                .and_then(|index| index.checked_add(chunk_x))
                .ok_or("terrain chunk index overflow")?;
            let (actual_width, actual_height) = decoder.chunk_data_dimensions(index);
            let values = match decoder.read_chunk(index).map_err(|e| e.to_string())? {
                DecodingResult::I32(values) => values,
                _ => return Err("expected signed 32-bit terrain samples".into()),
            };
            if values.len() != actual_width as usize * actual_height as usize {
                return Err("invalid terrain TIFF chunk length".into());
            }
            let x_origin = chunk_x * chunk_width;
            let y_origin = chunk_y * chunk_height;
            for y in top.max(y_origin)..bottom.min(y_origin + actual_height) {
                if canceled() {
                    return Err("terrain acquisition canceled".into());
                }
                for x in left.max(x_origin)..right.min(x_origin + actual_width) {
                    let value = values[((y - y_origin) * actual_width + x - x_origin) as usize];
                    if value != i32::MIN {
                        let elevation = value as f32 * 0.1;
                        if elevation > -1_000_000.0 && elevation < 10_000_000.0 {
                            result[((y - top) * out_width + x - left) as usize] = elevation;
                        }
                    }
                }
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tiff::encoder::TiffEncoder;
    use tiff::tags::Tag;

    fn fixture(values: &[i32; 256]) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        {
            let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
            let mut image = encoder.image_directory().unwrap();
            let offset = image.write_data(values.as_slice()).unwrap();
            image.write_tag(Tag::ImageWidth, 16u32).unwrap();
            image.write_tag(Tag::ImageLength, 16u32).unwrap();
            image.write_tag(Tag::BitsPerSample, 32u16).unwrap();
            image.write_tag(Tag::Compression, 1u16).unwrap();
            image
                .write_tag(Tag::PhotometricInterpretation, 1u16)
                .unwrap();
            image.write_tag(Tag::SamplesPerPixel, 1u16).unwrap();
            image.write_tag(Tag::SampleFormat, 2u16).unwrap();
            image.write_tag(Tag::TileWidth, 16u32).unwrap();
            image.write_tag(Tag::TileLength, 16u32).unwrap();
            image
                .write_tag(Tag::TileOffsets, &[offset as u32][..])
                .unwrap();
            image
                .write_tag(Tag::TileByteCounts, &[1024u32][..])
                .unwrap();
            image
                .write_tag(Tag::ModelPixelScaleTag, &[0.25f64, 0.25, 0.0][..])
                .unwrap();
            image
                .write_tag(
                    Tag::ModelTiepointTag,
                    &[0.0f64, 0.0, 0.0, -2.0, 2.0, 0.0][..],
                )
                .unwrap();
            image.finish().unwrap();
        }
        bytes.into_inner()
    }

    #[test]
    fn numeric_window_scales_ground_and_preserves_nodata() {
        let mut data = [120i32; 256];
        data[4 * 16 + 4] = i32::MIN;
        data[4 * 16 + 5] = -125;
        data[4 * 16 + 6] = i32::MAX;
        let result =
            read_numeric_window(Cursor::new(fixture(&data)), [4, 4, 7, 5], || false).unwrap();
        assert!(result[0].is_nan());
        assert_eq!(result[1], -12.5);
        assert!(result[2].is_nan());
    }

    #[test]
    fn numeric_window_checks_bounds_and_cancellation() {
        let data = fixture(&[10; 256]);
        assert!(read_numeric_window(Cursor::new(&data), [15, 0, 17, 1], || false).is_err());
        assert!(read_numeric_window(Cursor::new(&data), [0, 0, 1, 1], || true).is_err());
    }

    #[test]
    fn nonfinite_georeferencing_is_rejected() {
        let scale = [0.00025, 0.00025, 0.0];
        let tie = [0.0, 0.0, 0.0, 139.0, 36.0, 0.0];
        assert!(expected_transform(&scale, &tie, 139.0, 36.0));
        for index in 0..3 {
            let mut bad = scale;
            bad[index] = f64::NAN;
            assert!(!expected_transform(&bad, &tie, 139.0, 36.0));
        }
        for index in 0..6 {
            let mut bad = tie;
            bad[index] = f64::NAN;
            assert!(!expected_transform(&scale, &bad, 139.0, 36.0));
        }
    }

    #[test]
    fn crop_admission_limits_parallel_work_and_honors_cancel() {
        use std::sync::mpsc;
        use std::time::Duration;
        let gate = Arc::new(AcquisitionGate::new(FetchLimits {
            max_concurrent_downloads: 1,
            ..Default::default()
        }));
        let held = gate.acquire(|| true).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let worker_gate = gate.clone();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _permit = worker_gate.acquire(|| true).unwrap();
            acquired_tx.send(()).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(
            acquired_rx
                .recv_timeout(Duration::from_millis(150))
                .is_err()
        );
        assert!(gate.acquire(|| false).is_none());
        drop(held);
        acquired_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn crop_admission_tracks_updated_budget_and_download_limit() {
        use std::sync::atomic::Ordering;
        let gate = AcquisitionGate::new(FetchLimits {
            max_concurrent_downloads: 4,
            cache_budget_bytes: 4 * CROP_WORKING_BYTES,
            automatic_cache: false,
        });
        assert_eq!(gate.current_limit(), 2);
        gate.cache_budget
            .store(CROP_WORKING_BYTES, Ordering::Relaxed);
        assert_eq!(gate.current_limit(), 1);
        gate.cache_budget
            .store(4 * CROP_WORKING_BYTES, Ordering::Relaxed);
        gate.max_concurrent.store(1, Ordering::Relaxed);
        assert_eq!(gate.current_limit(), 1);
        gate.cache_budget.store(1, Ordering::Relaxed);
        assert_eq!(
            gate.current_limit(),
            1,
            "one crop still needs its documented working set"
        );
    }

    #[test]
    fn worldwide_tile_windows_respect_dataset_grid_and_limits() {
        assert_eq!(pixel_window((-180, 84)), Some([5, 5, 4005, 4005]));
        assert_eq!(
            pixel_window((139, 35)),
            Some([1_276_005, 196_005, 1_280_005, 200_005])
        );
        assert_eq!(
            pixel_window((179, -65)),
            Some([1_436_005, 596_005, 1_440_005, 600_005])
        );
        assert_eq!(pixel_window((180, 35)), None);
        assert_eq!(pixel_window((139, 85)), None);
        assert_eq!(pixel_window((139, -66)), None);
        let root = tempfile::tempdir().unwrap();
        let provider = GedtmProvider::new(root.path().to_owned(), FetchLimits::default());
        assert!(provider.get_elevation(f64::NAN, 139.0, true).is_none());
        assert!(provider.get_elevation(35.0, f64::INFINITY, true).is_none());
        assert!(provider.tile_statuses().is_empty());
    }

    #[test]
    fn cached_ground_tile_participates_in_terrain_and_inventory() {
        use super::super::{ElevationSource, TerrainManager, TerrainManagerConfig};
        let root = tempfile::tempdir().unwrap();
        let config = TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_gedtm30: true,
            gedtm30_vertical_offset_m: 5.0,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            ..Default::default()
        };
        // This fixture checks disk contents. Publishing the default
        // network policy here would race the process-wide offline tests.
        let manager = TerrainManager::with_config_prepared(Some(root.path().to_owned()), config);
        let path = manager.inner.gedtm30.tile_path((139, 35));
        assert!(
            path.parent().unwrap().is_dir(),
            "an empty provider cache must still be inventoried"
        );
        let bounds = super::super::RasterBounds {
            west: 139.0,
            east: 140.0,
            south: 35.0,
            north: 36.0,
        };
        let tile =
            super::super::TerrainTile::from_dense(bounds, 4000, 4000, vec![12.0; 16_000_000]);
        let context = crate::engine::lidar::remote::ReadContext {
            resolution_m: None,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds,
        };
        manager
            .inner
            .gedtm30
            .write_tile((139, 35), &tile, &context)
            .unwrap();
        drop(tile);
        let sample = manager.get_elevation_sample_blocking(35.75, 139.25);
        assert_eq!(sample.source, ElevationSource::Gedtm30);
        assert_eq!(sample.elevation_m, 17.0);
        assert_eq!(
            manager
                .get_elevation_sample_cached_worker(35.75, 139.25)
                .elevation_m,
            17.0
        );
        let center = super::super::GeoPoint {
            lat: 35.75,
            lon: 139.25,
        };
        let prepared = manager.prepare_circle(center, 10.0, &|| true).unwrap();
        assert_eq!(prepared.sample(center).unwrap().elevation_m, Some(17.0));
        assert!(
            manager
                .cached_tiles()
                .iter()
                .any(|tile| tile.source == ElevationSource::Gedtm30 && tile.path == path)
        );
        let jobs = manager.coverage_dependency_jobs(
            &[(35.75, 139.25, 10.0)],
            &std::sync::atomic::AtomicU64::new(1),
            1,
        );
        assert!(
            jobs[0]
                .iter()
                .any(|job| job.source == ElevationSource::Gedtm30)
        );
        let config = manager.config();
        let keys = manager.coverage_tile_keys(&[(35.75, 139.25, 10.0)], &config);
        assert!(keys.gedtm.contains(&(139, 35)));
        assert!(keys.glo.is_empty());
        assert!(
            manager
                .coverage_resident_jobs()
                .iter()
                .any(|job| job.source == ElevationSource::Gedtm30)
        );

        let mut config = manager.config();
        config.enable_glo30 = true;
        manager.update_config(config);
        let disc = (35.75, 139.25, 10.0);
        let ground_only = manager.coverage_cache_estimate(&[disc], false);
        let paired = manager.coverage_cache_estimate(&[disc], true);
        assert_eq!(ground_only.required_bytes, 4000 * 4000 * 4);
        assert_eq!(
            paired.required_bytes,
            ground_only.required_bytes + super::super::glo30::NOMINAL_TILE_DECODED_BYTES
        );
        let cancel = std::sync::atomic::AtomicU64::new(1);
        assert!(manager.coverage_preparation_jobs(&[disc], &cancel, 1, false)[0].is_empty());
        assert_eq!(
            manager.coverage_preparation_jobs(&[disc], &cancel, 1, true),
            jobs
        );
        let surface_path = manager.inner.glo30.tile_path((139, 35));
        tiff::encoder::TiffEncoder::new(std::fs::File::create(surface_path).unwrap())
            .unwrap()
            .write_image::<tiff::encoder::colortype::Gray32Float>(2, 2, &[21.0; 4])
            .unwrap();
        manager.prepare_coverage_dependency_for_disc(jobs[0][0], disc, true);
        assert!(manager.coverage_preparation_jobs(&[disc], &cancel, 1, true)[0].is_empty());
    }

    #[test]
    fn invalid_cache_is_not_reported_ready_and_can_be_repaired() {
        use super::super::{ElevationSource, TerrainManager, TerrainManagerConfig};
        let root = tempfile::tempdir().unwrap();
        // This fixture checks disk contents. Publishing the default
        // network policy here would race the process-wide offline tests.
        let manager = TerrainManager::with_config_prepared(
            Some(root.path().to_owned()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_gedtm30: true,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        );
        let path = manager.inner.gedtm30.tile_path((139, 35));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"invalid TIFF").unwrap();
        assert!(!manager.inner.gedtm30.is_tile_on_disk((139, 35)));
        let sample = crate::engine::download_tracker::with_cached_downloads_only(|| {
            manager.get_elevation_sample_blocking(35.75, 139.25)
        });
        assert_eq!(sample.source, ElevationSource::Fallback);
        assert!(
            !path.exists(),
            "a verified invalid managed cache can be reacquired"
        );
        assert!(matches!(
            CachedTileError::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            CachedTileError::Io(_)
        ));
    }

    #[test]
    fn cached_payload_detects_same_length_pixel_corruption() {
        use std::io::{Read, Seek, SeekFrom, Write};
        let root = tempfile::tempdir().unwrap();
        let provider = GedtmProvider::new(root.path().to_owned(), FetchLimits::default());
        let key = (139, 35);
        let bounds = super::super::RasterBounds {
            west: 139.,
            east: 140.,
            south: 35.,
            north: 36.,
        };
        let tile = super::super::TerrainTile::from_dense(bounds, 4000, 4000, vec![12.; 16_000_000]);
        let context = crate::engine::lidar::remote::ReadContext {
            resolution_m: None,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds,
        };
        provider.write_tile(key, &tile, &context).unwrap();
        let path = provider.tile_path(key);
        assert!(provider.is_tile_on_disk(key));
        {
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            let mut tail = [0; 16_384];
            let start = file.seek(SeekFrom::End(-(tail.len() as i64))).unwrap();
            file.read_exact(&mut tail).unwrap();
            let marker = b"nan\0";
            let offset = tail
                .windows(marker.len())
                .position(|w| w == marker)
                .unwrap();
            file.seek(SeekFrom::Start(start + offset as u64)).unwrap();
            file.write_all(b"+12\0").unwrap();
            file.sync_all().unwrap();
            assert!(matches!(
                validate_cached_tile(&path, key, || true),
                Err(CachedTileError::Invalid(detail)) if detail.contains("NoData")
            ));
            file.seek(SeekFrom::Start(start + offset as u64)).unwrap();
            file.write_all(marker).unwrap();
            file.sync_all().unwrap();
        }
        let file = std::fs::File::open(&path).unwrap();
        let mut decoder = Decoder::new(file).unwrap();
        let offset = decoder
            .get_tag_u64_vec(tiff::tags::Tag::StripOffsets)
            .unwrap()[0];
        drop(decoder);
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(&13.0f32.to_le_bytes()).unwrap();
        file.sync_all().unwrap();
        assert!(
            !provider.is_tile_on_disk(key),
            "same-size altered samples must not be accepted"
        );
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(63_999_999)
            .unwrap();
        assert!(
            !provider.is_tile_on_disk(key),
            "truncated cache must not be accepted"
        );
    }

    #[test]
    fn canceled_caller_does_not_wait_for_terrain_admission() {
        use std::sync::mpsc;
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        let provider = GedtmProvider::new(root.path().to_owned(), FetchLimits::default());
        provider.set_max_concurrent(1);
        let stale = crate::engine::download_tracker::cancel_all_generation().wrapping_sub(1);
        for fetch in [false, true] {
            let permit = provider.admission.acquire(|| true).unwrap();
            let worker = provider.clone();
            let (sender, receiver) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                crate::engine::download_tracker::with_cached_downloads_only(|| {
                    crate::engine::download_tracker::with_download_generation(stale, || {
                        if fetch {
                            worker.fetch_tile((139, 35));
                        } else {
                            worker.read_disk_bounded((139, 35));
                        }
                    });
                });
                sender.send(()).unwrap();
            });
            let canceled_promptly = receiver.recv_timeout(Duration::from_millis(500)).is_ok();
            drop(permit);
            thread.join().unwrap();
            assert!(
                canceled_promptly,
                "canceled caller waited for terrain admission (fetch={fetch})"
            );
        }
    }

    #[test]
    fn cache_validation_honors_the_callers_canceled_generation() {
        let root = tempfile::tempdir().unwrap();
        let provider = GedtmProvider::new(root.path().to_owned(), FetchLimits::default());
        let key = (139, 35);
        let bounds = super::super::RasterBounds {
            west: 139.,
            east: 140.,
            south: 35.,
            north: 36.,
        };
        let tile = super::super::TerrainTile::from_dense(bounds, 4000, 4000, vec![12.; 16_000_000]);
        let context = crate::engine::lidar::remote::ReadContext {
            resolution_m: None,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds,
        };
        provider.write_tile(key, &tile, &context).unwrap();
        let path = provider.tile_path(key);
        // A valid lookup also primes the in-memory validation memo; a stale
        // caller must not treat that memo as permission to continue.
        assert!(provider.validate_disk(&path, key).is_ok());
        let stale = context.generation.wrapping_sub(1);
        crate::engine::download_tracker::with_download_generation(stale, || {
            assert!(provider.validate_disk(&path, key).is_err());
        });
    }

    #[test]
    fn unreceipted_cache_survives_failed_or_canceled_replacement() {
        use std::io::{Read, Seek, SeekFrom, Write};
        let root = tempfile::tempdir().unwrap();
        let provider = GedtmProvider::new(root.path().to_owned(), FetchLimits::default());
        let key = (139, 35);
        let bounds = super::super::RasterBounds {
            west: 139.,
            east: 140.,
            south: 35.,
            north: 36.,
        };
        let tile = super::super::TerrainTile::from_dense(bounds, 4000, 4000, vec![12.; 16_000_000]);
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let context = crate::engine::lidar::remote::ReadContext {
            resolution_m: None,
            cancel: cancel.clone(),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds,
        };
        provider.write_tile(key, &tile, &context).unwrap();
        let path = provider.tile_path(key);
        // Alter only the receipt marker, leaving the TIFF and pixels intact to
        // model an older cache file written before receipts existed.
        let mut bytes = Vec::new();
        std::fs::File::open(&path)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        let pos = bytes
            .windows(RECEIPT_PREFIX.len())
            .position(|chunk| chunk == RECEIPT_PREFIX.as_bytes())
            .unwrap();
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(pos as u64)).unwrap();
        file.write_all(b"X").unwrap();
        file.sync_all().unwrap();
        drop(file);
        let before = fetcher::FileStamp::of(&path).unwrap();
        assert!(!provider.is_tile_on_disk(key));
        crate::engine::download_tracker::with_cached_downloads_only(|| {
            assert!(provider.get_elevation(35.75, 139.25, true).is_none());
        });
        assert_eq!(
            fetcher::FileStamp::of(&path),
            Some(before),
            "offline failed replacement changed the old tile"
        );
        cancel.store(true, std::sync::atomic::Ordering::Release);
        assert!(provider.write_tile(key, &tile, &context).is_err());
        assert_eq!(
            fetcher::FileStamp::of(&path),
            Some(before),
            "canceled publication changed the old tile"
        );
        cancel.store(false, std::sync::atomic::Ordering::Release);
        provider.write_tile(key, &tile, &context).unwrap();
        assert!(
            provider.is_tile_on_disk(key),
            "successful replacement is receipted"
        );
    }

    #[test]
    #[ignore = "reads public GEDTM30 COG ranges over the network"]
    fn live_global_terrain_metadata_and_tokyo_window() {
        use crate::engine::lidar::remote::{
            AssetSpec, ReadContext, RemoteDataClass, io::HttpRangeReader,
        };
        use std::sync::{Arc, atomic::AtomicBool};
        let context = ReadContext {
            resolution_m: None,
            cancel: Arc::new(AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: super::super::RasterBounds {
                west: 139.0,
                south: 35.0,
                east: 140.0,
                north: 36.0,
            },
        };
        let cache_root = tempfile::tempdir().unwrap();
        let asset = AssetSpec::new(SOURCE_URL)
            .with_data_class(RemoteDataClass::Terrain)
            .with_cache_root(cache_root.path().to_owned());
        let mut reader = HttpRangeReader::open(&asset, &context).unwrap();
        reader.enable_raster_header_readahead();
        validate_source(&mut reader).unwrap();
        let [x, y, _, _] = pixel_window((139, 35)).unwrap();
        let values = read_numeric_window(reader, [x, y, x + 16, y + 16], || false).unwrap();
        assert!(values.iter().any(|v| v.is_finite()));
    }

    #[test]
    #[ignore = "downloads and caches one public GEDTM30 degree tile"]
    fn live_global_terrain_downloads_and_restores_offline() {
        use super::super::{ElevationSource, TerrainManager, TerrainManagerConfig};
        let root = tempfile::tempdir().unwrap();
        let config = TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_gedtm30: true,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            ..Default::default()
        };
        let manager = TerrainManager::with_config(Some(root.path().to_owned()), config.clone());
        let sample = manager.get_elevation_sample_blocking(35.75, 139.25);
        assert_eq!(sample.source, ElevationSource::Gedtm30);
        assert!(sample.elevation_m.is_finite());
        assert!(manager.inner.gedtm30.tile_path((139, 35)).is_file());
        let restored = TerrainManager::with_config(
            Some(root.path().to_owned()),
            TerrainManagerConfig {
                downloads_offline: true,
                ..config
            },
        );
        let offline = restored.get_elevation_sample_blocking(35.75, 139.25);
        assert_eq!(offline.source, ElevationSource::Gedtm30);
        assert_eq!(offline.elevation_m, sample.elevation_m);
    }
}
