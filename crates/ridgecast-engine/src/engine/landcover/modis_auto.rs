//! High-Arctic Greenland fallback from the 2021 MODIS IGBP land-cover mosaic.
//!
//! The published server does not provide an entity validator. To avoid mixing
//! ranges from different versions, acquire the complete bounded file, verify its
//! pinned SHA-256, and only then decode local TIFF chunks.
use super::{LandCoverClass, LandCoverTile};
use super::{LandCoverManager, remove_invalid_automatic_crop};
use crate::engine::terrain::RasterBounds;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tiff::decoder::{ChunkType, Decoder, DecodingResult};
use tiff::tags::Tag;

pub(super) const SIZE: u32 = 3600;
const SOURCE_BYTES: u64 = 132_512_453;
const SOURCE_SHA256: &str = "2f3d30048f1d02394a5564c05c7011ffd0b087a676796b7d1f149cbc6325d764";
pub(super) const URL: &str = "https://zenodo.org/records/8338928/files/lc_mcd12q1v061.t1_c_500m_s_20210101_20211231_go_epsg.4326_v20230818.tif?download=1";
const SCALE: f64 = 0.004_166_667;
const NORTH: f64 = 87.37;
const CROP_RECEIPT_PREFIX: &str = "ridgecast-modis-2021-sha256:";
static SEQUENCE: AtomicU64 = AtomicU64::new(0);
static ACQUISITION: std::sync::Mutex<()> = std::sync::Mutex::new(());
static VERIFIED: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, (u64, std::time::SystemTime)>>,
> = std::sync::OnceLock::new();
pub(super) use super::worldcover_auto::AutomaticTile;

