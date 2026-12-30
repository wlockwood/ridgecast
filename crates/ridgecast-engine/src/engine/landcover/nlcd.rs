use super::{LandCoverManager, LandCoverProvider, LandCoverTile, NLCD_TEMP_SEQUENCE};
use crate::engine::download_tracker::{self, DownloadTicket};
use crate::engine::source_health::{Outcome, Source, http_outcome};
use crate::engine::terrain::RasterBounds;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const NLCD_RETRY_BACKOFF: Duration = Duration::from_millis(500);
// Allow the first ordinary endpoint cooldown to expire before falling back.
const NLCD_RETRY_WAIT_BUDGET: Duration = Duration::from_secs(16);

fn wait_for_nlcd_retry(
    ticket: DownloadTicket,
    delay: Duration,
    canceled: &dyn Fn() -> bool,
) -> bool {
    let resume_at = Instant::now() + delay;
    loop {
        if !download_tracker::checkpoint_cancellable(ticket, canceled) {
            return false;
        }
        let remaining = resume_at.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NlcdSource {
    Conus2021,
    Alaska2016,
    Hawaii2001,
}

pub(super) fn nlcd_reservation_size(
    source: NlcdSource,
    content_length: Option<usize>,
) -> Option<usize> {
    let limit = if source == NlcdSource::Conus2021 {
        256 * 1024 * 1024
    } else {
        32 * 1024 * 1024
    };
    let size = content_length.unwrap_or(limit);
    (size > 0 && size <= limit).then_some(size)
}

impl NlcdSource {
    pub(super) fn for_point(lat: f64, lon: f64) -> Option<Self> {
        if !lat.is_finite() || !lon.is_finite() {
            return None;
        }
        let lat = lat.floor() as i32;
        let lon = lon.floor() as i32;
        if (24..50).contains(&lat) && (-125..-66).contains(&lon) {
            Some(Self::Conus2021)
        } else if (51..73).contains(&lat)
            && ((-180..-129).contains(&lon) || (172..180).contains(&lon))
        {
            Some(Self::Alaska2016)
        } else if (18..23).contains(&lat) && (-161..-154).contains(&lon) {
            Some(Self::Hawaii2001)
        } else {
            None
        }
    }

    pub(super) fn cache_prefix(self) -> &'static str {
        match self {
            Self::Conus2021 => "nlcd",
            Self::Alaska2016 => "nlcd2016ak",
            Self::Hawaii2001 => "nlcd2001hi",
        }
    }

    pub(super) fn provider(self) -> LandCoverProvider {
        match self {
            Self::Conus2021 => LandCoverProvider::Nlcd2021,
            Self::Alaska2016 => LandCoverProvider::Nlcd2016Alaska,
            Self::Hawaii2001 => LandCoverProvider::Nlcd2001Hawaii,
        }
    }

    pub(super) fn url(self, lat: i32, lon: i32) -> String {
        let bbox = format!("{lon},{lat},{},{}", lon + 1, lat + 1);
        match self {
            Self::Conus2021 => format!(
                "https://www.mrlc.gov/geoserver/mrlc_display/wms?service=WMS&version=1.1.1&request=GetMap&layers=mrlc_display:NLCD_2021_Land_Cover_L48&srs=EPSG:4326&bbox={bbox}&width=3600&height=3600&format=image/geotiff"
            ),
            Self::Alaska2016 | Self::Hawaii2001 => {
                let coverage = match self {
                    Self::Alaska2016 => "NLCD_2016_Land_Cover_AK",
                    _ => "NLCD_2001_Land_Cover_HI",
                };
                format!(
                    "https://www.mrlc.gov/geoserver/mrlc_download/wcs?service=WCS&version=1.0.0&request=GetCoverage&coverage=mrlc_download:{coverage}&CRS=EPSG:4326&bbox={bbox}&width=3600&height=3600&format=GeoTIFF"
                )
            }
        }
    }
}

pub(super) fn is_nlcd_tile_id(id: &str) -> bool {
    id.starts_with("nlcd_") || id.starts_with("nlcd2016ak_") || id.starts_with("nlcd2001hi_")
}

/// WCS can expand the requested envelope during reprojection. Capture its
/// actual pixel-area grid and reject missing, rotated or incomplete geometry.
fn regional_nlcd_bounds(
    decoder: &mut tiff::decoder::Decoder<std::io::Cursor<Vec<u8>>>,
    path: &std::path::Path,
    width: u32,
    height: u32,
) -> Option<(RasterBounds, RasterBounds)> {
    let matrix = decoder
        .get_tag_f64_vec(tiff::tags::Tag::ModelTransformationTag)
        .ok()?;
    let keys = decoder
        .get_tag_u16_vec(tiff::tags::Tag::GeoKeyDirectoryTag)
        .ok()?;
    let entries = keys.get(4..)?.as_chunks::<4>().0.iter();
    if !entries.clone().any(|entry| *entry == [2048, 0, 1, 4326])
        || !entries.clone().any(|entry| *entry == [1025, 0, 1, 1])
        || matrix.len() != 16
        || matrix.iter().any(|value| !value.is_finite())
        || matrix[0] <= 0.0
        || matrix[5] >= 0.0
        || [1, 2, 4, 6, 12, 13, 14]
            .iter()
            .any(|&i| matrix[i].abs() > 1e-12)
        || (matrix[15] - 1.0).abs() > 1e-12
    {
        return None;
    }
    let (lat, lon) = LandCoverManager::parse_tile_id(path.file_stem()?.to_str()?)?;
    let requested = RasterBounds {
        west: lon as f64,
        south: lat as f64,
        east: lon as f64 + 1.0,
        north: lat as f64 + 1.0,
    };
    let actual = RasterBounds {
        west: matrix[3],
        north: matrix[7],
        east: matrix[3] + matrix[0] * width as f64,
        south: matrix[7] + matrix[5] * height as f64,
    };
    const EPSILON: f64 = 1e-7;
    if actual.west > requested.west + EPSILON
        || actual.east < requested.east - EPSILON
        || actual.south > requested.south + EPSILON
        || actual.north < requested.north - EPSILON
    {
        return None;
    }
    Some((actual, requested))
}

pub(super) fn regrid_regional_nlcd(
    data: &[u8],
    width: u32,
    height: u32,
    actual: RasterBounds,
    target: RasterBounds,
) -> Option<Vec<u8>> {
    let (width, height) = (width as usize, height as usize);
    if data.len() != width.checked_mul(height)? || width == 0 || height == 0 {
        return None;
    }
    let mut output = vec![0u8; data.len()];
    let source_width = actual.east - actual.west;
    let source_height = actual.north - actual.south;
    if !source_width.is_finite()
        || !source_height.is_finite()
        || source_width <= 0.0
        || source_height <= 0.0
    {
        return None;
    }
    for y in 0..height {
        if !crate::engine::download_tracker::current_task_active() {
            return None;
        }
        let latitude =
            target.north - (y as f64 + 0.5) * (target.north - target.south) / height as f64;
        let sy = (((actual.north - latitude) / source_height) * height as f64).floor() as isize;
        if sy < 0 || sy >= height as isize {
            return None;
        }
        for x in 0..width {
            let longitude =
                target.west + (x as f64 + 0.5) * (target.east - target.west) / width as f64;
            let sx = (((longitude - actual.west) / source_width) * width as f64).floor() as isize;
            if sx < 0 || sx >= width as isize {
                return None;
            }
            output[y * width + x] = data[sy as usize * width + sx as usize];
        }
    }
    Some(output)
}

/// Reference RGB for each NLCD legend entry, paired with the class value we
/// store for it.
///
/// The MRLC WMS endpoint does not serve raw class codes: GeoServer renders the
/// layer into a palette image whose indices are a *compacted* 1..21 sequence,
/// so a pixel holding 10 means "Evergreen Forest" (NLCD 42), not "unknown".
/// Decoded pixels are matched back through the file's ColorMap against this
/// table to recover the real class value. A genuine NLCD raster, whose palette
/// index already equals the class code, matches to itself and is unaffected.
pub(super) const NLCD_LEGEND_COLORS: &[([u8; 3], u8)] = &[
    ([70, 107, 159], 11),
    ([209, 222, 248], 12),
    ([222, 197, 197], 21),
    ([217, 146, 130], 22),
    ([235, 0, 0], 23),
    ([171, 0, 0], 24),
    ([179, 172, 159], 31),
    // NLCD 32 (Unconsolidated Shore) has no entry of its own; barren land is
    // the closest match for clutter purposes.
    ([249, 249, 249], 31),
    ([104, 171, 95], 41),
    ([28, 95, 44], 42),
    ([181, 197, 143], 43),
    ([166, 140, 48], 51),
    ([204, 184, 121], 52),
    ([223, 223, 194], 71),
    ([209, 209, 130], 72),
    ([163, 204, 81], 73),
    ([130, 186, 158], 74),
    ([220, 217, 57], 81),
    ([171, 108, 40], 82),
    ([184, 217, 235], 90),
    ([108, 159, 184], 95),
];

/// Squared RGB distance within which a palette entry is accepted as a legend
/// match. GeoServer's rendered colors drift a few units from the published
/// legend, while unrelated colors (white backgrounds, unused slots) sit far
/// outside this radius and correctly resolve to NoData.
const NLCD_COLOR_MATCH_TOLERANCE: i32 = 40 * 40;

/// Number of *distinct* classes a palette must resolve before we trust it. A
/// file with an unrelated colormap would otherwise be remapped to mostly
/// NoData, which is worse than leaving its values alone. Counting distinct
/// classes rather than matched slots keeps a palette that merely grazes a few
/// near-gray legend colors from qualifying.
const MIN_RECOVERED_PALETTE_CLASSES: usize = 8;

/// NLCD class value of the closest legend color within `NLCD_COLOR_MATCH_TOLERANCE`, or `None`.
fn nearest_nlcd_class(rgb: [u8; 3]) -> Option<u8> {
    NLCD_LEGEND_COLORS
        .iter()
        .map(|(color, class)| {
            let distance: i32 = (0..3)
                .map(|channel| {
                    let delta = color[channel] as i32 - rgb[channel] as i32;
                    delta * delta
                })
                .sum();
            (distance, *class)
        })
        .filter(|(distance, _)| *distance <= NLCD_COLOR_MATCH_TOLERANCE)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, class)| class)
}

