//! Download bounded 1-degree categorical crops from ESA WorldCover 2021 v200.
use super::{LandCoverManager, remove_invalid_automatic_crop};
use super::{LandCoverTile, worldcover_crosswalk};
use crate::engine::terrain::RasterBounds;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// One arc-second samples, chosen by nearest neighbour from the 10 m source.
/// This bounds resident memory to the same spatial resolution as NLCD.
pub(super) const SIZE: u32 = 3600;
const SOURCE_SIZE: u32 = 36_000;
const CROP_RECEIPT_PREFIX: &str = "ridgecast-worldcover-2021-sha256:";
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(super) struct AutomaticTile {
    pub tile: Arc<LandCoverTile>,
    pub original: Vec<u8>,
    pub source_sha256: String,
    pub cache_revision: u64,
    pub file_stamp: Option<(u64, std::time::SystemTime)>,
}

impl AutomaticTile {
    pub(super) fn original_at(&self, lat: f64, lon: f64) -> Option<u8> {
        if lon < self.tile.min_lon
            || lon >= self.tile.max_lon
            || lat < self.tile.min_lat
            || lat >= self.tile.max_lat
        {
            return None;
        }
        let col = ((lon - self.tile.min_lon) * SIZE as f64).floor() as usize;
        let row =
            (((self.tile.max_lat - lat) * SIZE as f64).floor() as usize).min(SIZE as usize - 1);
        self.original.get(row * SIZE as usize + col).copied()
    }
}

pub(super) fn id(lat: i32, lon: i32) -> String {
    let lat_prefix = if lat < 0 { 's' } else { 'n' };
    let lon_prefix = if lon < 0 { 'w' } else { 'e' };
    format!(
        "worldcover_{lat_prefix}{:02}_{lon_prefix}{:03}",
        lat.abs(),
        lon.abs()
    )
}

pub(super) fn source(lat: i32, lon: i32) -> (String, [f64; 4], [u32; 4]) {
    let south = lat.div_euclid(3) * 3;
    let west = lon.div_euclid(3) * 3;
    let lat_prefix = if south < 0 { 'S' } else { 'N' };
    let lon_prefix = if west < 0 { 'W' } else { 'E' };
    let name = format!(
        "ESA_WorldCover_10m_2021_v200_{lat_prefix}{:02}{lon_prefix}{:03}_Map.tif",
        south.abs(),
        west.abs()
    );
    let url = format!("https://esa-worldcover.s3.eu-central-1.amazonaws.com/v200/2021/map/{name}");
    let left = (lon - west) as u32 * 12_000;
    let top = (south + 2 - lat) as u32 * 12_000;
    (
        url,
        [
            west as f64,
            south as f64,
            (west + 3) as f64,
            (south + 3) as f64,
        ],
        [left, top, left + 12_000, top + 12_000],
    )
}

pub(super) fn valid_point(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-60.0..82.75).contains(&lat)
        && (-180.0..180.0).contains(&lon)
}

