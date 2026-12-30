use crate::engine::download_tracker::{self, DownloadAdmission, DownloadControlState};
use crate::engine::source_health::{Outcome, Source as HealthSource, http_outcome};
use crate::engine::terrain::RasterBounds;
use crate::slippy::TileId;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(test)]
mod tests;

pub(super) const METADATA_URL: &str = "https://tiles.openfreemap.org/planet";
pub(super) const FORMAT: u32 = 1;
const MAX_METADATA: usize = 256 * 1024;
/// Largest accepted (still compressed) tile download or cached tile file.
pub(super) const MAX_TRANSFER: usize = 8 * 1024 * 1024;
/// Largest accepted tile after gunzip; guards against decompression bombs.
const MAX_DECOMPRESSED: usize = 32 * 1024 * 1024;

/// A validated TileJSON description of the published tileset.
#[derive(Clone)]
pub(super) struct Source {
    /// Tile URL with `{z}`/`{x}`/`{y}` placeholders, restricted to the OpenFreeMap host.
    pub template: String,
    /// Hash of format, template, and zoom range: names the on-disk cache directory and keys
    /// decoded tiles, so a new published revision never mixes with old tiles.
    pub namespace: String,
    pub min_zoom: u8,
    pub max_zoom: u8,
    /// Unix seconds when the TileJSON was fetched; drives the daily refresh.
    pub fetched: u64,
    pub raw: serde_json::Value,
}

#[derive(Deserialize, Serialize)]
struct StoredMetadata {
    format: u32,
    fetched: u64,
    tilejson: serde_json::Value,
}

#[derive(Deserialize, Serialize)]
struct StoredTile {
    format: u32,
    length: usize,
    sha256: String,
}

/// Cancellation is expected control flow, never a filesystem failure.
#[derive(Debug)]
pub(super) enum CacheWriteError {
    Canceled,
    Invalid(String),
    Io {
        operation: &'static str,
        path: std::path::PathBuf,
        error: std::io::Error,
    },
}

impl std::fmt::Display for CacheWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Canceled => f.write_str("Canceled"),
            Self::Invalid(message) => f.write_str(message),
            Self::Io {
                operation,
                path,
                error,
            } => write!(
                f,
                "{operation} '{}': {error} (kind={:?}, os_code={:?})",
                path.display(),
                error.kind(),
                error.raw_os_error()
            ),
        }
    }
}

fn cache_io(operation: &'static str, path: &Path, error: std::io::Error) -> CacheWriteError {
    CacheWriteError::Io {
        operation,
        path: path.to_path_buf(),
        error,
    }
}

pub(super) fn epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Validates downloaded or cached TileJSON, accepting only an `xyz` scheme, sane zoom limits
/// (max at least the overview zoom of 6), and an HTTPS template on the allowed host.
fn parse(raw: serde_json::Value, fetched: u64) -> Result<Source, String> {
    let object = raw.as_object().ok_or("TileJSON is not an object")?;
    let templates = object
        .get("tiles")
        .and_then(|value| value.as_array())
        .ok_or("Missing tile templates")?;
    let template = templates
        .iter()
        .filter_map(|value| value.as_str())
        .find(|template| {
            template.contains("{z}")
                && template.contains("{x}")
                && template.contains("{y}")
                && allowed_template(template)
        })
        .ok_or("No supported HTTPS OpenFreeMap template")?
        .to_string();
    let min_zoom = object
        .get("minzoom")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let max_zoom = object
        .get("maxzoom")
        .and_then(|value| value.as_u64())
        .ok_or("Missing source maxzoom")?;
    if max_zoom > 22 || min_zoom > max_zoom || max_zoom < 6 {
        return Err("Invalid vector zoom limits".into());
    }
    if object
        .get("scheme")
        .and_then(|value| value.as_str())
        .is_some_and(|scheme| scheme != "xyz")
    {
        return Err("Unsupported vector tile scheme".into());
    }
    let fingerprint = format!("{FORMAT}:{template}:{min_zoom}:{max_zoom}");
    let namespace = format!("{:x}", Sha256::digest(fingerprint.as_bytes()));
    Ok(Source {
        template,
        namespace,
        min_zoom: min_zoom as u8,
        max_zoom: max_zoom as u8,
        fetched,
        raw,
    })
}

/// Only the OpenFreeMap host over HTTPS, applied to templates, responses, and every redirect hop,
/// so a compromised or malformed TileJSON cannot point the client elsewhere.
fn allowed_url(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("tiles.openfreemap.org")
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
}