pub(super) fn id(lat: i32, lon: i32) -> String {
    let a = if lat < 0 { 's' } else { 'n' };
    let b = if lon < 0 { 'w' } else { 'e' };
    format!("modis2021_{a}{:02}_{b}{:03}", lat.abs(), lon.abs())
}
/// Conservative geographic envelope for the uncovered northern Greenland area.
pub(super) fn valid_point(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (82.75..84.0).contains(&lat)
        && (-75.0..-10.0).contains(&lon)
}
pub(super) fn cell_point(lat: i32, lon: i32) -> Option<(f64, f64)> {
    let latitude = lat as f64 + if lat == 82 { 0.875 } else { 0.5 };
    let longitude = lon as f64 + 0.5;
    valid_point(latitude, longitude).then_some((latitude, longitude))
}
/// Approximate mapping from official IGBP Type 1 classes to RF assumptions.
pub(super) fn crosswalk(code: u8) -> Option<LandCoverClass> {
    Some(match code {
        1 | 2 => LandCoverClass::EvergreenForest,
        3 | 4 => LandCoverClass::DeciduousForest,
        5 => LandCoverClass::MixedForest,
        6..=8 => LandCoverClass::ShrubScrub,
        9 | 10 => LandCoverClass::GrasslandHerbaceous,
        11 => LandCoverClass::EmergentHerbaceousWetlands,
        12 | 14 => LandCoverClass::CultivatedCrops,
        13 => LandCoverClass::DevelopedMediumIntensity,
        15 => LandCoverClass::PerennialIceSnow,
        16 => LandCoverClass::BarrenLand,
        17 => LandCoverClass::OpenWater,
        _ => return None,
    })
}
fn from_raw(lat: i32, lon: i32, original: Vec<u8>) -> Option<AutomaticTile> {
    if original.len() != SIZE as usize * SIZE as usize {
        return None;
    }
    let data = original
        .iter()
        .enumerate()
        .map(|(i, value)| {
            let y = i / SIZE as usize;
            let latitude = lat as f64 + 1.0 - (y as f64 + 0.5) / SIZE as f64;
            if valid_point(latitude, lon as f64 + 0.5) {
                crosswalk(*value).map_or(0, |v| v as u8)
            } else {
                0
            }
        })
        .collect();
    let source_sha256 = format!("{:x}", Sha256::digest(&original));
    Some(AutomaticTile {
        tile: Arc::new(LandCoverTile {
            id: id(lat, lon),
            min_lat: lat as f64,
            max_lat: lat as f64 + 1.0,
            min_lon: lon as f64,
            max_lon: lon as f64 + 1.0,
            width: SIZE,
            height: SIZE,
            data,
        }),
        original,
        source_sha256,
        cache_revision: 0,
        file_stamp: None,
    })
}
pub(super) fn file_stamp(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}
fn checked_stamp(path: &Path) -> Result<Option<(u64, std::time::SystemTime)>, String> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(Some((m.len(), m.modified().map_err(|e| e.to_string())?))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}
pub(super) fn load(path: &Path, lat: i32, lon: i32) -> Option<AutomaticTile> {
    let before = file_stamp(path)?;
    let revision = crate::engine::disk_cache::land_cover_crop_revision(path);
    let mut d = Decoder::new(BufReader::new(
        crate::offline_verification::open_source(path).ok()?,
    ))
    .ok()?;
    if d.dimensions().ok()? != (SIZE, SIZE) || d.colortype().ok()? != tiff::ColorType::Gray(8) {
        return None;
    }
    let receipt = d.get_tag_ascii_string(Tag::ImageDescription).ok()?;
    let expected = receipt
        .trim_end_matches('\0')
        .strip_prefix(CROP_RECEIPT_PREFIX)?;
    let mut t = match d.read_image().ok()? {
        DecodingResult::U8(raw) => from_raw(lat, lon, raw),
        _ => None,
    }?;
    if t.source_sha256 != expected {
        return None;
    }
    if file_stamp(path)? != before
        || crate::engine::disk_cache::land_cover_crop_revision(path) != revision
    {
        return None;
    }
    t.file_stamp = Some(before);
    t.cache_revision = revision;
    Some(t)
}
fn active(
    ticket: crate::engine::download_tracker::DownloadTicket,
    cancel: &AtomicBool,
    generation: u64,
) -> bool {
    !cancel.load(Ordering::Relaxed)
        && crate::engine::download_tracker::is_cancel_generation_current(generation)
        && crate::engine::download_tracker::checkpoint_cancellable(ticket, &|| {
            cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::is_cancel_generation_current(generation)
        })
}
fn validate_source(path: &Path, is_active: &dyn Fn() -> bool) -> Result<bool, String> {
    let Some(before) = checked_stamp(path)? else {
        return Ok(false);
    };
    if before.0 != SOURCE_BYTES {
        return Ok(false);
    }
    let cache = VERIFIED.get_or_init(Default::default);
    if cache.lock().unwrap_or_else(|e| e.into_inner()).get(path) == Some(&before) {
        return Ok(true);
    }
    let mut f = BufReader::new(File::open(path).map_err(|e| e.to_string())?);
    let mut h = Sha256::new();
    let mut b = vec![0u8; 1024 * 1024];
    loop {
        if !is_active() {
            return Err("MODIS validation canceled".into());
        }
        let n = f.read(&mut b).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&b[..n]);
    }
    if checked_stamp(path)? != Some(before) {
        return Err("MODIS source changed during validation".into());
    }
    if format!("{:x}", h.finalize()) != SOURCE_SHA256 {
        return Ok(false);
    }
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(path.to_path_buf(), before);
    Ok(true)
}
#[derive(Debug)]
pub(super) enum DownloadError {
    Deferred(std::time::Duration),
    Failed(String),
}

impl From<String> for DownloadError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

