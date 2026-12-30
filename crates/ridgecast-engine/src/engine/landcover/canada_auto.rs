//! Canadian Land Cover 2020, sampled from the official projected COG.
use super::{LandCoverClass, LandCoverTile};
use super::{LandCoverManager, remove_invalid_automatic_crop};
use crate::engine::terrain::RasterBounds;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// One arc-second samples, chosen by nearest neighbour from the 30 m source.
/// This bounds resident memory to the same spatial resolution as NLCD.
pub(super) const SIZE: u32 = 3600;
const CROP_RECEIPT_PREFIX: &str = "ridgecast-canada-2020-sha256:";
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static ACQUISITION: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) use super::worldcover_auto::AutomaticTile;

pub(super) fn id(lat: i32, lon: i32) -> String {
    let lat_prefix = if lat < 0 { 's' } else { 'n' };
    let lon_prefix = if lon < 0 { 'w' } else { 'e' };
    format!(
        "canada2020_{lat_prefix}{:02}_{lon_prefix}{:03}",
        lat.abs(),
        lon.abs()
    )
}

pub(super) const URL: &str = "https://datacube-prod-data-public.s3.ca-central-1.amazonaws.com/store/land/landcover/landcover-2020-classification.tif";

// Extent of the published raster, bounded conservatively to the high Arctic
// fallback. Actual land coverage is determined by the source NoData pixels.
pub(super) fn valid_point(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (82.75..84.4564).contains(&lat)
        && (-177.3..-9.97).contains(&lon)
}

pub(super) fn cell_point(lat: i32, lon: i32) -> Option<(f64, f64)> {
    let latitude = (lat as f64 + 0.875).min(84.25);
    let west = (lon as f64).max(-177.3);
    let east = (lon as f64 + 1.0).min(-9.97);
    if !(82..=84).contains(&lat) || west >= east {
        return None;
    }
    let longitude = (west + east) * 0.5;
    valid_point(latitude, longitude).then_some((latitude, longitude))
}

pub(super) fn crosswalk(code: u8) -> Option<LandCoverClass> {
    Some(match code {
        1 | 2 => LandCoverClass::EvergreenForest,
        5 => LandCoverClass::DeciduousForest,
        6 => LandCoverClass::MixedForest,
        8 | 11 => LandCoverClass::ShrubScrub,
        10 | 12 => LandCoverClass::GrasslandHerbaceous,
        13 | 16 => LandCoverClass::BarrenLand,
        14 => LandCoverClass::EmergentHerbaceousWetlands,
        15 => LandCoverClass::CultivatedCrops,
        17 => LandCoverClass::DevelopedMediumIntensity,
        18 => LandCoverClass::OpenWater,
        19 => LandCoverClass::PerennialIceSnow,
        _ => return None,
    })
}