fn allowed_template(template: &str) -> bool {
    let concrete = template
        .replace("{z}", "6")
        .replace("{x}", "0")
        .replace("{y}", "0");
    !concrete.contains(['{', '}'])
        && reqwest::Url::parse(&concrete).is_ok_and(|url| allowed_url(&url))
}

pub(super) fn client() -> Result<Client, String> {
    Client::builder()
        .user_agent("RidgeCast/0.2 regional-water")
        // Keep transferred and decompressed byte limits separate even if a
        // sibling dependency enables reqwest's automatic content decoders.
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(45))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() < 3 && allowed_url(attempt.url()) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .map_err(|error| error.to_string())
}

/// Reads and re-validates cached metadata from disk (blocking; worker threads only).
pub(super) fn load_metadata(path: &Path) -> Result<Source, String> {
    let bytes = read_bounded(path, MAX_METADATA)?;
    let stored: StoredMetadata =
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if stored.format != FORMAT {
        return Err("Unsupported water cache format".into());
    }
    parse(stored.tilejson, stored.fetched)
}

pub(super) fn save_metadata(path: &Path, source: &Source) -> Result<(), String> {
    let stored = StoredMetadata {
        format: FORMAT,
        fetched: source.fetched,
        tilejson: source.raw.clone(),
    };
    let bytes = serde_json::to_vec(&stored).map_err(|error| error.to_string())?;
    if bytes.len() > MAX_METADATA {
        return Err("Stored TileJSON exceeds limit".into());
    }
    atomic_write(path, &bytes)
}

pub(super) fn fetch_metadata(
    client: &Client,
    generation: u64,
    canceled: &impl Fn() -> bool,
) -> Result<Source, FetchError> {
    fetch(
        client,
        Transfer {
            url: METADATA_URL,
            id: "water-vector-metadata",
            bounds: RasterBounds {
                west: -180.0,
                east: 180.0,
                south: -85.05112878,
                north: 85.05112878,
            },
            limit: MAX_METADATA,
        },
        generation,
        canceled,
        |bytes| {
            let bytes = decompress_limit(&bytes, MAX_METADATA, canceled)?;
            let json = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
            parse(json, epoch())
        },
    )
}

pub(super) fn fetch_tile(
    client: &Client,
    source: &Source,
    tile: TileId,
    generation: u64,
    canceled: &impl Fn() -> bool,
) -> Result<(Vec<u8>, super::VectorTile), FetchError> {
    let url = source
        .template
        .replace("{z}", &tile.zoom.to_string())
        .replace("{x}", &tile.x.to_string())
        .replace("{y}", &tile.y.to_string());
    let id = format!(
        "water-vector-{}-{}-{}-{}",
        source.namespace, tile.zoom, tile.x, tile.y
    );
    fetch(
        client,
        Transfer {
            url: &url,
            id: &id,
            bounds: super::tile_bounds(tile),
            limit: MAX_TRANSFER,
        },
        generation,
        canceled,
        |raw| {
            let geometry = super::decode::decode(&decompress(&raw, canceled)?, canceled)?;
            Ok((raw, geometry))
        },
    )
}

struct Transfer<'a> {
    url: &'a str,
    id: &'a str,
    bounds: RasterBounds,
    limit: usize,
}

#[derive(Debug)]
pub(super) enum FetchError {
    Deferred(Duration),
    Failed(String),
}

impl From<String> for FetchError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Deferred(delay) => write!(
                f,
                "OpenFreeMap is temporarily deferred. Retry in {delay:.0?}."
            ),
            Self::Failed(error) => f.write_str(error),
        }
    }
}

/// Blocks (polling every 50 ms) until the download tracker admits this download. `Err` if
/// cancelled, offline, or the cancel generation moved on.
fn admission(
    generation: u64,
    canceled: &impl Fn() -> bool,
) -> Result<download_tracker::DownloadTicket, String> {
    loop {
        if canceled() || download_tracker::control_state() != DownloadControlState::Running {
            return Err("Canceled or offline".into());
        }
        match download_tracker::poll_download_start(generation) {
            DownloadAdmission::Ready(ticket) => return Ok(ticket),
            DownloadAdmission::Wait => std::thread::sleep(Duration::from_millis(50)),
            _ => return Err("Canceled or offline".into()),
        }
    }
}