impl LandCoverManager {
    /// Patch a palette-indexed TIFF to grayscale in-memory.
    ///
    /// Rewrites the PhotometricInterpretation tag (262) from 3 (palette) to 1 so a decoder
    /// returns palette indices instead of refusing the file. Errs on malformed headers or when no
    /// such tag exists. Handles classic TIFF and BigTIFF.
    pub fn patch_tiff_palette_to_grayscale(data: Vec<u8>) -> Result<Vec<u8>, &'static str> {
        crate::engine::cog::grayscale_indices(data)
    }

    pub(super) fn load_cached_nlcd_tile(&self, lat: f64, lon: f64) -> Option<Arc<LandCoverTile>> {
        let (id, south, west) = Self::get_nlcd_tile_id(lat, lon);
        if let Some(tile) = self
            .tiles
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
        {
            return Some(tile);
        }
        if crate::engine::terrain::is_main_thread() {
            return None;
        }
        let path = self.cache_dir.join(format!("{id}.tif"));
        if !path.is_file() {
            return None;
        }
        self.active_decodes.fetch_add(1, Ordering::Relaxed);
        let loaded = Self::load_tile_from_disk(&path);
        self.active_decodes.fetch_sub(1, Ordering::Relaxed);
        if let Some(mut tile) = loaded {
            tile.id = id.clone();
            tile.min_lat = south as f64;
            tile.max_lat = south as f64 + 1.0;
            tile.min_lon = west as f64;
            tile.max_lon = west as f64 + 1.0;
            let mut tiles = self.tiles.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = tiles.get(&id).cloned() {
                return Some(existing);
            }
            let tile = Arc::new(tile);
            tiles.put(id, tile.clone());
            self.data_revision.fetch_add(1, Ordering::Release);
            return Some(tile);
        }
        None
    }

    pub(super) fn fetch_nlcd_tile_for_point(
        &self,
        lat: f64,
        lon: f64,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Option<Arc<LandCoverTile>> {
        self.fetch_nlcd_tile(lat, lon, cancel, NlcdSource::url)
    }

    pub(super) fn fetch_nlcd_tile(
        &self,
        lat: f64,
        lon: f64,
        cancel: Option<&Arc<AtomicBool>>,
        request_url: impl FnOnce(NlcdSource, i32, i32) -> String,
    ) -> Option<Arc<LandCoverTile>> {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return None;
        }
        let source = NlcdSource::for_point(lat, lon)?;
        let (tile_id, lat_int, lon_int) = Self::get_nlcd_tile_id(lat, lon);

        // 1. Check if the tile is already loaded
        {
            let tiles = self.tiles.read().unwrap_or_else(|e| e.into_inner());
            if let Some(tile) = tiles.peek(&tile_id) {
                return Some(tile.clone());
            }
        }

        // 2. Check if the tile has previously failed
        {
            if self
                .failed_tiles
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&tile_id)
            {
                return None;
            }
        }

        // 3. Deduplicate in-flight fetches
        let is_main = crate::engine::terrain::is_main_thread();
        loop {
            {
                let tiles = self.tiles.read().unwrap_or_else(|e| e.into_inner());
                if let Some(tile) = tiles.peek(&tile_id) {
                    return Some(tile.clone());
                }
            }

            {
                if self
                    .failed_tiles
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&tile_id)
                {
                    return None;
                }
            }

            let mut in_flight = self
                .in_flight_downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if in_flight.contains(&tile_id) {
                drop(in_flight);
                if is_main
                    || !crate::engine::download_tracker::current_task_active()
                    || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
                {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }

            in_flight.insert(tile_id.clone());
            break;
        }

        self.active_downloads.fetch_add(1, Ordering::Relaxed);

        let tile_id_clone = tile_id.clone();
        let result = (|| -> Option<Arc<LandCoverTile>> {
            let tile_id = tile_id_clone;
            let filename = format!("{}.tif", tile_id);
            let path = self.cache_dir.join(&filename);
            let successful_transfer = if !path.exists() {
                let bounds = RasterBounds {
                    west: lon_int as f64,
                    south: lat_int as f64,
                    east: (lon_int + 1) as f64,
                    north: (lat_int + 1) as f64,
                };
                let canceled = || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
                let download_ticket = download_tracker::begin_download_cancellable(&canceled)?;
                let client = reqwest::blocking::Client::builder()
                    .timeout(std::time::Duration::from_secs(60))
                    .build()
                    .ok()?;

                // WCS returns original NLCD codes for Alaska and Hawaii;
                // keep the established L48 WMS palette route unchanged.
                let url = request_url(source, lat_int, lon_int);
                let endpoint = Source::new("NLCD", &url).with_bounds(bounds);
                let mut retried_transfer = false;
                let mut wait_budget = NLCD_RETRY_WAIT_BUDGET;
                let mut delay = Duration::ZERO;
                loop {
                    let Some(remaining_budget) = wait_budget.checked_sub(delay) else {
                        self.failed_tiles
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .defer(tile_id, delay);
                        return None;
                    };
                    wait_budget = remaining_budget;
                    if !wait_for_nlcd_retry(download_ticket, delay, &canceled) {
                        return None;
                    }
                    if path.exists() {
                        break None;
                    }
                    let attempt = match endpoint.admit() {
                        Ok(attempt) => attempt,
                        Err(wait) => {
                            delay = wait;
                            continue;
                        }
                    };
                    let mut retry_transfer = |outcome: Outcome| {
                        if retried_transfer || !outcome.is_transient() {
                            return false;
                        }
                        retried_transfer = true;
                        delay = NLCD_RETRY_BACKOFF.max(endpoint.remaining());
                        download_tracker::unregister_download(&tile_id);
                        true
                    };
                    eprintln!(
                        "[LandCover] Fetching 1x1 degree NLCD tile {} from MRLC...",
                        tile_id
                    );

                    self.download_attempts.fetch_add(1, Ordering::Relaxed);

                    crate::engine::download_tracker::register_download(
                        tile_id.clone(),
                        "LandCover".to_string(),
                        bounds,
                        "30m".to_string(),
                        None,
                        Some(url.clone()),
                    );

                    let resp_result = client.get(&url).send();
                    let resp = match resp_result {
                        Ok(r) => r,
                        Err(e) => {
                            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
                                || !crate::engine::download_tracker::current_task_active()
                            {
                                attempt.finish(Outcome::Canceled);
                                crate::engine::download_tracker::unregister_download(&tile_id);
                                return None;
                            }
                            attempt.finish(Outcome::Transport);
                            eprintln!("[LandCover] MRLC request failed: {:?}", e);
                            if retry_transfer(Outcome::Transport) {
                                continue;
                            }
                            crate::engine::download_tracker::mark_download_failed_with_detail(
                                &tile_id,
                                e.to_string(),
                            );
                            self.failed_tiles
                                .write()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(tile_id.clone());
                            return None;
                        }
                    };

                    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
                        || !crate::engine::download_tracker::checkpoint_cancellable(
                            download_ticket,
                            &|| cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)),
                        )
                    {
                        attempt.finish(Outcome::Canceled);
                        crate::engine::download_tracker::unregister_download(&tile_id);
                        return None;
                    }

                    if !resp.status().is_success() {
                        let outcome = http_outcome(resp.status(), resp.headers());
                        attempt.finish(outcome);
                        eprintln!("[LandCover] MRLC returned {}.", resp.status());
                        if retry_transfer(outcome) {
                            continue;
                        }
                        crate::engine::download_tracker::mark_download_failed_with_detail(
                            &tile_id,
                            format!("NLCD provider returned HTTP {}.", resp.status()),
                        );
                        self.failed_tiles
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(tile_id.clone());
                        return None;
                    }

                    let total_size = resp.content_length().map(|len| len as usize);
                    let Some(max_download_bytes) = nlcd_reservation_size(source, total_size) else {
                        attempt.finish(Outcome::InvalidData);
                        crate::engine::download_tracker::mark_download_failed_with_detail(
                            &tile_id,
                            "NLCD response has an invalid or excessive content length.",
                        );
                        return None;
                    };
                    // Hold one admission reservation until the final file is published.
                    // Unknown lengths reserve the source's entire bounded response limit.
                    let _reservation = match crate::engine::disk_cache::reserve_storage(
                        crate::engine::disk_cache::CacheCategory::LandCover,
                        &path,
                        max_download_bytes as u64,
                        || {
                            crate::engine::download_tracker::checkpoint_cancellable(
                                download_ticket,
                                &|| cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)),
                            )
                        },
                    ) {
                        Ok(reservation) => reservation,
                        Err(crate::engine::disk_cache::StorageAdmissionError::Canceled) => {
                            attempt.finish(Outcome::Canceled);
                            crate::engine::download_tracker::unregister_download(&tile_id);
                            return None;
                        }
                        Err(error) => {
                            attempt.finish(Outcome::LocalError);
                            crate::engine::download_tracker::mark_download_failed_with_detail(
                                &tile_id,
                                format!("NLCD cache capacity: {error:?}"),
                            );
                            return None;
                        }
                    };
                    if let Some(total) = total_size {
                        crate::engine::download_tracker::update_download_total_bytes(
                            &tile_id, total,
                        );
                    }

                    let size_mb = total_size.unwrap_or(0) as f64 / 1024.0 / 1024.0;
                    eprintln!(
                        "[LandCover] Downloading {} ({:.2} MB) to {:?}",
                        filename, size_mb, path
                    );

                    let mut bytes = Vec::new();
                    let mut buffer = vec![0u8; 64 * 1024];
                    let mut downloaded = 0;
                    let mut failure = None;
                    let mut resp = resp;
                    // Rate-limits the pause/cancel check and the progress publish;
                    // doing either per chunk starves the UI thread on the tracker
                    // locks for as long as the transfer runs.
                    let mut reporter = crate::engine::download_tracker::ProgressReporter::new(
                        download_ticket,
                        tile_id.clone(),
                    );
                    loop {
                        use std::io::Read;
                        match resp.read(&mut buffer) {
                            Ok(0) => break,
                            Ok(n) => {
                                bytes.extend_from_slice(&buffer[..n]);
                                downloaded += n;
                                if downloaded > max_download_bytes {
                                    eprintln!(
                                        "[LandCover] NLCD response exceeded its bounded download size"
                                    );
                                    failure = Some((
                                        Outcome::InvalidData,
                                        format!(
                                            "The NLCD response exceeded its admitted limit of {max_download_bytes} bytes."
                                        ),
                                    ));
                                    break;
                                }
                                if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
                                    || !reporter.tick_cancellable(downloaded, &|| {
                                        cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
                                    })
                                {
                                    attempt.finish(Outcome::Canceled);
                                    crate::engine::download_tracker::unregister_download(&tile_id);
                                    return None;
                                }
                            }
                            Err(e) => {
                                eprintln!("[LandCover] Error reading response: {:?}", e);
                                failure = Some((Outcome::Transport, e.to_string()));
                                break;
                            }
                        }
                    }
                    reporter.finish(downloaded);

                    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
                        || !crate::engine::download_tracker::current_task_active()
                    {
                        attempt.finish(Outcome::Canceled);
                        crate::engine::download_tracker::unregister_download(&tile_id);
                        return None;
                    }

                    if let Some((outcome, error)) = failure {
                        attempt.finish(outcome);
                        if retry_transfer(outcome) {
                            continue;
                        }
                        crate::engine::download_tracker::mark_download_failed_with_detail(
                            &tile_id, error,
                        );
                        self.failed_tiles
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(tile_id.clone());
                        return None;
                    }

                    if let Ok(patched) = Self::patch_tiff_palette_to_grayscale(bytes.clone()) {
                        bytes = patched;
                    }
                    let temporary = path.with_extension(format!(
                        "nlcd-{}-{}.tmp",
                        std::process::id(),
                        NLCD_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
                    ));
                    if let Err(error) = std::fs::write(&temporary, &bytes) {
                        attempt.finish(Outcome::LocalError);
                        let _ = std::fs::remove_file(&temporary);
                        crate::engine::download_tracker::mark_download_failed_with_detail(
                            &tile_id,
                            format!("Could not write the NLCD cache file. {error}"),
                        );
                        self.failed_tiles
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(tile_id.clone());
                        return None;
                    }
                    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
                        || !crate::engine::download_tracker::checkpoint_cancellable(
                            download_ticket,
                            &|| cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)),
                        )
                    {
                        attempt.finish(Outcome::Canceled);
                        let _ = std::fs::remove_file(&temporary);
                        crate::engine::download_tracker::unregister_download(&tile_id);
                        return None;
                    }
                    let _mutation = crate::engine::disk_cache::mutation_guard(&path);
                    if std::fs::remove_file(&path).is_ok() {
                        crate::engine::disk_cache::note_file_removed(&path);
                    }
                    if let Err(error) = std::fs::rename(&temporary, &path) {
                        attempt.finish(Outcome::LocalError);
                        let _ = std::fs::remove_file(&temporary);
                        crate::engine::download_tracker::mark_download_failed_with_detail(
                            &tile_id,
                            format!("Could not publish the NLCD cache file. {error}"),
                        );
                        self.failed_tiles
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(tile_id.clone());
                        return None;
                    }
                    crate::engine::download_tracker::unregister_download(&tile_id);
                    crate::engine::disk_cache::note_file_written(&path, bytes.len() as u64);
                    eprintln!("[LandCover] Downloaded, patched, and cached {}.", tile_id);
                    break Some(attempt);
                }
            } else {
                None
            };

            let load_result = Self::load_tile_from_disk(&path);
            if let Some(attempt) = successful_transfer {
                attempt.finish(if load_result.is_some() {
                    Outcome::Success
                } else {
                    Outcome::InvalidData
                });
            }
            let Some(mut tile) = load_result else {
                if crate::engine::download_tracker::current_task_active() {
                    let _mutation = crate::engine::disk_cache::mutation_guard(&path);
                    if Self::load_tile_from_disk(&path).is_none() {
                        if std::fs::remove_file(&path).is_ok() {
                            crate::engine::disk_cache::note_file_removed(&path);
                        }
                        self.failed_tiles
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(tile_id.clone());
                    }
                }
                return None;
            };
            tile.id = tile_id;
            tile.min_lat = lat_int as f64;
            tile.max_lat = (lat_int + 1) as f64;
            tile.min_lon = lon_int as f64;
            tile.max_lon = (lon_int + 1) as f64;

            Some(Arc::new(tile))
        })();

        self.active_downloads.fetch_sub(1, Ordering::Relaxed);
        self.in_flight_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&tile_id);

        if let Some(ref tile) = result {
            let mut tiles_mut = self.tiles.write().unwrap_or_else(|e| e.into_inner());
            if !tiles_mut.contains(&tile.id) {
                tiles_mut.put(tile.id.clone(), tile.clone());
                self.data_revision.fetch_add(1, Ordering::Release);
            }
        }

        result
    }

    /// Builds a 256-entry palette-index -> NLCD-class table from a TIFF
    /// ColorMap tag, or `None` if the palette does not look like an NLCD
    /// legend.
    ///
    /// The tag stores every red sample, then every green, then every blue,
    /// nominally scaled to the full u16 range.
    pub(super) fn palette_index_lut(color_map: &[u16]) -> Option<[u8; 256]> {
        let entries = color_map.len() / 3;
        if !(2..=256).contains(&entries) || !color_map.len().is_multiple_of(3) {
            return None;
        }

        // Some writers leave 8-bit palettes unscaled; only shift when the tag
        // actually uses the wide range.
        let scaled_to_u16 = color_map.iter().any(|&sample| sample > 255);
        let channel = |sample: u16| -> u8 {
            if scaled_to_u16 {
                (sample >> 8) as u8
            } else {
                sample as u8
            }
        };

        let (reds, rest) = color_map.split_at(entries);
        let (greens, blues) = rest.split_at(entries);

        let mut lut = [0u8; 256];
        let mut recovered = std::collections::HashSet::new();
        // Index 0 is the nodata/background slot in every NLCD product, and its
        // white fill sits close enough to the shore color to mis-match.
        for (index, ((red, green), blue)) in reds.iter().zip(greens).zip(blues).enumerate().skip(1)
        {
            let rgb = [channel(*red), channel(*green), channel(*blue)];
            if let Some(class) = nearest_nlcd_class(rgb) {
                lut[index] = class;
                recovered.insert(class);
            }
        }

        (recovered.len() >= MIN_RECOVERED_PALETTE_CLASSES).then_some(lut)
    }

    /// Loads the *entire* GeoTIFF tile into memory.
    /// Eliminates the need for chunk-level locks and GDAL entirely.
    ///
    /// Bounds are left zero for the caller to fill from the file name. Legacy
    /// palette indices are decoded as grayscale in memory and remapped to NLCD
    /// classes. Returns `None` for oversized, malformed or unsupported files.
    pub(super) fn load_tile_from_disk(path: &PathBuf) -> Option<LandCoverTile> {
        // Keeps the disk budget's LRU ordering aware of tiles that are read
        // again without being re-downloaded.
        crate::engine::disk_cache::touch(path);
        const MAX_LANDCOVER_FILE_BYTES: u64 = 256 * 1024 * 1024;
        if let Ok(meta) = std::fs::metadata(path)
            && meta.len() > MAX_LANDCOVER_FILE_BYTES
        {
            eprintln!(
                "[LandCover] File on disk exceeds maximum permitted size of 256 MB: {:?}",
                path
            );
            return None;
        }
        let mut file_data = match crate::offline_verification::open_source(path).and_then(|file| {
            use std::io::Read;
            let mut bytes = Vec::new();
            file.take(MAX_LANDCOVER_FILE_BYTES + 1)
                .read_to_end(&mut bytes)?;
            Ok(bytes)
        }) {
            Ok(d) if d.len() as u64 > MAX_LANDCOVER_FILE_BYTES => return None,
            Ok(d) => d,
            Err(_) if !crate::engine::download_tracker::current_task_active() => return None,
            Err(e) => {
                eprintln!("File::read failed: {:?}", e);
                return None;
            }
        };

        if let Ok(patched) = Self::patch_tiff_palette_to_grayscale(file_data.clone()) {
            file_data = patched;
        }

        let cursor = std::io::Cursor::new(file_data);
        let mut decoder = tiff::decoder::Decoder::new(cursor).ok()?;
        let mut limits = tiff::decoder::Limits::default();
        limits.decoding_buffer_size = 128 * 1024 * 1024;
        limits.intermediate_buffer_size = 128 * 1024 * 1024;
        decoder = decoder.with_limits(limits);

        let (width, height) = decoder.dimensions().ok()?;
        const MAX_NLCD_DIMENSION: u32 = 8192;
        const MAX_NLCD_SAMPLES: u64 = 3600 * 3600 * 4;
        if width == 0 || height == 0 || width > MAX_NLCD_DIMENSION || height > MAX_NLCD_DIMENSION {
            eprintln!(
                "[LandCover] Implausible TIFF dimensions ({width}x{height}) in {:?}",
                path
            );
            return None;
        }
        if (width as u64) * (height as u64) > MAX_NLCD_SAMPLES {
            eprintln!(
                "[LandCover] Raster exceeds maximum sample limit in {:?}",
                path
            );
            return None;
        }

        // Read before decoding: the palette survives the grayscale patch above
        // and is the only record of what the compacted WMS indices mean.
        let original_class_codes = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("nlcd2016ak_") || name.starts_with("nlcd2001hi_"));
        let regional_bounds = if original_class_codes {
            Some(regional_nlcd_bounds(&mut decoder, path, width, height)?)
        } else {
            None
        };
        let palette_lut = if original_class_codes {
            None
        } else {
            decoder
                .get_tag_u16_vec(tiff::tags::Tag::ColorMap)
                .ok()
                .and_then(|color_map| Self::palette_index_lut(&color_map))
        };

        // Decode the entire raster array in one shot
        let mut image_data = match decoder.read_image().ok()? {
            tiff::decoder::DecodingResult::U8(v) => v,
            tiff::decoder::DecodingResult::U16(v) => v.into_iter().map(|x| x as u8).collect(),
            _ => {
                eprintln!("[LandCover] Unsupported TIFF format (Expected U8 or U16)");
                return None;
            }
        };

        match palette_lut {
            Some(lut) => {
                for pixel in image_data.iter_mut() {
                    *pixel = lut[*pixel as usize];
                }
            }
            None if !original_class_codes => eprintln!(
                "[LandCover] {:?} has no recognizable NLCD palette; using raw pixel values.",
                path
            ),
            None => {}
        }

        if let Some((actual, target)) = regional_bounds {
            image_data = regrid_regional_nlcd(&image_data, width, height, actual, target)?;
        }

        Some(LandCoverTile {
            id: String::new(),
            min_lon: 0.0, // Values injected by caller
            min_lat: 0.0,
            max_lon: 0.0,
            max_lat: 0.0,
            width,
            height,
            data: image_data,
        })
    }
}

#[test]
fn international_source_offline_nlcd() {
    let tmp = tempfile::tempdir().unwrap();
    let cover = LandCoverManager::new(Some(tmp.path().into()));
    crate::engine::download_tracker::with_cached_downloads_only(|| {
        assert!(
            cover
                .fetch_nlcd_tile_for_point(47.5, -122.5, None)
                .is_none()
        );
    });
    assert_eq!(cover.download_attempts.load(Ordering::Relaxed), 0);
}
