//! Fresh, bounded source checks. Call only from a background worker.

mod archive;

use crate::engine::geodata_sources::{MirrorEndpoint, PopulationSource, PopulationSourceLayout};
use reqwest::blocking::{Client, Response};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EXTRACT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TERRAIN_BYTES: u64 = 8 * 1024 * 1024;
const RANGE_BYTES: u64 = 64 * 1024;

/// Selects which fixed sample tiles a terrain mirror is tested against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerrainProbeKind {
    Us3dep10m,
    Glo30,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeSource {
    Population(PopulationSource),
    Terrain(MirrorEndpoint, TerrainProbeKind),
    Dynamic3dep,
}

/// One candidate download. `archive_stem` is set for multipart 7z population archives and
/// names the `.tif` expected at the archive root.
struct Sample {
    name: String,
    url: String,
    archive_stem: Option<String>,
}

impl ProbeSource {
    /// Fixed, well-known locations to try in order; the first one that works passes the test.
    /// `Err` means the configured URL template is unusable (not HTTPS, or has unfilled
    /// placeholders), which is reported before any network traffic.
    fn samples(&self) -> Result<Vec<Sample>, String> {
        let mut samples = Vec::new();
        match self {
            Self::Population(source) => {
                for (iso, name) in [
                    ("che", "Switzerland"),
                    ("bel", "Belgium"),
                    ("nld", "Netherlands"),
                    ("dnk", "Denmark"),
                    ("aut", "Austria"),
                ] {
                    let archived = source.layout == PopulationSourceLayout::GitHubRelease
                        && source.multipart_7z;
                    samples.push(Sample {
                        name: name.into(),
                        url: if archived {
                            super::population::build_github_archive_part_url(
                                &source.base_url,
                                iso,
                                1,
                            )
                        } else {
                            super::population::population_source_tiff_url(
                                source,
                                &iso.to_uppercase(),
                                iso,
                            )
                        },
                        archive_stem: archived.then(|| format!("{iso}_ppp_2020_UNadj_constrained")),
                    });
                }
            }
            Self::Terrain(endpoint, kind) => {
                // A disabled source can still be tested before enabling it.
                let mut endpoint = endpoint.clone();
                endpoint.enabled = true;
                let places: &[(i32, i32, &str)] = match kind {
                    TerrainProbeKind::Us3dep10m => &[
                        (47, -123, "Seattle"),
                        (37, -123, "San Francisco"),
                        (40, -75, "Philadelphia"),
                    ],
                    TerrainProbeKind::Glo30 => &[
                        (47, 8, "Switzerland"),
                        (50, 4, "Belgium"),
                        (52, 5, "Netherlands"),
                    ],
                };
                for &(lat, lon, name) in places {
                    // USGS 1-degree tiles are named for their north-west corner (hence lat + 1).
                    // The Copernicus names only occur for positive (eastern) longitudes here.
                    let tile = format!("n{:02}w{:03}", lat + 1, lon.abs());
                    let cog = format!("Copernicus_DSM_COG_10_N{lat:02}_00_E{lon:03}_00_DEM");
                    let cop30 = cog.replace("_COG_", "_");
                    let url = endpoint
                        .render(&[("{tile}", &tile), ("{cog}", &cog), ("{cop30}", &cop30)])
                        .ok_or("Enter an HTTPS endpoint URL before testing")?;
                    samples.push(Sample {
                        name: name.into(),
                        url,
                        archive_stem: None,
                    });
                }
            }
            Self::Dynamic3dep => {
                let (url, _, _) = super::terrain::us3dep::Us3depProvider::usgs_3dep_url(
                    super::terrain::RasterBounds {
                        west: -122.34,
                        south: 47.60,
                        east: -122.338,
                        north: 47.602,
                    },
                    3.0,
                );
                samples.push(Sample {
                    name: "Seattle (3 m export)".into(),
                    url,
                    archive_stem: None,
                });
            }
        }
        for sample in &samples {
            let url = reqwest::Url::parse(&sample.url).map_err(|error| error.to_string())?;
            if url.scheme() != "https"
                || url.host_str().is_none()
                || sample.url.contains(['{', '}'])
            {
                return Err(
                    "Enter a valid HTTPS URL with the required template placeholders".into(),
                );
            }
        }
        Ok(samples)
    }
}