fn checkpoint(
    ticket: download_tracker::DownloadTicket,
    canceled: &impl Fn() -> bool,
) -> Result<(), String> {
    loop {
        if canceled() || download_tracker::control_state() == DownloadControlState::Offline {
            return Err("Canceled or offline".into());
        }
        match download_tracker::poll_download_checkpoint(ticket) {
            DownloadAdmission::Ready(_) => return Ok(()),
            DownloadAdmission::Wait => std::thread::sleep(Duration::from_millis(50)),
            _ => return Err("Canceled or offline".into()),
        }
    }
}

/// Downloads at most `limit` bytes of (possibly gzip) body, reporting progress to the download
/// tracker and honouring pause/offline/cancel at each chunk. Blocking; worker threads only.
/// A failure that was not caused by cancelling or going offline is marked failed in the tracker.
fn fetch<T>(
    client: &Client,
    Transfer {
        url,
        id,
        bounds,
        limit,
    }: Transfer<'_>,
    generation: u64,
    canceled: &impl Fn() -> bool,
    validate: impl FnOnce(Vec<u8>) -> Result<T, String>,
) -> Result<T, FetchError> {
    let ticket = admission(generation, canceled)?;
    checkpoint(ticket, canceled)?;
    let attempt = HealthSource::new("Regional vector water", url)
        .with_bounds(bounds)
        .admit()
        .map_err(FetchError::Deferred)?;
    download_tracker::register_download(
        id.into(),
        "Regional vector water".into(),
        bounds,
        "OSM polygons".into(),
        None,
        Some(url.into()),
    );
    let mut outcome = Outcome::InvalidData;
    let result: Result<T, String> = (|| {
        let mut response = client
            .get(url)
            .header(reqwest::header::ACCEPT_ENCODING, "gzip")
            .send()
            .map_err(|error| {
                outcome = Outcome::Transport;
                error.without_url().to_string()
            })?;
        if !allowed_url(response.url()) {
            return Err("Rejected water source redirect".into());
        }
        if !response.status().is_success() {
            outcome = http_outcome(response.status(), response.headers());
            return Err(format!("OpenFreeMap returned HTTP {}", response.status()));
        }
        if response
            .headers()
            .get(reqwest::header::CONTENT_ENCODING)
            .is_some_and(|value| value != "gzip" && value != "identity")
        {
            return Err("Unsupported vector content encoding".into());
        }
        if let Some(length) = response.content_length() {
            if length > limit as u64 {
                return Err("Vector response exceeds transfer limit".into());
            }
            download_tracker::update_download_total_bytes(id, length as usize);
        }
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 16 * 1024];
        loop {
            checkpoint(ticket, canceled)?;
            let count = response.read(&mut buffer).map_err(|error| {
                outcome = Outcome::Transport;
                error.to_string()
            })?;
            if count == 0 {
                break;
            }
            if bytes.len().saturating_add(count) > limit {
                return Err("Vector response exceeds transfer limit".into());
            }
            bytes.extend_from_slice(&buffer[..count]);
            download_tracker::update_download_progress(id, bytes.len());
        }
        checkpoint(ticket, canceled)?;
        let value = validate(bytes)?;
        checkpoint(ticket, canceled)?;
        Ok(value)
    })();
    let canceled = canceled()
        || !download_tracker::is_cancel_generation_current(generation)
        || download_tracker::control_state() == DownloadControlState::Offline;
    attempt.finish(if canceled {
        Outcome::Canceled
    } else if result.is_ok() {
        Outcome::Success
    } else {
        outcome
    });
    if let Err(error) = &result
        && !canceled
    {
        download_tracker::mark_download_failed_with_detail(id, error.clone());
    } else {
        download_tracker::unregister_download(id);
    }
    result.map_err(FetchError::Failed)
}

/// Gunzips a tile (data without a gzip header passes through unchanged), capped at
/// `MAX_DECOMPRESSED`.
pub(super) fn decompress(raw: &[u8], canceled: &impl Fn() -> bool) -> Result<Vec<u8>, String> {
    decompress_limit(raw, MAX_DECOMPRESSED, canceled)
}