fn from_raw(lat: i32, lon: i32, original: Vec<u8>) -> Option<AutomaticTile> {
    use sha2::{Digest, Sha256};
    if original.len() != SIZE as usize * SIZE as usize {
        return None;
    }
    let data = original
        .iter()
        .enumerate()
        .map(|(i, value)| {
            if lat == 82 && i / (SIZE as usize) < SIZE as usize / 4 {
                0
            } else {
                worldcover_crosswalk(*value).map_or(0, |class| class as u8)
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

#[cfg(any(test, feature = "test-support"))]
pub fn write_test_crop(file: &mut File, raw: &[u8]) {
    use sha2::{Digest, Sha256};
    let mut encoder = tiff::encoder::TiffEncoder::new(file).unwrap();
    let mut image = encoder
        .new_image::<tiff::encoder::colortype::Gray8>(SIZE, SIZE)
        .unwrap();
    let receipt = format!("{CROP_RECEIPT_PREFIX}{:x}", Sha256::digest(raw));
    image
        .encoder()
        .write_tag(tiff::tags::Tag::ImageDescription, receipt.as_str())
        .unwrap();
    image.write_data(raw).unwrap();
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
    let (url, bounds, pixels) = source(lat, lon);
    let context = ReadContext {
        resolution_m: Some(10.0),
        cancel: cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false))),
        generation: crate::engine::download_tracker::current_download_generation(),
        bounds: RasterBounds {
            west: lon as f64,
            south: lat as f64,
            east: lon as f64 + 1.0,
            north: lat as f64 + 1.0,
        },
    };
    let source = AssetSpec::new(url)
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
    let raw = crate::engine::cog::read_u8_window(
        reader,
        crate::engine::cog::U8Window {
            bounds,
            source_size: [SOURCE_SIZE, SOURCE_SIZE],
            pixels,
            output: [SIZE, SIZE],
        },
        &|| {
            context.check().is_err()
                || !crate::engine::download_tracker::checkpoint_cancellable(ticket, &|| {
                    context.check().is_err()
                })
        },
    )
    .map_err(|e| format!("WorldCover crop: {e}"))?;
    if context.check().is_err()
        || !crate::engine::download_tracker::checkpoint_cancellable(ticket, &|| {
            context.check().is_err()
        })
    {
        return Err("WorldCover download canceled".into());
    }
    let tile = from_raw(lat, lon, raw).ok_or("invalid WorldCover crop")?;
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
    .map_err(|error| format!("WorldCover cache capacity: {error:?}"))?;
    // Publish only a fully encoded and closed TIFF. The name is recognized by
    // the land-cover inventory, so a newly downloaded crop invalidates RF caches.
    let tmp = path.with_extension(format!(
        "worldcover-{}-{}.tmp",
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
                return Err("WorldCover download canceled".into());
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
            return Err("WorldCover download canceled".into());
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
    load(path, lat, lon).ok_or_else(|| "published WorldCover crop could not be validated".into())
}

impl LandCoverManager {
    pub(super) fn loaded_automatic(&self, lat: f64, lon: f64) -> Option<Arc<self::AutomaticTile>> {
        self.synchronize_automatic_crops();
        if !self::valid_point(lat, lon) {
            return None;
        }
        let id = self::id(lat.floor() as i32, lon.floor() as i32);
        self.automatic_tiles.write().ok()?.get(&id).cloned()
    }

    /// Load a previously prepared automatic crop without network access.
    pub(super) fn load_automatic(&self, lat: f64, lon: f64) -> Option<Arc<self::AutomaticTile>> {
        if !self::valid_point(lat, lon) {
            return None;
        }
        let cell = (lat.floor() as i32, lon.floor() as i32);
        self.load_automatic_crop(self::id(cell.0, cell.1), cell, self::load, true)
    }

    /// Fetch one spatially bounded crop on a worker, sharing in-flight requests.
    pub(super) fn fetch_automatic_cancellable(
        &self,
        lat: f64,
        lon: f64,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Option<Arc<self::AutomaticTile>> {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return None;
        }
        if let Some(tile) = self.load_automatic(lat, lon) {
            return Some(tile);
        }
        if !self::valid_point(lat, lon) || crate::engine::terrain::is_main_thread() {
            return None;
        }
        let (lat, lon) = (lat.floor() as i32, lon.floor() as i32);
        let id = self::id(lat, lon);
        loop {
            if let Some(tile) = self.load_automatic(lat as f64 + 0.5, lon as f64 + 0.5) {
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
            let (url, _, _) = self::source(lat, lon);
            crate::engine::download_tracker::register_download(
                id.clone(),
                "LandCover".into(),
                RasterBounds {
                    west: lon as f64,
                    south: lat as f64,
                    east: lon as f64 + 1.0,
                    north: lat as f64 + 1.0,
                },
                "30m (WorldCover)".into(),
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
    fn moss_and_lichen_crops_use_moss_settings_instead_of_grassland() {
        use crate::engine::landcover::{LandCoverClass, LandCoverConfig};
        let crop = from_raw(35, 139, vec![100; SIZE as usize * SIZE as usize]).unwrap();
        let code = crop.tile.get_pixel(35.5, 139.5);
        assert_eq!(code, LandCoverClass::Moss as u8);
        let mut config = LandCoverConfig::default();
        config
            .clutter_heights
            .insert(LandCoverClass::GrasslandHerbaceous as u8, 3.);
        config
            .clutter_densities
            .insert(LandCoverClass::GrasslandHerbaceous as u8, 30.);
        assert_eq!(config.clutter_height(code), 0.5);
        assert_eq!(config.clutter_density(code), 0.);
    }

    #[test]
    fn crop_rejects_pixels_that_disagree_with_receipt() {
        use sha2::{Digest, Sha256};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("crop.tif");
        let expected = vec![80u8; SIZE as usize * SIZE as usize];
        let mut altered = expected.clone();
        altered[12345] = 10;
        let mut file = File::create(&path).unwrap();
        let mut encoder = tiff::encoder::TiffEncoder::new(&mut file).unwrap();
        let mut image = encoder
            .new_image::<tiff::encoder::colortype::Gray8>(SIZE, SIZE)
            .unwrap();
        let receipt = format!(
            "ridgecast-worldcover-2021-sha256:{:x}",
            Sha256::digest(&expected)
        );
        image
            .encoder()
            .write_tag(tiff::tags::Tag::ImageDescription, receipt.as_str())
            .unwrap();
        image.write_data(&altered).unwrap();
        drop(file);
        assert!(load(&path, 35, 139).is_none());
    }

    #[test]
    fn source_grid_handles_negative_coordinates_and_degree_boundaries() {
        let (url, bounds, window) = source(48, -123);
        assert!(url.ends_with("ESA_WorldCover_10m_2021_v200_N48W123_Map.tif"));
        assert_eq!(bounds, [-123.0, 48.0, -120.0, 51.0]);
        assert_eq!(window, [0, 24_000, 12_000, 36_000]);
        let (url, bounds, window) = source(-1, -1);
        assert!(url.ends_with("ESA_WorldCover_10m_2021_v200_S03W003_Map.tif"));
        assert_eq!(bounds, [-3.0, -3.0, 0.0, 0.0]);
        assert_eq!(window, [24_000, 0, 36_000, 12_000]);
        assert!(valid_point(35.0, 139.0));
        assert!(!valid_point(84.0, 139.0));
    }

    #[test]
    fn cached_crop_restores_original_classes_without_network() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(format!("{}.tif", id(35, 139)));
        let raw = vec![80u8; SIZE as usize * SIZE as usize];
        let mut file = File::create(&path).unwrap();
        super::write_test_crop(&mut file, &raw);
        drop(file);
        let tile = load(&path, 35, 139).unwrap();
        assert_eq!(tile.original_at(35.5, 139.5), Some(80));
        assert_eq!(tile.tile.get_pixel(35.5, 139.5), 11);
        assert_eq!(tile.original_at(35.5, 140.0), None);
    }

    #[test]
    #[ignore = "requires public ESA WorldCover range access"]
    fn live_official_tile_reads_categorical_values() {
        use crate::engine::lidar::remote::{
            AssetSpec, ReadContext, RemoteDataClass, io::HttpRangeReader,
        };
        let (url, bounds, pixels) = source(51, 3);
        let context = ReadContext {
            resolution_m: None,
            cancel: Arc::new(AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: RasterBounds {
                west: 3.0,
                south: 51.0,
                east: 4.0,
                north: 52.0,
            },
        };
        let root = tempfile::tempdir().unwrap();
        let source = AssetSpec::new(url)
            .with_data_class(RemoteDataClass::LandCover)
            .with_cache_root(root.path().to_path_buf());
        let reader = HttpRangeReader::open(&source, &context).unwrap();
        let values = crate::engine::cog::read_u8_window(
            reader,
            crate::engine::cog::U8Window {
                bounds,
                source_size: [SOURCE_SIZE, SOURCE_SIZE],
                pixels,
                output: [4, 4],
            },
            &|| false,
        )
        .unwrap();
        assert_eq!(values.len(), 16);
        assert!(values.iter().any(|v| worldcover_crosswalk(*v).is_some()));
        assert!(
            values
                .iter()
                .all(|v| *v == 0 || worldcover_crosswalk(*v).is_some())
        );
    }
}