/// `Err` when the caller canceled or the whole-test deadline passed.
fn check_cancel(cancel: &AtomicBool, deadline: Instant) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Canceled".into())
    } else if Instant::now() >= deadline {
        Err("Source test exceeded its 90 second limit".into())
    } else {
        Ok(())
    }
}

/// Like `check_cancel`, and also refuses while the user has downloads paused or is working
/// offline, so a source test cannot bypass that control.
fn check_network(cancel: &AtomicBool, deadline: Instant) -> Result<(), String> {
    check_cancel(cancel, deadline)?;
    if super::download_tracker::control_state()
        != super::download_tracker::DownloadControlState::Running
    {
        Err("Source tests require downloads to be running; turn off Work Offline and resume downloads".into())
    } else {
        Ok(())
    }
}

/// Sample tests stay outside the production delivery counts but respect the
/// same provider deadlines and carry new server-requested waits forward.
fn send_sample(url: &str, request: reqwest::blocking::RequestBuilder) -> Result<Response, String> {
    use super::source_health::{Source, http_outcome};
    let source = Source::new("Source test", url);
    let remaining = source.remaining();
    if !remaining.is_zero() {
        return Err(format!(
            "Download source is cooling down. Retry in {:.0} s",
            remaining.as_secs_f64().ceil()
        ));
    }
    let response = request
        .send()
        .map_err(|error| error.without_url().to_string())?;
    if let Some(delay) = http_outcome(response.status(), response.headers()).retry_after() {
        source.defer(delay);
        if response.url().as_str() != url {
            Source::new("Source test", response.url().as_str()).defer(delay);
        }
    }
    Ok(response)
}

/// Returns the name of the first sample whose `attempt` succeeds. If all fail, the `Err` joins
/// every per-sample error, one per line.
fn try_samples(
    samples: &[Sample],
    cancel: &AtomicBool,
    mut progress: impl FnMut(String),
    mut attempt: impl FnMut(&Sample) -> Result<(), String>,
) -> Result<String, String> {
    let mut errors = Vec::new();
    for sample in samples {
        if cancel.load(Ordering::Relaxed) {
            return Err("Canceled".into());
        }
        progress(format!("Testing {}...", sample.name));
        match attempt(sample) {
            Ok(()) => return Ok(sample.name.clone()),
            Err(error) => errors.push(format!("{}: {error}", sample.name)),
        }
    }
    Err(errors.join("\n"))
}