fn from_raw(lat: i32, lon: i32, original: Vec<u8>) -> Option<AutomaticTile> {
    use sha2::{Digest, Sha256};
    if original.len() != SIZE as usize * SIZE as usize {
        return None;
    }
    let data = original
        .iter()
        .map(|value| crosswalk(*value).map_or(0, |class| class as u8))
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
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

pub(super) fn load(path: &Path, lat: i32, lon: i32) -> Option<AutomaticTile> {
    let before = file_stamp(path)?;
    let before_revision = crate::engine::disk_cache::land_cover_crop_revision(path);
    let mut decoder = tiff::decoder::Decoder::new(BufReader::new(
        crate::offline_verification::open_source(path).ok()?,
    ))
    .ok()?;
    if decoder.dimensions().ok()? != (SIZE, SIZE)
        || decoder.colortype().ok()? != tiff::ColorType::Gray(8)
    {
        return None;
    }
    let receipt = decoder
        .get_tag_ascii_string(tiff::tags::Tag::ImageDescription)
        .ok()?;
    let expected = receipt
        .trim_end_matches('\0')
        .strip_prefix(CROP_RECEIPT_PREFIX)?;
    let mut tile = match decoder.read_image().ok()? {
        tiff::decoder::DecodingResult::U8(raw) => from_raw(lat, lon, raw),
        _ => None,
    }?;
    if tile.source_sha256 != expected
        || file_stamp(path)? != before
        || crate::engine::disk_cache::land_cover_crop_revision(path) != before_revision
    {
        return None;
    }
    tile.file_stamp = Some(before);
    tile.cache_revision = before_revision;
    Some(tile)
}

pub(super) fn download(
    path: &Path,
    lat: i32,
    lon: i32,
    ticket: crate::engine::download_tracker::DownloadTicket,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<AutomaticTile, String> {
    use crate::engine::lidar::remote::{
        AssetSpec, ReadContext, RemoteDataClass, io::HttpRangeReader,
    };
    let context = ReadContext {
        resolution_m: Some(30.0),
        cancel: cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false))),
        generation: crate::engine::download_tracker::current_download_generation(),
        bounds: RasterBounds {
            west: lon as f64,
            south: lat as f64,
            east: lon as f64 + 1.0,
            north: lat as f64 + 1.0,
        },
    };
    // Projected crops can require about 120 MiB for grouped samples. Serialize
    // them independently of the coverage pool and remain cancellable while waiting.
    let _admission = loop {
        if context.check().is_err()
            || !crate::engine::download_tracker::checkpoint_cancellable(ticket, &|| {
                context.check().is_err()
            })
        {
            return Err("Canada land-cover download canceled".into());
        }
        match ACQUISITION.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
        }
    };
    let source = AssetSpec::new(URL)
        .with_data_class(RemoteDataClass::LandCover)
        .with_cache_root(
            path.parent()
                .ok_or("missing land-cover cache directory")?
                .to_path_buf(),
        );
    let mut reader = HttpRangeReader::open(&source, &context).map_err(|error| error.to_string())?;
    // Adjacent source TIFF tiles often share 1 MiB transport blocks. Reuse
    // those bounded blocks instead of issuing many small range requests.
    reader.enable_raster_header_readahead();
    let transform =
        crate::engine::lidar::remote::crs::Transform::new(3979).map_err(|error| error.reason())?;
    let raw = crate::engine::cog::read_projected_u8(
        reader,
        [SIZE, SIZE],
        |x, y| {
            let latitude = lat as f64 + 1.0 - (y as f64 + 0.5) / SIZE as f64;
            let longitude = lon as f64 + (x as f64 + 0.5) / SIZE as f64;
            if !valid_point(latitude, longitude) {
                return None;
            }
            let (east, north) = transform.to_source(longitude, latitude).ok()?;
            let sx = ((east + 2_600_010.0) / 30.0).floor();
            let sy = ((3_914_940.0 - north) / 30.0).floor();
            ((0.0..190_001.0).contains(&sx) && (0.0..160_001.0).contains(&sy))
                .then_some((sx as u32, sy as u32))
        },
        &|| {
            context.check().is_err()
                || !crate::engine::download_tracker::checkpoint_cancellable(ticket, &|| {
                    context.check().is_err()
                })
        },
    )
    .map_err(|error| format!("Canada land-cover crop: {error}"))?;
    if context.check().is_err()
        || !crate::engine::download_tracker::checkpoint_cancellable(ticket, &|| {
            context.check().is_err()
        })
    {
        return Err("Canada land-cover download canceled".into());
    }
    let tile = from_raw(lat, lon, raw).ok_or("invalid Canada land-cover crop")?;
    let _reservation = crate::engine::disk_cache::reserve_storage(
        crate::engine::disk_cache::CacheCategory::LandCover,
        path,
        16 * 1024 * 1024,
        || {
            context.check().is_ok()
                && crate::engine::download_tracker::checkpoint_cancellable(ticket, &|| {
                    context.check().is_err()
                })
        },
    )
    .map_err(|error| format!("Canada land-cover cache capacity: {error:?}"))?;
    // Publish only a fully encoded and closed TIFF. The name is recognized by
    // the land-cover inventory, so a newly downloaded crop invalidates RF caches.
    let tmp = path.with_extension(format!(
        "canada2020-{}-{}.tmp",
        std::process::id(),
        TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> Result<(), String> {
        let mut file = File::create(&tmp).map_err(|e| e.to_string())?;
        let mut encoder = tiff::encoder::TiffEncoder::new(&mut file).map_err(|e| e.to_string())?;
        let mut image = encoder
            .new_image::<tiff::encoder::colortype::Gray8>(SIZE, SIZE)
            .map_err(|e| e.to_string())?;
        let receipt = format!("{CROP_RECEIPT_PREFIX}{}", tile.source_sha256);
        image
            .encoder()
            .write_tag(tiff::tags::Tag::ImageDescription, receipt.as_str())
            .map_err(|e| e.to_string())?;
        image.rows_per_strip(128).map_err(|e| e.to_string())?;
        let mut offset = 0usize;
        while image.next_strip_sample_count() > 0 {
            if context.check().is_err()
                || !crate::engine::download_tracker::checkpoint_cancellable(ticket, &|| {
                    context.check().is_err()
                })
            {
                return Err("Canada land-cover download canceled".into());
            }
            let count = image.next_strip_sample_count() as usize;
            image
                .write_strip(&tile.original[offset..offset + count])
                .map_err(|e| e.to_string())?;
            offset += count;
        }
        image.finish().map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        if context.check().is_err()
            || !crate::engine::download_tracker::checkpoint_cancellable(ticket, &|| {
                context.check().is_err()
            })
        {
            return Err("Canada land-cover download canceled".into());
        }
        let _guard = crate::engine::disk_cache::mutation_guard(path);
        if path.exists() {
            // Another manager may have published the same deterministic crop
            // while we were reading. Keep a valid winner and discard ours.
            if load(path, lat, lon).is_some() {
                std::fs::remove_file(&tmp).map_err(|e| e.to_string())?;
                return Ok(());
            }
            std::fs::remove_file(path).map_err(|e| e.to_string())?;
            crate::engine::disk_cache::note_file_removed(path);
        }
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        crate::engine::disk_cache::note_file_written(
            path,
            std::fs::metadata(path).map_or(0, |m| m.len()),
        );
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result?;
    load(path, lat, lon)
        .ok_or_else(|| "published Canada land-cover crop could not be validated".into())
}

impl LandCoverManager {
    pub(super) fn loaded_canada(&self, lat: f64, lon: f64) -> Option<Arc<self::AutomaticTile>> {
        self.synchronize_automatic_crops();
        if !self::valid_point(lat, lon) {
            return None;
        }
        let id = self::id(lat.floor() as i32, lon.floor() as i32);
        self.automatic_tiles.write().ok()?.get(&id).cloned()
    }

    /// Load a previously prepared automatic crop without network access.
    pub(super) fn load_canada(&self, lat: f64, lon: f64) -> Option<Arc<self::AutomaticTile>> {
        if !self::valid_point(lat, lon) {
            return None;
        }
        let cell = (lat.floor() as i32, lon.floor() as i32);
        self.load_automatic_crop(self::id(cell.0, cell.1), cell, self::load, true)
    }

    /// Fetch one spatially bounded crop on a worker, sharing in-flight requests.
    pub(super) fn fetch_canada_cancellable(
        &self,
        lat: f64,
        lon: f64,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Option<Arc<self::AutomaticTile>> {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return None;
        }
        if let Some(tile) = self.load_canada(lat, lon) {
            return Some(tile);
        }
        if !self::valid_point(lat, lon) || crate::engine::terrain::is_main_thread() {
            return None;
        }
        let (lat, lon) = (lat.floor() as i32, lon.floor() as i32);
        let id = self::id(lat, lon);
        let (cell_lat, cell_lon) = self::cell_point(lat, lon)?;
        loop {
            if let Some(tile) = self.load_canada(cell_lat, cell_lon) {
                return Some(tile);
            }
            if self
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
            let ticket = crate::engine::download_tracker::begin_download_cancellable(&|| {
                cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
            })?;
            let path = self.cache_dir.join(format!("{id}.tif"));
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
                "30m (Canada 2020)".into(),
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
                Err(error) => {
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
    fn crop_rejects_pixels_that_disagree_with_receipt() {
        use sha2::{Digest, Sha256};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("crop.tif");
        let expected = vec![18u8; SIZE as usize * SIZE as usize];
        let mut altered = expected.clone();
        altered[12345] = 17;
        let mut file = File::create(&path).unwrap();
        let mut encoder = tiff::encoder::TiffEncoder::new(&mut file).unwrap();
        let mut image = encoder
            .new_image::<tiff::encoder::colortype::Gray8>(SIZE, SIZE)
            .unwrap();
        let receipt = format!(
            "ridgecast-canada-2020-sha256:{:x}",
            Sha256::digest(&expected)
        );
        image
            .encoder()
            .write_tag(tiff::tags::Tag::ImageDescription, receipt.as_str())
            .unwrap();
        image.write_data(&altered).unwrap();
        drop(file);
        assert!(load(&path, 83, -75).is_none());
    }
    #[test]
    fn official_classes_and_boundary_are_explicit() {
        assert_eq!(crosswalk(1), Some(LandCoverClass::EvergreenForest));
        assert_eq!(crosswalk(5), Some(LandCoverClass::DeciduousForest));
        assert_eq!(
            crosswalk(17),
            Some(LandCoverClass::DevelopedMediumIntensity)
        );
        assert_eq!(crosswalk(18), Some(LandCoverClass::OpenWater));
        assert_eq!(crosswalk(19), Some(LandCoverClass::PerennialIceSnow));
        assert_eq!(crosswalk(0), None);
        assert_eq!(crosswalk(3), None);
        assert!(!valid_point(82.749, -75.0));
        assert!(valid_point(82.75, -75.0));
        assert!(cell_point(82, -75).is_some());
        assert!(cell_point(84, -75).is_some());
        assert!(cell_point(85, -75).is_none());
        assert!(cell_point(83, -178).is_some());
        assert!(cell_point(83, -10).is_some());
        assert!(cell_point(83, -179).is_none());
        assert!(cell_point(83, -9).is_none());
    }

    #[test]
    #[ignore = "reads small bounded ranges from official Canada COG"]
    fn live_projected_sample_reads_original_classes() {
        use crate::engine::lidar::remote::{
            AssetSpec, ReadContext, RemoteDataClass, io::HttpRangeReader,
        };
        let root = tempfile::tempdir().unwrap();
        let context = ReadContext {
            resolution_m: None,
            cancel: Arc::new(AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: RasterBounds {
                west: -76.0,
                east: -75.0,
                south: 82.0,
                north: 83.0,
            },
        };
        let asset = AssetSpec::new(URL)
            .with_data_class(RemoteDataClass::LandCover)
            .with_cache_root(root.path().to_path_buf());
        let mut reader = HttpRangeReader::open(&asset, &context).unwrap();
        reader.enable_raster_header_readahead();
        let transform = crate::engine::lidar::remote::crs::Transform::new(3979).unwrap();
        let values = crate::engine::cog::read_projected_u8(
            reader,
            [32, 32],
            |x, y| {
                let (east, north) = transform
                    .to_source(
                        -76.0 + (x as f64 + 0.5) / 32.0,
                        83.0 - (y as f64 + 0.5) / 128.0,
                    )
                    .ok()?;
                let sx = ((east + 2_600_010.0) / 30.0).floor();
                let sy = ((3_914_940.0 - north) / 30.0).floor();
                ((0.0..190_001.0).contains(&sx) && (0.0..160_001.0).contains(&sy))
                    .then_some((sx as u32, sy as u32))
            },
            &|| false,
        )
        .unwrap();
        assert!(
            values.iter().any(|value| crosswalk(*value).is_some()),
            "no Canadian classes in test crop"
        );
        assert!(
            values
                .iter()
                .all(|value| *value == 0 || crosswalk(*value).is_some())
        );
        // Official WMS GetFeatureInfo for this exact pixel reports class 16.
        assert_eq!(values[16 * 32 + 16], 16);
    }

    #[test]
    #[ignore = "downloads a full Arctic crop from the official Canada COG"]
    fn live_full_crop_download_and_disk_restore() {
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(super::super::LandCoverManager::new(Some(
            root.path().to_path_buf(),
        )));
        let worker = manager.clone();
        std::thread::spawn(move || {
            let tile = worker
                .fetch_canada_cancellable(82.875, -75.5, None)
                .expect("Canada crop");
            assert!(tile.original.iter().any(|v| crosswalk(*v).is_some()));
        })
        .join()
        .unwrap();
        let fresh = Arc::new(super::super::LandCoverManager::new(Some(
            root.path().to_path_buf(),
        )));
        std::thread::spawn(move || {
            let tile = fresh
                .load_canada(82.875, -75.5)
                .expect("cached Canada crop");
            assert!(tile.original.iter().any(|v| crosswalk(*v).is_some()));
        })
        .join()
        .unwrap();
    }
}