fn get_source(
    path: &Path,
    ticket: crate::engine::download_tracker::DownloadTicket,
    cancel: &AtomicBool,
    generation: u64,
    progress: &str,
) -> Result<(), DownloadError> {
    use crate::engine::source_health::{Outcome, Source, http_outcome};

    if validate_source(path, &|| active(ticket, cancel, generation))? {
        return Ok(());
    }
    let source = Source::new("MODIS land cover", URL);
    source.check_deferral().map_err(DownloadError::Deferred)?;
    let _reservation = crate::engine::disk_cache::reserve_storage(
        crate::engine::disk_cache::CacheCategory::LandCover,
        path,
        SOURCE_BYTES,
        || active(ticket, cancel, generation),
    )
    .map_err(|e| format!("MODIS cache capacity: {e:?}"))?;
    let temp = path.with_extension(format!(
        "source-{}-{}.tmp",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let client = reqwest::blocking::Client::builder()
        .user_agent(concat!("RidgeCast/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?;
    if !active(ticket, cancel, generation) {
        return Err(DownloadError::Failed("MODIS download canceled".into()));
    }
    let mut attempt = Some(source.admit().map_err(DownloadError::Deferred)?);
    let mut outcome = Outcome::LocalError;
    let result = (|| -> Result<(), String> {
        let mut response = client.get(URL).send().map_err(|error| {
            outcome = Outcome::Transport;
            error.without_url().to_string()
        })?;
        if !response.status().is_success() {
            outcome = http_outcome(response.status(), response.headers());
            return Err(format!(
                "MODIS provider returned HTTP {}",
                response.status()
            ));
        }
        if response.content_length().is_some_and(|n| n != SOURCE_BYTES) {
            outcome = Outcome::InvalidData;
            return Err("MODIS source length does not match pinned product".into());
        }
        crate::engine::download_tracker::update_download_total_bytes(
            progress,
            SOURCE_BYTES as usize,
        );
        let mut file = File::create(&temp).map_err(|e| e.to_string())?;
        let mut h = Sha256::new();
        let mut count = 0u64;
        let mut b = vec![0u8; 256 * 1024];
        loop {
            if !active(ticket, cancel, generation) {
                return Err("MODIS download canceled".into());
            }
            let n = response.read(&mut b).map_err(|error| {
                outcome = Outcome::Transport;
                error.to_string()
            })?;
            if n == 0 {
                break;
            }
            count = count.checked_add(n as u64).ok_or("MODIS size overflow")?;
            if count > SOURCE_BYTES {
                outcome = Outcome::InvalidData;
                return Err("MODIS response exceeds pinned length".into());
            }
            file.write_all(&b[..n]).map_err(|e| e.to_string())?;
            h.update(&b[..n]);
            crate::engine::download_tracker::update_download_progress(progress, count as usize);
        }
        if count != SOURCE_BYTES || format!("{:x}", h.finalize()) != SOURCE_SHA256 {
            outcome = Outcome::InvalidData;
            return Err("MODIS source checksum mismatch".into());
        }
        if let Some(attempt) = attempt.take() {
            attempt.finish(Outcome::Success);
        }
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        if !active(ticket, cancel, generation) {
            return Err("MODIS download canceled".into());
        }
        loop {
            // Never hash a large file or wait on pause while holding the
            // cache mutation lock. Recheck its stamp before publication.
            let before = checked_stamp(path)?;
            let valid =
                before.is_some() && validate_source(path, &|| active(ticket, cancel, generation))?;
            let guard = crate::engine::disk_cache::mutation_guard(path);
            if checked_stamp(path)? != before {
                drop(guard);
                continue;
            }
            if valid {
                std::fs::remove_file(&temp).map_err(|e| e.to_string())?;
                return Ok(());
            }
            if before.is_some() {
                std::fs::remove_file(path).map_err(|e| e.to_string())?;
                crate::engine::disk_cache::note_file_removed(path);
            }
            std::fs::rename(&temp, path).map_err(|e| e.to_string())?;
            crate::engine::disk_cache::note_file_written(path, SOURCE_BYTES);
            return Ok(());
        }
    })();
    if let Some(attempt) = attempt {
        attempt.finish(if active(ticket, cancel, generation) {
            outcome
        } else {
            Outcome::Canceled
        });
    }
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    Ok(result?)
}
fn decode_crop(
    path: &Path,
    lat: i32,
    lon: i32,
    canceled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    let stamp = checked_stamp(path)?.ok_or("MODIS source missing")?;
    let mut d = Decoder::new(BufReader::new(File::open(path).map_err(|e| e.to_string())?))
        .map_err(|e| e.to_string())?;
    if d.dimensions().map_err(|e| e.to_string())? != (86_400, 35_849)
        || d.colortype().map_err(|e| e.to_string())? != tiff::ColorType::Gray(8)
        || d.get_chunk_type() != ChunkType::Tile
        || d.chunk_dimensions() != (1024, 1024)
    {
        return Err("MODIS source raster shape changed".into());
    }
    let scale = d
        .get_tag_f64_vec(Tag::ModelPixelScaleTag)
        .map_err(|e| e.to_string())?;
    let tie = d
        .get_tag_f64_vec(Tag::ModelTiepointTag)
        .map_err(|e| e.to_string())?;
    let keys = d
        .get_tag_u16_vec(Tag::GeoKeyDirectoryTag)
        .map_err(|e| e.to_string())?;
    if scale.len() < 2
        || (scale[0] - SCALE).abs() > 1e-12
        || (scale[1] - SCALE).abs() > 1e-12
        || tie.len() < 6
        || tie[..6] != [0., 0., 0., -180., NORTH, 0.]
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
        return Err("MODIS source georeferencing changed".into());
    }
    let across = 86_400u32.div_ceil(1024);
    let mut output = vec![0u8; SIZE as usize * SIZE as usize];
    let x0 = (((lon as f64 + 180.) / SCALE).floor() as u32) / 1024;
    let x1 = ((((lon as f64 + 181.) / SCALE).ceil() as u32).min(86_400) - 1) / 1024;
    let y0 = (((NORTH - (lat as f64 + 1.)) / SCALE).floor().max(0.) as u32) / 1024;
    let y1 = ((((NORTH - lat as f64) / SCALE).ceil() as u32).min(35_849) - 1) / 1024;
    for cy in y0..=y1 {
        for cx in x0..=x1 {
            if canceled() {
                return Err("MODIS crop canceled".into());
            }
            let i = cy * across + cx;
            let (w, h) = d.chunk_data_dimensions(i);
            let values = match d.read_chunk(i).map_err(|e| e.to_string())? {
                DecodingResult::U8(v) => v,
                _ => return Err("invalid MODIS chunk type".into()),
            };
            if values.len() != w as usize * h as usize {
                return Err("invalid MODIS chunk length".into());
            }
            for y in 0..SIZE {
                if y % 128 == 0 && canceled() {
                    return Err("MODIS crop canceled".into());
                }
                let latitude = lat as f64 + 1. - (y as f64 + 0.5) / SIZE as f64;
                if !valid_point(latitude, lon as f64 + 0.5) {
                    continue;
                }
                let sy = ((NORTH - latitude) / SCALE).floor() as u32;
                if sy / 1024 != cy {
                    continue;
                }
                for x in 0..SIZE {
                    let longitude = lon as f64 + (x as f64 + 0.5) / SIZE as f64;
                    let sx = ((longitude + 180.) / SCALE).floor() as u32;
                    if sx / 1024 == cx {
                        output[y as usize * SIZE as usize + x as usize] = values
                            [(sy - cy * 1024) as usize * w as usize + (sx - cx * 1024) as usize];
                    }
                }
            }
        }
    }
    if checked_stamp(path)? != Some(stamp) {
        return Err("MODIS source changed during crop decoding".into());
    }
    Ok(output)
}
pub(super) fn derive_cached(
    path: &Path,
    lat: i32,
    lon: i32,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<AutomaticTile, String> {
    let cancel = cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let generation = crate::engine::download_tracker::current_download_generation();
    let is_active = || {
        !cancel.load(Ordering::Relaxed)
            && crate::engine::download_tracker::current_task_active()
            && crate::engine::download_tracker::is_cancel_generation_current(generation)
    };
    let _admission = acquire(&is_active)?;
    let source = path
        .parent()
        .ok_or("missing MODIS cache directory")?
        .join("modis2021_global.tif");
    let _source_lease = source_lease(&source, &is_active)?;
    if !validate_source(&source, &is_active)? {
        return Err("verified MODIS source is unavailable offline".into());
    }
    publish_crop(path, lat, lon, &source, &is_active)
}
fn acquire(is_active: &dyn Fn() -> bool) -> Result<std::sync::MutexGuard<'static, ()>, String> {
    loop {
        if !is_active() {
            return Err("MODIS operation canceled".into());
        }
        match ACQUISITION.try_lock() {
            Ok(g) => return Ok(g),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            Err(std::sync::TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
        }
    }
}

fn source_lease(
    source: &Path,
    is_active: &dyn Fn() -> bool,
) -> Result<crate::engine::disk_cache::CacheLease, String> {
    crate::engine::disk_cache::CacheLease::acquire_while(source.to_path_buf(), &|| is_active())
        .ok_or_else(|| "MODIS source lease canceled".into())
}
pub(super) fn download(
    path: &Path,
    lat: i32,
    lon: i32,
    ticket: crate::engine::download_tracker::DownloadTicket,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<AutomaticTile, DownloadError> {
    let cancel = cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let generation = crate::engine::download_tracker::current_download_generation();
    let is_active = || active(ticket, &cancel, generation);
    let _admission = acquire(&is_active)?;
    let source = path
        .parent()
        .ok_or_else(|| "missing MODIS cache directory".to_string())?
        .join("modis2021_global.tif");
    let _source_lease = source_lease(&source, &is_active)?;
    get_source(&source, ticket, &cancel, generation, &id(lat, lon))?;
    Ok(publish_crop(path, lat, lon, &source, &is_active)?)
}
fn publish_crop(
    path: &Path,
    lat: i32,
    lon: i32,
    source: &Path,
    is_active: &dyn Fn() -> bool,
) -> Result<AutomaticTile, String> {
    let raw = decode_crop(source, lat, lon, &|| !is_active())?;
    let tile = from_raw(lat, lon, raw).ok_or("invalid MODIS crop")?;
    let _reservation = crate::engine::disk_cache::reserve_storage(
        crate::engine::disk_cache::CacheCategory::LandCover,
        path,
        16 * 1024 * 1024,
        is_active,
    )
    .map_err(|e| format!("MODIS crop cache capacity: {e:?}"))?;
    let temp = path.with_extension(format!(
        "modis2021-{}-{}.tmp",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> Result<(), String> {
        let mut f = File::create(&temp).map_err(|e| e.to_string())?;
        let mut encoder = tiff::encoder::TiffEncoder::new(&mut f).map_err(|e| e.to_string())?;
        let mut image = encoder
            .new_image::<tiff::encoder::colortype::Gray8>(SIZE, SIZE)
            .map_err(|e| e.to_string())?;
        let receipt = format!("{CROP_RECEIPT_PREFIX}{}", tile.source_sha256);
        image
            .encoder()
            .write_tag(Tag::ImageDescription, receipt.as_str())
            .map_err(|e| e.to_string())?;
        image
            .encoder()
            .write_tag(
                Tag::Artist,
                "R. Simoes / OpenGeoHub; MODIS MCD12Q1 v061, 2021",
            )
            .map_err(|e| e.to_string())?;
        image
            .encoder()
            .write_tag(
                Tag::Copyright,
                "CC BY-SA 4.0; https://doi.org/10.5281/zenodo.8338928; resampled by RidgeCast; RF classes mapped for analysis",
            )
            .map_err(|e| e.to_string())?;
        image.rows_per_strip(128).map_err(|e| e.to_string())?;
        let mut offset = 0;
        while image.next_strip_sample_count() > 0 {
            if !is_active() {
                return Err("MODIS crop canceled".into());
            }
            let count = image.next_strip_sample_count() as usize;
            image
                .write_strip(&tile.original[offset..offset + count])
                .map_err(|e| e.to_string())?;
            offset += count;
        }
        image.finish().map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        if !is_active() {
            return Err("MODIS crop canceled".into());
        }
        loop {
            let before = checked_stamp(path)?;
            let valid = before.is_some() && load(path, lat, lon).is_some();
            let guard = crate::engine::disk_cache::mutation_guard(path);
            if checked_stamp(path)? != before {
                drop(guard);
                continue;
            }
            if valid {
                std::fs::remove_file(&temp).map_err(|e| e.to_string())?;
                return Ok(());
            }
            if before.is_some() {
                std::fs::remove_file(path).map_err(|e| e.to_string())?;
                crate::engine::disk_cache::note_file_removed(path);
            }
            std::fs::rename(&temp, path).map_err(|e| e.to_string())?;
            crate::engine::disk_cache::note_file_written(
                path,
                std::fs::metadata(path).map_or(0, |m| m.len()),
            );
            return Ok(());
        }
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result?;
    load(path, lat, lon).ok_or_else(|| "published MODIS crop could not be validated".into())
}

impl LandCoverManager {
    pub(super) fn loaded_modis(&self, lat: f64, lon: f64) -> Option<Arc<self::AutomaticTile>> {
        self.synchronize_automatic_crops();
        if !self::valid_point(lat, lon) {
            return None;
        }
        let id = self::id(lat.floor() as i32, lon.floor() as i32);
        self.automatic_tiles.write().ok()?.get(&id).cloned()
    }

    /// Load a previously prepared automatic crop without network access.
    pub(super) fn load_modis(&self, lat: f64, lon: f64) -> Option<Arc<self::AutomaticTile>> {
        if !self::valid_point(lat, lon) {
            return None;
        }
        let cell = (lat.floor() as i32, lon.floor() as i32);
        self.load_automatic_crop(self::id(cell.0, cell.1), cell, self::load, true)
    }

    /// Fetch one spatially bounded crop on a worker, sharing in-flight requests.
    pub(super) fn fetch_modis_cancellable(
        &self,
        lat: f64,
        lon: f64,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Option<Arc<self::AutomaticTile>> {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return None;
        }
        if let Some(tile) = self.load_modis(lat, lon) {
            return Some(tile);
        }
        if !self::valid_point(lat, lon) || crate::engine::terrain::is_main_thread() {
            return None;
        }
        let (lat, lon) = (lat.floor() as i32, lon.floor() as i32);
        let id = self::id(lat, lon);
        let (cell_lat, cell_lon) = self::cell_point(lat, lon)?;
        let cache_only = || {
            crate::engine::download_tracker::control_state()
                == crate::engine::download_tracker::DownloadControlState::Offline
                || crate::engine::download_tracker::current_download_policy().cached_only
        };
        loop {
            if let Some(tile) = self.load_modis(cell_lat, cell_lon) {
                return Some(tile);
            }
            if !cache_only()
                && self
                    .failed_tiles
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&id)
            {
                return None;
            }
            let mut in_flight = self
                .in_flight_downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if in_flight.insert(id.clone()) {
                break;
            }
            drop(in_flight);
            if !crate::engine::download_tracker::current_task_active()
                || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
            {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        self.active_downloads.fetch_add(1, Ordering::Relaxed);
        let result = (|| {
            let path = self.cache_dir.join(format!("{id}.tif"));
            if cache_only() {
                let tile = Arc::new(self::derive_cached(&path, lat, lon, cancel.cloned()).ok()?);
                self.synchronize_automatic_crops();
                self.automatic_tiles
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .put(id.clone(), tile.clone());
                self.data_revision.fetch_add(1, Ordering::Release);
                return Some(tile);
            }
            let ticket = crate::engine::download_tracker::begin_download_cancellable(&|| {
                cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
            })?;
            // A corrupt partial or stale file cannot block a fresh atomic publication.
            remove_invalid_automatic_crop(&path, || self::load(&path, lat, lon).is_some());
            let url = self::URL.to_string();
            crate::engine::download_tracker::register_download(
                id.clone(),
                "LandCover".into(),
                RasterBounds {
                    west: lon as f64,
                    south: lat as f64,
                    east: lon as f64 + 1.0,
                    north: lat as f64 + 1.0,
                },
                "500m (MODIS 2021)".into(),
                None,
                Some(url),
            );
            self.download_attempts.fetch_add(1, Ordering::Relaxed);
            match self::download(&path, lat, lon, ticket, cancel.cloned()) {
                Ok(tile) => {
                    crate::engine::download_tracker::unregister_download(&id);
                    let tile = Arc::new(tile);
                    self.synchronize_automatic_crops();
                    self.automatic_tiles
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .put(id.clone(), tile.clone());
                    self.data_revision.fetch_add(1, Ordering::Release);
                    Some(tile)
                }
                Err(self::DownloadError::Deferred(delay)) => {
                    crate::engine::download_tracker::unregister_download(&id);
                    self.failed_tiles
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .defer(id.clone(), delay);
                    None
                }
                Err(self::DownloadError::Failed(error)) => {
                    if !cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
                        && crate::engine::download_tracker::current_task_active()
                        && crate::engine::download_tracker::checkpoint_cancellable(ticket, &|| {
                            cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
                        })
                    {
                        crate::engine::download_tracker::mark_download_failed_with_detail(
                            &id, error,
                        );
                        self.failed_tiles
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(id.clone());
                    } else {
                        crate::engine::download_tracker::unregister_download(&id);
                    }
                    None
                }
            }
        })();
        self.active_downloads.fetch_sub(1, Ordering::Relaxed);
        self.in_flight_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn class_mapping_and_area_are_conservative() {
        assert_eq!(crosswalk(15), Some(LandCoverClass::PerennialIceSnow));
        assert_eq!(crosswalk(16), Some(LandCoverClass::BarrenLand));
        assert_eq!(crosswalk(17), Some(LandCoverClass::OpenWater));
        assert_eq!(crosswalk(0), None);
        assert_eq!(crosswalk(255), None);
        assert!(!valid_point(82.749, -41.0));
        assert!(valid_point(82.75, -41.0));
        assert!(valid_point(83.5, -32.0));
        assert!(!valid_point(84.0, -32.0));
        assert!(cell_point(82, -41).is_some());
        assert!(cell_point(83, -41).is_some());
        assert!(cell_point(84, -41).is_none());
        assert!(cell_point(83, 10).is_none());
    }
    #[test]
    fn cached_source_lease_is_cancellable_and_scoped() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("modis2021_global.tif");
        assert!(source_lease(&source, &|| false).is_err());
        assert!(!crate::engine::disk_cache::is_leased(&source));
        {
            let _lease = source_lease(&source, &|| true).unwrap();
            assert!(crate::engine::disk_cache::is_leased(&source));
        }
        assert!(!crate::engine::disk_cache::is_leased(&source));
    }
    #[test]
    fn crop_receipt_rejects_altered_same_length_samples() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("modis2021_n83_w041.tif");
        let raw = vec![15u8; SIZE as usize * SIZE as usize];
        let digest = format!("{CROP_RECEIPT_PREFIX}{:x}", Sha256::digest(&raw));
        let mut f = File::create(&path).unwrap();
        let mut encoder = tiff::encoder::TiffEncoder::new(&mut f).unwrap();
        let mut image = encoder
            .new_image::<tiff::encoder::colortype::Gray8>(SIZE, SIZE)
            .unwrap();
        image
            .encoder()
            .write_tag(Tag::ImageDescription, digest.as_str())
            .unwrap();
        image.write_data(&raw).unwrap();
        drop(f);
        assert!(load(&path, 83, -41).is_some());
        let mut bytes = std::fs::read(&path).unwrap();
        let at = bytes
            .windows(1024)
            .position(|b| b.iter().all(|v| *v == 15))
            .unwrap();
        bytes[at + 500] = 16;
        std::fs::write(&path, &bytes).unwrap();
        assert!(load(&path, 83, -41).is_none());
    }

    #[test]
    #[ignore = "downloads the pinned 132 MB public MODIS 2021 mosaic"]
    fn live_download_greenland_crop_and_restore_offline() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        crate::engine::download_tracker::set_offline(false);
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(super::super::LandCoverManager::new(Some(
            root.path().to_path_buf(),
        )));
        let live = manager.clone();
        std::thread::spawn(move || {
            let tile = live
                .fetch_modis_cancellable(83.3, -40.0, None)
                .unwrap_or_else(|| {
                    panic!(
                        "live MODIS crop: {:?}",
                        crate::engine::download_tracker::get_active_downloads()
                    )
                });
            assert_eq!(tile.original_at(83.3, -40.0), Some(16));
            assert_eq!(
                tile.tile.get_pixel(83.3, -40.0),
                LandCoverClass::BarrenLand as u8
            );
        })
        .join()
        .unwrap();
        crate::engine::download_tracker::set_offline(true);
        let restored = Arc::new(super::super::LandCoverManager::new(Some(
            root.path().to_path_buf(),
        )));
        std::thread::spawn(move || {
            let tile = restored
                .load_modis(83.3, -40.0)
                .expect("offline MODIS crop");
            assert_eq!(tile.original_at(83.3, -40.0), Some(16));
            let sample = restored.categorical_sample(83.3, -40.0).unwrap();
            assert_eq!(sample.original_class, 16);
            assert_eq!(sample.mapped_class, Some(LandCoverClass::BarrenLand));
            // This degree has not previously been cropped. It must be derived
            // from the already verified shared source without network access.
            let other = restored
                .fetch_modis_cancellable(83.5, -32.0, None)
                .expect("offline crop from shared MODIS source");
            assert_eq!(other.original_at(83.5, -32.0), Some(15));
        })
        .join()
        .unwrap();
        crate::engine::download_tracker::set_offline(false);
        let cache_only = Arc::new(super::super::LandCoverManager::new(Some(
            root.path().to_path_buf(),
        )));
        std::thread::spawn(move || {
            crate::engine::download_tracker::with_cached_downloads_only(|| {
                let tile = cache_only
                    .fetch_modis_cancellable(83.0, -41.0, None)
                    .expect("cache-only crop from shared MODIS source");
                // The one-arc-second crop samples its pixel center; the
                // independently checked MODIS pixel at that center is 16.
                assert_eq!(tile.original_at(83.0, -41.0), Some(16));
            });
        })
        .join()
        .unwrap();
    }
}