/// Downloads from this source only, ignoring application caches and failover.
/// Population downloads are capped at 64 MiB total; terrain reads use at most
/// 8 MiB of HTTP ranges. Success includes decoding an actual TIFF pixel block.
/// Blocks on the network for up to 90 seconds total, so call it from a worker thread.
/// `Ok` carries a user-facing success message; `Err` a user-facing reason (or `Canceled`).
pub fn probe_source(
    source: &ProbeSource,
    cancel: &AtomicBool,
    progress: impl FnMut(String),
) -> Result<String, String> {
    check_network(cancel, Instant::now() + Duration::from_secs(90))?;
    let samples = source.samples()?;
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(25))
        .user_agent("ridgecast-source-test/1.0")
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.url().scheme() != "https" {
                attempt.error("Source tests require HTTPS redirects")
            } else if attempt.previous().len() >= 5 {
                attempt.error("Too many redirects")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|error| error.to_string())?;
    let work = tempfile::tempdir().map_err(|error| error.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut remaining = MAX_DOWNLOAD_BYTES;
    let mut terrain_remaining = MAX_TERRAIN_BYTES;
    try_samples(&samples, cancel, progress, |sample| {
        check_network(cancel, deadline)?;
        if matches!(source, ProbeSource::Terrain(..)) {
            let reader = HttpTiffReader::new(
                &client,
                &sample.url,
                cancel,
                deadline,
                &mut terrain_remaining,
            );
            return validate_tiff(reader, false);
        }
        let tiff_path = work.path().join("sample.tif");
        if let Some(stem) = &sample.archive_stem {
            let archive_path = work.path().join("sample.7z");
            let mut archive =
                std::fs::File::create(&archive_path).map_err(|error| error.to_string())?;
            // Volumes are numbered .001, .002, ...; a 404 after the first marks the end.
            for part in 1..=999 {
                check_network(cancel, deadline)?;
                let url = sample.url.trim_end_matches("001").to_string() + &format!("{part:03}");
                let response = send_sample(&url, client.get(&url))?;
                if response.status() == reqwest::StatusCode::NOT_FOUND && part > 1 {
                    break;
                }
                let response = response
                    .error_for_status()
                    .map_err(|error| error.to_string())?;
                copy_response(response, &mut archive, &mut remaining, cancel, deadline)?;
                if part == 999 {
                    return Err("Archive has too many volumes for a source test".into());
                }
            }
            drop(archive);
            let expected = format!("{stem}.tif");
            let mut extracted = MAX_EXTRACT_BYTES;
            let mut found = false;
            archive::open(&archive_path, cancel, deadline)?
                .for_each_entries(|entry, reader| {
                    let failure = |message| {
                        sevenz_rust2::Error::Io(
                            std::io::Error::other(message),
                            "Source test".into(),
                        )
                    };
                    check_cancel(cancel, deadline).map_err(&failure)?;
                    if entry.is_directory() {
                        return Ok(true);
                    }
                    if entry.size() > extracted {
                        return Err(failure(
                            "Archive exceeds the 128 MiB extraction limit".into(),
                        ));
                    }
                    let mut destination: Box<dyn Write> = if entry.name() == expected {
                        found = true;
                        Box::new(
                            std::fs::File::create(&tiff_path)
                                .map_err(|error| failure(error.to_string()))?,
                        )
                    } else {
                        Box::new(std::io::sink())
                    };
                    copy_bounded(reader, &mut destination, &mut extracted, cancel, deadline)
                        .map_err(failure)?;
                    Ok(true)
                })
                .map_err(|error| error.to_string())?;
            if !found {
                return Err(format!("Archive must contain {expected} at its root"));
            }
        } else {
            let mut url = sample.url.clone();
            if matches!(source, ProbeSource::Dynamic3dep) {
                let response = send_sample(&url, client.get(&url))?
                    .error_for_status()
                    .map_err(|error| error.to_string())?;
                let mut json = Vec::new();
                let mut json_remaining = 64 * 1024;
                copy_response(response, &mut json, &mut json_remaining, cancel, deadline)?;
                let metadata: serde_json::Value =
                    serde_json::from_slice(&json).map_err(|error| error.to_string())?;
                let href = metadata
                    .get("href")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| format!("3DEP export failed: {metadata}"))?;
                if !super::terrain::fetcher::href_is_same_origin(&url, href) {
                    return Err("3DEP returned an unexpected download host".into());
                }
                url = href.into();
            }
            check_network(cancel, deadline)?;
            let response = send_sample(&url, client.get(&url))?
                .error_for_status()
                .map_err(|error| error.to_string())?;
            let mut file = std::fs::File::create(&tiff_path).map_err(|error| error.to_string())?;
            copy_response(response, &mut file, &mut remaining, cancel, deadline)?;
        }
        validate_tiff(
            std::fs::File::open(&tiff_path).map_err(|error| error.to_string())?,
            matches!(source, ProbeSource::Population(..)),
        )
    })
    .map(|sample| format!("Success: {sample} downloaded and a raster block decoded"))
}

/// Streams `response` into `destination`, charging the bytes against the shared `remaining`
/// budget. Fails early on an oversized `Content-Length` and on a short body.
fn copy_response(
    response: Response,
    destination: &mut impl Write,
    remaining: &mut u64,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Result<(), String> {
    let expected = response.content_length();
    if expected.is_some_and(|length| length > *remaining) {
        return Err("Download exceeds the source test byte limit".into());
    }
    let before = *remaining;
    copy_bounded(
        &mut NetworkResponse {
            response,
            cancel,
            deadline,
        },
        destination,
        remaining,
        cancel,
        deadline,
    )?;
    if expected.is_some_and(|length| length != before - *remaining) {
        return Err("Incomplete download".into());
    }
    Ok(())
}

/// Network controls gate response reads; local archive/TIFF checks only need
/// their own cancellation token and deadline.
struct NetworkResponse<'a> {
    response: Response,
    cancel: &'a AtomicBool,
    deadline: Instant,
}