fn decompress_limit(
    raw: &[u8],
    limit: usize,
    canceled: &impl Fn() -> bool,
) -> Result<Vec<u8>, String> {
    if raw.len() > limit {
        return Err("Vector data exceeds decoded size limit".into());
    }
    if !raw.starts_with(&[0x1f, 0x8b]) {
        return Ok(raw.to_vec());
    }
    let mut reader = flate2::read::MultiGzDecoder::new(raw);
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        if canceled() {
            return Err("Canceled".into());
        }
        let count = reader
            .read(&mut buffer)
            .map_err(|error| error.to_string())?;
        if count == 0 {
            break;
        }
        if bytes.len().saturating_add(count) > limit {
            return Err("Decompressed vector tile exceeds limit".into());
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    Ok(bytes)
}

/// Reads a whole file, failing if it exceeds `limit`, and marks it recently used for cache
/// eviction.
pub(super) fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    if file.metadata().map_err(|error| error.to_string())?.len() > limit as u64 {
        return Err("Cached vector file exceeds limit".into());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > limit {
        return Err("Cached vector file exceeds limit".into());
    }
    crate::engine::disk_cache::touch(path);
    Ok(bytes)
}

/// A complete protobuf prefix can itself be valid. Check the cached payload's
/// length and digest before interpreting it as authoritative empty water.
pub(super) fn read_tile(path: &Path, canceled: &impl Fn() -> bool) -> Result<Vec<u8>, String> {
    let metadata = read_bounded(&path.with_extension("mvt.json"), 4096)?;
    let stored: StoredTile =
        serde_json::from_slice(&metadata).map_err(|error| error.to_string())?;
    if stored.format != FORMAT || stored.length > MAX_TRANSFER {
        return Err("Invalid vector cache metadata".into());
    }
    let raw = read_bounded(path, MAX_TRANSFER)?;
    if raw.len() != stored.length || raw_digest(&raw, canceled)? != stored.sha256 {
        return Err("Vector cache integrity mismatch".into());
    }
    Ok(raw)
}

/// Writes a tile and its length/digest sidecar (`.mvt.json`) as an atomic pair, which
/// `read_tile` verifies.
pub(super) fn write_tile(
    path: &Path,
    raw: &[u8],
    canceled: &impl Fn() -> bool,
) -> Result<(), CacheWriteError> {
    let metadata = StoredTile {
        format: FORMAT,
        length: raw.len(),
        sha256: raw_digest(raw, canceled).map_err(|_| CacheWriteError::Canceled)?,
    };
    let metadata = serde_json::to_vec(&metadata)
        .map_err(|error| CacheWriteError::Invalid(error.to_string()))?;
    if canceled() {
        return Err(CacheWriteError::Canceled);
    }
    let payload = prepare_atomic_write(path, raw)?;
    let metadata_path = path.with_extension("mvt.json");
    let metadata_file = prepare_atomic_write(&metadata_path, &metadata)?;
    if canceled() {
        return Err(CacheWriteError::Canceled);
    }
    // Prepare both files before publication. Once it starts, finish the pair:
    // returning for cancellation between renames invalidates the old cache.
    publish_atomic_write(payload, path, raw.len())?;
    publish_atomic_write(metadata_file, &metadata_path, metadata.len())
}

fn raw_digest(raw: &[u8], canceled: &impl Fn() -> bool) -> Result<String, String> {
    let mut digest = Sha256::new();
    for chunk in raw.chunks(64 * 1024) {
        if canceled() {
            return Err("Canceled".into());
        }
        digest.update(chunk);
    }
    Ok(format!("{:x}", digest.finalize()))
}

/// Writes via a synced temp file in the same directory and renames it into place, so readers
/// never see a partial file.
pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let temporary = prepare_atomic_write(path, bytes).map_err(|error| error.to_string())?;
    publish_atomic_write(temporary, path, bytes.len()).map_err(|error| error.to_string())
}

fn prepare_atomic_write(
    path: &Path,
    bytes: &[u8],
) -> Result<tempfile::NamedTempFile, CacheWriteError> {
    let parent = path
        .parent()
        .ok_or_else(|| CacheWriteError::Invalid("Missing water cache directory".into()))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| cache_io("create cache directory", path, error))?;
    let mut temporary = tempfile::Builder::new()
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|error| cache_io("create cache temporary file", path, error))?;
    temporary
        .write_all(bytes)
        .map_err(|error| cache_io("write cache temporary file", path, error))?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| cache_io("sync cache temporary file", path, error))?;
    Ok(temporary)
}

fn publish_atomic_write(
    temporary: tempfile::NamedTempFile,
    path: &Path,
    bytes: usize,
) -> Result<(), CacheWriteError> {
    let _mutation = crate::engine::disk_cache::mutation_guard(path);
    temporary
        .persist(path)
        .map_err(|error| cache_io("publish cache file", path, error.error))?;
    crate::engine::disk_cache::note_file_written(path, bytes as u64);
    Ok(())
}