impl Read for NetworkResponse<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        check_network(self.cancel, self.deadline).map_err(std::io::Error::other)?;
        self.response.read(buffer)
    }
}

/// Copies until EOF, failing (rather than truncating) once more than `remaining` bytes would
/// be written; checks cancellation and the deadline on every 64 KiB chunk.
fn copy_bounded(
    reader: &mut (impl Read + ?Sized),
    destination: &mut impl Write,
    remaining: &mut u64,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Result<(), String> {
    let mut buffer = [0; 64 * 1024];
    loop {
        check_cancel(cancel, deadline)?;
        let count = reader
            .read(&mut buffer)
            .map_err(|error| error.to_string())?;
        if count == 0 {
            return Ok(());
        }
        if count as u64 > *remaining {
            return Err("Source test byte limit exceeded".into());
        }
        *remaining -= count as u64;
        destination
            .write_all(&buffer[..count])
            .map_err(|error| error.to_string())?;
    }
}

/// Confirms the data is a single-band, geographic (lon/lat) GeoTIFF with sane bounds, and
/// that its first chunk decodes. `population` additionally requires WorldPop's WGS84,
/// 3 arcsecond (1/1200 degree), float32 layout. Decoder buffers are capped at 32 MiB.
fn validate_tiff(reader: impl Read + Seek, population: bool) -> Result<(), String> {
    let mut limits = tiff::decoder::Limits::default();
    limits.decoding_buffer_size = 32 * 1024 * 1024;
    limits.intermediate_buffer_size = 32 * 1024 * 1024;
    let mut decoder = tiff::decoder::Decoder::new(reader)
        .map_err(|error| error.to_string())?
        .with_limits(limits);
    let (width, height) = decoder.dimensions().map_err(|error| error.to_string())?;
    if width == 0 || height == 0 {
        return Err("Raster has empty dimensions".into());
    }
    if !matches!(
        decoder.colortype().map_err(|error| error.to_string())?,
        tiff::ColorType::Gray(_)
    ) {
        return Err("Expected a single-band GeoTIFF raster".into());
    }
    let scale = decoder
        .get_tag_f64_vec(tiff::tags::Tag::ModelPixelScaleTag)
        .map_err(|_| "Missing GeoTIFF pixel scale")?;
    let tie = decoder
        .get_tag_f64_vec(tiff::tags::Tag::ModelTiepointTag)
        .map_err(|_| "Missing GeoTIFF tiepoint")?;
    if scale.len() < 2
        || tie.len() < 6
        || !scale.iter().chain(&tie).all(|x| x.is_finite())
        || scale[0] <= 0.0
        || scale[1] <= 0.0
    {
        return Err("Invalid GeoTIFF georeference".into());
    }
    let keys = decoder
        .get_tag_u16_vec(tiff::tags::Tag::GeoKeyDirectoryTag)
        .map_err(|_| "Missing GeoTIFF coordinate system")?;
    // GeoKey directory: a 4-value header whose last value is the key count, then 4 values per
    // key (id, tag location, count, value). Only inline (location 0, count 1) keys are read.
    if keys.len() < 4 || usize::from(keys[3]) * 4 + 4 != keys.len() {
        return Err("Invalid GeoTIFF coordinate system keys".into());
    }
    let key = |id| {
        keys[4..]
            .as_chunks::<4>()
            .0
            .iter()
            .find(|entry| entry[0] == id && entry[1] == 0 && entry[2] == 1)
            .map(|entry| entry[3])
    };
    // USGS static tiles can use NAD83 geographic coordinates (EPSG:4269).
    // Their longitude/latitude axes work with the terrain reader's bounds.
    let geographic = key(2048);
    if key(1024) != Some(2)
        || !(geographic == Some(4326) || (!population && geographic == Some(4269)))
    {
        return Err(
            "Expected geographic longitude/latitude GeoTIFF coordinates (WorldPop requires WGS84)"
                .into(),
        );
    }
    // Tiepoint is (pixel i, j, k, world x, y, z); back out the raster's north-west corner.
    let west = tie[3] - tie[0] * scale[0];
    let north = tie[4] + tie[1] * scale[1];
    let east = west + f64::from(width) * scale[0];
    let south = north - f64::from(height) * scale[1];
    if ![west, north, east, south].iter().all(|x| x.is_finite())
        || west < -180.001
        || east > 180.001
        || south < -90.001
        || north > 90.001
        || east <= west
        || north <= south
    {
        return Err("GeoTIFF bounds are outside valid longitude/latitude ranges".into());
    }
    if population
        && (scale[0] - 1.0 / 1200.0)
            .abs()
            .max((scale[1] - 1.0 / 1200.0).abs())
            > 1e-6
    {
        return Err("Expected WorldPop ~100 m (3 arcsecond) pixels".into());
    }
    let block = decoder.read_chunk(0).map_err(|error| error.to_string())?;
    if population && !matches!(block, tiff::decoder::DecodingResult::F32(_)) {
        return Err("Expected float32 WorldPop population counts".into());
    }
    Ok(())
}

/// Seekable HTTP ranges let TIFF decode a real block without fetching a 400 MB
/// terrain tile. The cache holds one range; total transferred bytes are capped.
struct HttpTiffReader<'a> {
    client: &'a Client,
    url: &'a str,
    cancel: &'a AtomicBool,
    deadline: Instant,
    remaining: &'a mut u64,
    position: u64,
    length: Option<u64>,
    start: u64,
    data: Vec<u8>,
}

impl<'a> HttpTiffReader<'a> {
    fn new(
        client: &'a Client,
        url: &'a str,
        cancel: &'a AtomicBool,
        deadline: Instant,
        remaining: &'a mut u64,
    ) -> Self {
        Self {
            client,
            url,
            cancel,
            deadline,
            remaining,
            position: 0,
            length: None,
            start: 0,
            data: Vec::new(),
        }
    }

    /// Replaces the cached window with the `RANGE_BYTES` starting at `position`. A 200 reply
    /// is accepted only for position 0 (the server sent the whole file, charged to the budget);
    /// anywhere else it means ranges are unsupported.
    fn fetch(&mut self) -> Result<(), String> {
        check_network(self.cancel, self.deadline)?;
        let end = self.position.saturating_add(RANGE_BYTES - 1);
        let response = send_sample(
            self.url,
            self.client.get(self.url).header(
                reqwest::header::RANGE,
                format!("bytes={}-{}", self.position, end),
            ),
        )?
        .error_for_status()
        .map_err(|error| error.to_string())?;
        if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            let header = response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .ok_or("Missing Content-Range")?;
            let (range, total) = header
                .strip_prefix("bytes ")
                .and_then(|value| value.split_once('/'))
                .ok_or("Invalid Content-Range")?;
            let (start, last) = range.split_once('-').ok_or("Invalid Content-Range")?;
            let start: u64 = start.parse().map_err(|_| "Invalid range start")?;
            let last: u64 = last.parse().map_err(|_| "Invalid range end")?;
            let total: u64 = total.parse().map_err(|_| "Missing range total")?;
            if start != self.position
                || last < start
                || last > end
                || last >= total
                || self.length.is_some_and(|length| length != total)
            {
                return Err("Server returned a mismatched TIFF range".into());
            }
            self.length = Some(total);
            self.start = start;
            self.data.clear();
            copy_response(
                response,
                &mut self.data,
                self.remaining,
                self.cancel,
                self.deadline,
            )?;
            if self.data.len() as u64 != last - start + 1 {
                return Err("Incomplete TIFF range".into());
            }
        } else if self.position == 0 {
            self.data.clear();
            copy_response(
                response,
                &mut self.data,
                self.remaining,
                self.cancel,
                self.deadline,
            )?;
            self.start = 0;
            self.length = Some(self.data.len() as u64);
        } else {
            return Err(
                "This terrain host ignores HTTP ranges; a small source test cannot read this tile"
                    .into(),
            );
        }
        Ok(())
    }
}

impl Read for HttpTiffReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() || self.length.is_some_and(|length| self.position >= length) {
            return Ok(0);
        }
        if self.position < self.start || self.position >= self.start + self.data.len() as u64 {
            self.fetch().map_err(std::io::Error::other)?;
        }
        let offset = (self.position - self.start) as usize;
        let count = buffer.len().min(self.data.len() - offset);
        buffer[..count].copy_from_slice(&self.data[offset..offset + count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for HttpTiffReader<'_> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        let position = match position {
            SeekFrom::Start(position) => i128::from(position),
            SeekFrom::Current(offset) => i128::from(self.position) + i128::from(offset),
            SeekFrom::End(offset) => {
                i128::from(
                    self.length
                        .ok_or_else(|| std::io::Error::other("TIFF length not yet known"))?,
                ) + i128::from(offset)
            }
        };
        self.position =
            u64::try_from(position).map_err(|_| std::io::Error::other("Invalid TIFF seek"))?;
        Ok(self.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::geodata_sources::{PopulationSource, PopulationSourceLayout};
    use std::io::Cursor;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn source_probe_stops_after_first_valid_country() {
        let source = ProbeSource::Population(PopulationSource::new(
            "test",
            "https://example.com",
            PopulationSourceLayout::FlatTiff,
            false,
        ));
        let samples = source.samples().unwrap();
        let mut attempted = Vec::new();
        let result = try_samples(
            &samples,
            &AtomicBool::new(false),
            |_| {},
            |sample| {
                attempted.push(sample.name.clone());
                if sample.name == "Belgium" {
                    Ok(())
                } else {
                    Err("not hosted".into())
                }
            },
        )
        .unwrap();
        assert_eq!(result, "Belgium");
        assert_eq!(attempted, ["Switzerland", "Belgium"]);
    }

    #[test]
    fn source_probe_canceled_does_not_start_another_sample() {
        let source = ProbeSource::Population(PopulationSource::default());
        let canceled = AtomicBool::new(true);
        let result = try_samples(
            &source.samples().unwrap(),
            &canceled,
            |_| {},
            |_| panic!("canceled probe must not fetch"),
        );
        assert_eq!(result.unwrap_err(), "Canceled");
    }

    #[test]
    fn source_probe_honors_layout_and_can_test_disabled_sources() {
        let mut source = PopulationSource::new(
            "disabled",
            "https://example.com/v2020",
            PopulationSourceLayout::GitHubRelease,
            true,
        );
        source.enabled = false;
        let samples = ProbeSource::Population(source).samples().unwrap();
        assert_eq!(
            samples[0].url,
            "https://example.com/v2020/che_ppp_2020_UNadj_constrained.7z.001"
        );
        assert_eq!(
            samples[0].archive_stem.as_deref(),
            Some("che_ppp_2020_UNadj_constrained")
        );
    }

    #[test]
    fn source_probe_rejects_plaintext_and_unresolved_templates() {
        let source = ProbeSource::Population(PopulationSource::new(
            "test",
            "http://example.com",
            PopulationSourceLayout::FlatTiff,
            false,
        ));
        assert!(source.samples().is_err());
        let source = ProbeSource::Terrain(
            MirrorEndpoint::new("bad", "https://example.com/{unknown}"),
            TerrainProbeKind::Glo30,
        );
        assert!(source.samples().is_err());
    }

    #[test]
    fn source_probe_rejects_error_pages_and_decodes_real_pixels() {
        assert!(validate_tiff(Cursor::new(b"<html>error</html>"), true).is_err());
        let mut bytes = Cursor::new(Vec::new());
        {
            let mut encoder = tiff::encoder::TiffEncoder::new(&mut bytes).unwrap();
            let mut image = encoder
                .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
                .unwrap();
            image
                .encoder()
                .write_tag(
                    tiff::tags::Tag::GeoKeyDirectoryTag,
                    &[1u16, 1, 0, 2, 1024, 0, 1, 2, 2048, 0, 1, 4326][..],
                )
                .unwrap();
            image
                .encoder()
                .write_tag(
                    tiff::tags::Tag::ModelPixelScaleTag,
                    &[0.000833333f64, 0.000833333, 0.0][..],
                )
                .unwrap();
            image
                .encoder()
                .write_tag(
                    tiff::tags::Tag::ModelTiepointTag,
                    &[0.0f64, 0.0, 0.0, 7.0, 47.0, 0.0][..],
                )
                .unwrap();
            image.write_data(&[1.0f32, 2.0, 3.0, 4.0]).unwrap();
        }
        bytes.set_position(0);
        validate_tiff(bytes, true).unwrap();
    }

    #[test]
    fn source_probe_rejects_projected_coordinates() {
        let mut bytes = Cursor::new(Vec::new());
        {
            let mut encoder = tiff::encoder::TiffEncoder::new(&mut bytes).unwrap();
            let mut image = encoder
                .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
                .unwrap();
            image
                .encoder()
                .write_tag(
                    tiff::tags::Tag::GeoKeyDirectoryTag,
                    &[1u16, 1, 0, 2, 1024, 0, 1, 1, 3072, 0, 1, 3857][..],
                )
                .unwrap();
            image
                .encoder()
                .write_tag(
                    tiff::tags::Tag::ModelPixelScaleTag,
                    &[100.0f64, 100.0, 0.0][..],
                )
                .unwrap();
            image
                .encoder()
                .write_tag(
                    tiff::tags::Tag::ModelTiepointTag,
                    &[0.0f64, 0.0, 0.0, 700000.0, 4700000.0, 0.0][..],
                )
                .unwrap();
            image.write_data(&[1.0f32, 2.0, 3.0, 4.0]).unwrap();
        }
        bytes.set_position(0);
        assert!(
            validate_tiff(bytes, true)
                .unwrap_err()
                .contains("geographic")
        );
    }

    #[test]
    fn source_probe_enforces_transfer_limit_and_cancellation() {
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut remaining = 3;
        assert!(
            copy_bounded(
                &mut Cursor::new(b"too big"),
                &mut Vec::new(),
                &mut remaining,
                &AtomicBool::new(false),
                deadline
            )
            .is_err()
        );
        let mut destination = Vec::new();
        let mut remaining = 100;
        assert_eq!(
            copy_bounded(
                &mut Cursor::new(b"data"),
                &mut destination,
                &mut remaining,
                &AtomicBool::new(true),
                deadline
            )
            .unwrap_err(),
            "Canceled"
        );
        assert!(destination.is_empty());
        assert_eq!(remaining, 100);
    }

    /// Opt-in smoke test for operators; accepts the same population-source JSON
    /// fields as saved preferences without changing their application settings.
    #[test]
    #[ignore = "downloads real data; set RIDGECAST_PROBE_POPULATION to a source JSON object"]
    fn source_probe_live_population() {
        let source: PopulationSource = serde_json::from_str(
            &std::env::var("RIDGECAST_PROBE_POPULATION").expect("set RIDGECAST_PROBE_POPULATION"),
        )
        .unwrap();
        let result = probe_source(
            &ProbeSource::Population(source),
            &AtomicBool::new(false),
            |message| eprintln!("{message}"),
        );
        eprintln!("{result:?}");
        assert!(result.is_ok());
    }

    #[test]
    #[ignore = "downloads real terrain ranges and a USGS export"]
    fn source_probe_live_terrain() {
        use super::super::geodata_sources::{default_glo30_mirrors, default_us3dep_s3_mirrors};
        for source in [
            ProbeSource::Terrain(
                default_us3dep_s3_mirrors()[0].clone(),
                TerrainProbeKind::Us3dep10m,
            ),
            ProbeSource::Terrain(default_glo30_mirrors()[0].clone(), TerrainProbeKind::Glo30),
            ProbeSource::Dynamic3dep,
        ] {
            let result = probe_source(&source, &AtomicBool::new(false), |message| {
                eprintln!("{message}")
            });
            eprintln!("{source:?}: {result:?}");
            assert!(result.is_ok());
        }
    }
}
