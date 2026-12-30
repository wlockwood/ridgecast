//! Bounded worker-only remote I/O. Delivery credentials are transient; all
//! persistent identities describe the unsigned source and its immutable entity.
use super::{AssetSpec, ReadContext};
use crate::engine::download_tracker;
use crate::engine::lidar::control::TransferInterest;
use crate::engine::lidar::net::controlled::{self, HttpOptions, ResponseBody, TransferRequest};
use crate::engine::lidar::{SurfaceError, SurfaceErrorCode, SurfaceResult, cache};
use reqwest::header::{self, HeaderMap, HeaderValue};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const METADATA_BYTES: usize = 8 * 1024 * 1024;
const WHOLE_ASSET_BYTES: usize = 512 * 1024 * 1024;
const RANGE_BYTES: usize = 1024 * 1024;
const MIN_RANGE_BYTES: usize = 8 * 1024;
const MAX_FETCHED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_REQUESTS: usize = 4096;
const MAX_FLIGHTS: usize = 64;
const MAX_WAITERS: usize = 64;
const MAX_TOKEN_BYTES: usize = 16 * 1024;
const CACHE_HEADER_BYTES: usize = 40;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

#[cfg(test)]
static SUCCESSFUL_RESPONSE_BYTES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
#[cfg(test)]
pub(crate) fn successful_response_bytes() -> u64 {
    SUCCESSFUL_RESPONSE_BYTES.load(std::sync::atomic::Ordering::Relaxed)
}

fn failure(detail: impl AsRef<str>) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::SurfaceIncomplete, detail)
}
fn limit(detail: &str) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::SurfaceTooLarge, detail)
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Keep query parameters that determine content (ArcGIS crops, for example),
/// while excluding credentials and Azure SAS fields from cache/tracker identity.
fn unsigned_url(value: &str) -> SurfaceResult<String> {
    let mut url = reqwest::Url::parse(value).map_err(|_| failure("invalid LiDAR source URL"))?;
    let fixture_http = cfg!(test)
        && url.scheme() == "http"
        && url
            .host_str()
            .is_some_and(|host| matches!(host, "127.0.0.1" | "localhost" | "[::1]"));
    if (url.scheme() != "https" && !fixture_http)
        || !url.username().is_empty()
        || url.password().is_some()
        || value.len() > 16 * 1024
    {
        return Err(failure(
            "LiDAR source requires an HTTP URL without embedded credentials",
        ));
    }
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| {
            let lower = key.to_ascii_lowercase();
            if lower.starts_with("x-amz-") || lower.starts_with("x-goog-") {
                return false;
            }
            !matches!(
                lower.as_str(),
                "sig"
                    | "signature"
                    | "token"
                    | "access_token"
                    | "api_key"
                    | "apikey"
                    | "key"
                    | "secret"
                    | "password"
                    | "auth"
                    | "authorization"
                    | "sv"
                    | "ss"
                    | "srt"
                    | "sp"
                    | "se"
                    | "st"
                    | "spr"
                    | "sip"
                    | "sr"
                    | "skoid"
                    | "sktid"
                    | "skt"
                    | "ske"
                    | "sks"
                    | "skv"
                    | "saoid"
                    | "suoid"
                    | "scid"
                    | "ses"
                    | "sdd"
            )
        })
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    if !pairs.is_empty() {
        url.query_pairs_mut().extend_pairs(pairs);
    }
    url.set_fragment(None);
    Ok(url.into())
}

pub(crate) fn canonical_url(value: &str) -> SurfaceResult<String> {
    unsigned_url(value)
}

struct Data {
    headers: HeaderMap,
    body: ResponseBody,
}
struct Consumer {
    context: ReadContext,
    task: Option<Arc<std::sync::atomic::AtomicU64>>,
}
impl Consumer {
    fn active(&self) -> bool {
        use std::sync::atomic::Ordering;
        !self.context.cancel.load(Ordering::Acquire)
            && download_tracker::is_cancel_generation_current(self.context.generation)
            && self
                .task
                .as_ref()
                .is_none_or(|task| task.load(Ordering::Acquire) == 1)
    }
}
struct Flight {
    consumers: Mutex<Vec<Weak<Consumer>>>,
    result: Mutex<Option<SurfaceResult<Arc<Data>>>>,
    ready: Condvar,
    generation: u64,
}
impl TransferInterest for Flight {
    fn is_interested(&self) -> bool {
        let consumers = match self.consumers.try_lock() {
            Ok(consumers) => consumers,
            Err(std::sync::TryLockError::WouldBlock) => return true,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        };
        consumers
            .iter()
            .filter_map(Weak::upgrade)
            .any(|consumer| consumer.active())
    }
    fn download_generation(&self) -> u64 {
        self.generation
    }
}
static FLIGHTS: LazyLock<Mutex<HashMap<String, Arc<Flight>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Every caller has independent cancellation. A bounded flight worker retains a
/// transfer only while at least one caller remains interested, including during
/// silent header/body waits. Finished entries leave the map immediately.
fn fetch(
    delivery: String,
    identity: String,
    headers: HeaderMap,
    expected: reqwest::StatusCode,
    max_bytes: usize,
    ctx: &ReadContext,
    data_class: super::RemoteDataClass,
) -> SurfaceResult<Arc<Data>> {
    fetch_with_body(
        delivery, identity, headers, expected, max_bytes, ctx, data_class, None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep signed delivery, public identity and the bounded body consumer separate"
)]
fn fetch_with_body(
    delivery: String,
    identity: String,
    headers: HeaderMap,
    expected: reqwest::StatusCode,
    max_bytes: usize,
    ctx: &ReadContext,
    data_class: super::RemoteDataClass,
    body: Option<Vec<u8>>,
) -> SurfaceResult<Arc<Data>> {
    ctx.check()?;
    if download_tracker::current_download_policy().cached_only {
        return Err(failure("LiDAR source bytes are not prepared in cache"));
    }
    if max_bytes == 0 || max_bytes > WHOLE_ASSET_BYTES {
        return Err(limit("invalid remote LiDAR byte allowance"));
    }
    let consumer = Arc::new(Consumer {
        context: ctx.clone(),
        task: download_tracker::current_task_cancellation(),
    });
    let mut key = format!(
        "{identity}|{}|{max_bytes}|{}|{:?}",
        expected.as_u16(),
        ctx.generation,
        data_class
    );
    // A metadata cursor can be named "token" too. Bind the complete delivery
    // URI through an opaque hash so different pages never share a response,
    // while signed credentials remain absent from tracker/persistent identity.
    key.push_str(&format!("|endpoint:{}", hash(delivery.as_bytes())));
    if let Some(body) = &body {
        if body.len() > METADATA_BYTES {
            return Err(limit("LiDAR query body exceeds metadata byte allowance"));
        }
        key.push_str(&format!("|POST:{}", hash(body)));
    }
    // Header values contain range and entity conditions, never delivery credentials.
    for (name, value) in &headers {
        key.push_str(name.as_str());
        key.push(':');
        key.push_str(value.to_str().unwrap_or(""));
        key.push('\n');
    }
    let (flight, owner) = {
        let mut map = FLIGHTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flight) = map.get(&key) {
            let mut consumers = flight.consumers.lock().unwrap_or_else(|e| e.into_inner());
            consumers.retain(|consumer| consumer.strong_count() > 0);
            if consumers.len() >= MAX_WAITERS {
                return Err(limit("too many remote LiDAR readers"));
            }
            consumers.push(Arc::downgrade(&consumer));
            (flight.clone(), false)
        } else {
            if map.len() >= MAX_FLIGHTS {
                return Err(limit("remote LiDAR request queue is full"));
            }
            let flight = Arc::new(Flight {
                consumers: Mutex::new(vec![Arc::downgrade(&consumer)]),
                result: Mutex::new(None),
                ready: Condvar::new(),
                generation: ctx.generation,
            });
            map.insert(key.clone(), flight.clone());
            (flight, true)
        }
    };
    if owner {
        let worker_flight = flight.clone();
        let bounds = ctx.bounds;
        let resolution = ctx.resolution_label();
        let trigger = download_tracker::current_trigger();
        let request_context = download_tracker::current_request_context();
        let batch = super::super::net::current_transfer_batch();
        let worker_key = key.clone();
        let start = std::thread::Builder::new()
            .name("lidar-remote-range".into())
            .spawn(move || {
                let _trigger = download_tracker::set_download_trigger(trigger);
                let _request_context = request_context.map(download_tracker::set_download_context);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let request = TransferRequest {
                        url: &delivery,
                        download_type: data_class.tracker_type(),
                        bounds,
                        // Shown as "Resolution:" when no batch row owns this transfer.
                        resolution: &resolution,
                        error_code: SurfaceErrorCode::SurfaceIncomplete,
                        timeout: REQUEST_TIMEOUT,
                        max_response_bytes: max_bytes,
                    };
                    let options = HttpOptions {
                        method: if body.is_some() {
                            reqwest::Method::POST
                        } else {
                            reqwest::Method::GET
                        },
                        headers,
                        display_url: &identity,
                        expected_status: expected,
                        body,
                    };
                    controlled::request_controlled(
                        &request,
                        &options,
                        worker_flight.as_ref(),
                        batch.as_deref(),
                    )
                    .map(|response| {
                        #[cfg(test)]
                        SUCCESSFUL_RESPONSE_BYTES.fetch_add(
                            response.body.as_slice().len() as u64,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        Arc::new(Data {
                            headers: response.headers,
                            body: response.body,
                        })
                    })
                }))
                .unwrap_or_else(|_| Err(failure("remote LiDAR transfer worker failed")));
                *worker_flight
                    .result
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(result);
                worker_flight.ready.notify_all();
                FLIGHTS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&worker_key);
            });
        if start.is_err() {
            FLIGHTS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
            *flight.result.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Err(failure("could not start remote LiDAR transfer worker")));
            flight.ready.notify_all();
        }
    }
    let mut result = flight.result.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        ctx.check()?;
        if let Some(result) = result.as_ref() {
            return result.clone();
        }
        let (next, _) = flight
            .ready
            .wait_timeout(result, Duration::from_millis(25))
            .unwrap_or_else(|e| e.into_inner());
        result = next;
    }
}

fn basic_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    headers
}

pub(crate) fn get_json(url: &str, ctx: &ReadContext) -> SurfaceResult<serde_json::Value> {
    let identity = unsigned_url(url)?;
    let response = fetch(
        url.to_string(),
        identity,
        basic_headers(),
        reqwest::StatusCode::OK,
        METADATA_BYTES,
        ctx,
        super::RemoteDataClass::Lidar,
    )?;
    parse_json(response.body.as_slice(), ctx)
}

fn parse_json(bytes: &[u8], ctx: &ReadContext) -> SurfaceResult<serde_json::Value> {
    struct Checked<'a> {
        bytes: &'a [u8],
        context: &'a ReadContext,
    }
    impl Read for Checked<'_> {
        fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
            self.context.check().map_err(std::io::Error::other)?;
            let count = output.len().min(self.bytes.len()).min(4096);
            output[..count].copy_from_slice(&self.bytes[..count]);
            self.bytes = &self.bytes[count..];
            Ok(count)
        }
    }
    let result = serde_json::from_reader(std::io::BufReader::with_capacity(
        4096,
        Checked {
            bytes,
            context: ctx,
        },
    ));
    ctx.check()?;
    result.map_err(|_| failure("LiDAR provider returned invalid JSON metadata"))
}

pub(crate) fn post_json(
    url: &str,
    value: &serde_json::Value,
    ctx: &ReadContext,
) -> SurfaceResult<serde_json::Value> {
    struct Encoded<'a> {
        bytes: Vec<u8>,
        context: &'a ReadContext,
    }
    impl std::io::Write for Encoded<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.context.check().map_err(std::io::Error::other)?;
            crate::engine::lidar::surface::memory::reserve_encoded(
                &mut self.bytes,
                bytes.len(),
                METADATA_BYTES,
            )
            .map_err(std::io::Error::other)?;
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut encoded = Encoded {
        bytes: Vec::new(),
        context: ctx,
    };
    let result = serde_json::to_writer(&mut encoded, value);
    ctx.check()?;
    result.map_err(|_| limit("LiDAR JSON query exceeds metadata byte allowance"))?;
    post(url, encoded.bytes, "application/json", ctx)
}

pub(crate) fn post_form(
    url: &str,
    fields: &[(String, String)],
    ctx: &ReadContext,
) -> SurfaceResult<serde_json::Value> {
    let size = fields.iter().try_fold(0usize, |total, (key, value)| {
        total.checked_add(key.len())?.checked_add(value.len())
    });
    if size.is_none_or(|size| size > METADATA_BYTES / 3) {
        return Err(limit("LiDAR form query exceeds metadata byte allowance"));
    }
    let mut encoder = reqwest::Url::parse("https://localhost/")
        .map_err(|_| failure("could not initialize LiDAR catalog query"))?;
    encoder
        .query_pairs_mut()
        .extend_pairs(fields.iter().map(|(key, value)| (key, value)));
    post(
        url,
        encoder.query().unwrap_or("").as_bytes().to_vec(),
        "application/x-www-form-urlencoded",
        ctx,
    )
}

fn post(
    url: &str,
    body: Vec<u8>,
    content_type: &'static str,
    ctx: &ReadContext,
) -> SurfaceResult<serde_json::Value> {
    let mut headers = basic_headers();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    let response = fetch_with_body(
        url.to_string(),
        unsigned_url(url)?,
        headers,
        reqwest::StatusCode::OK,
        METADATA_BYTES,
        ctx,
        super::RemoteDataClass::Lidar,
        Some(body),
    )?;
    parse_json(response.body.as_slice(), ctx)
}

pub(crate) fn get(
    asset: &AssetSpec,
    max_bytes: usize,
    ctx: &ReadContext,
) -> SurfaceResult<Vec<u8>> {
    if asset
        .mirrors
        .as_ref()
        .is_some_and(|mirrors| !mirrors.iter().any(|mirror| mirror.enabled))
        || download_tracker::current_download_policy().cached_only
        || download_tracker::control_state() == download_tracker::DownloadControlState::Offline
    {
        let unsigned = unsigned_url(&asset.url)?;
        if let Some((length, entity, _)) = cached_entity_for(asset, &unsigned) {
            let identity = format!("{unsigned}|{}", entity.identity);
            if length <= max_bytes.min(WHOLE_ASSET_BYTES) as u64
                && range_cached_blocks_for(asset, &identity, length, 0, length, RANGE_BYTES as u64)
            {
                let mut reader = HttpRangeReader::open(asset, ctx)?;
                let mut bytes = Vec::new();
                bytes
                    .try_reserve_exact(length as usize)
                    .map_err(|_| limit("could not allocate cached LiDAR asset"))?;
                bytes.resize(length as usize, 0);
                reader.read_exact(&mut bytes).map_err(|error| {
                    failure(format!("could not read cached LiDAR asset: {error}"))
                })?;
                ctx.check()?;
                return Ok(bytes);
            }
        }
    }
    let response = fetch_asset(
        asset,
        basic_headers(),
        reqwest::StatusCode::OK,
        max_bytes.min(WHOLE_ASSET_BYTES),
        ctx,
    )?;
    ctx.check()?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(response.body.as_slice().len())
        .map_err(|_| limit("could not allocate remote LiDAR asset"))?;
    bytes.extend_from_slice(response.body.as_slice());
    Ok(bytes)
}

fn mirror_specs(asset: &AssetSpec) -> SurfaceResult<Vec<AssetSpec>> {
    let Some(mirrors) = &asset.mirrors else {
        return Ok(vec![asset.clone()]);
    };
    if mirrors.len() > MAX_FLIGHTS {
        return Err(limit("too many LiDAR mirror endpoints"));
    }
    let canonical = unsigned_url(&asset.url)?;
    let original =
        reqwest::Url::parse(&canonical).map_err(|_| failure("invalid canonical LiDAR URL"))?;
    let mut result = Vec::new();
    for mirror in mirrors.iter().filter(|mirror| mirror.enabled) {
        let rendered = mirror
            .url_template
            .trim()
            .replace("{url}", &canonical)
            .replace("{path}", original.path().trim_start_matches('/'));
        if rendered.len() > 16 * 1024 || rendered.contains(['{', '}']) {
            return Err(failure(
                "LiDAR mirror has an unresolved or oversized URL template",
            ));
        }
        let url =
            reqwest::Url::parse(&rendered).map_err(|_| failure("invalid LiDAR mirror URL"))?;
        let loopback_fixture = cfg!(test)
            && url.scheme() == "http"
            && url
                .host_str()
                .is_some_and(|host| matches!(host, "127.0.0.1" | "localhost" | "[::1]"));
        if url.scheme() != "https" && !loopback_fixture {
            return Err(failure("LiDAR mirrors require HTTPS"));
        }
        let unsigned = unsigned_url(url.as_str())?;
        let clean = reqwest::Url::parse(&unsigned)
            .map_err(|_| failure("invalid unsigned LiDAR mirror URL"))?;
        if clean.query_pairs().count() != url.query_pairs().count() {
            return Err(failure(
                "LiDAR mirror URLs cannot contain credentials or signed query parameters",
            ));
        }
        let mut alias = asset.clone();
        alias.url = url.to_string();
        alias.mirrors = None;
        let same_azure_container = original.host_str() == url.host_str()
            && original
                .host_str()
                .is_some_and(|host| host.ends_with(".blob.core.windows.net"))
            && original
                .path_segments()
                .and_then(|mut segments| segments.next())
                == url.path_segments().and_then(|mut segments| segments.next());
        if url.as_str() != original.as_str() && !same_azure_container {
            alias.token_url = None;
        }
        result.push(alias);
    }
    if result.is_empty() {
        return Err(failure(
            "All delivery endpoints for this LiDAR source are disabled; only cached source bytes can be used",
        ));
    }
    Ok(result)
}

fn fetch_asset(
    asset: &AssetSpec,
    headers: HeaderMap,
    expected: reqwest::StatusCode,
    max_bytes: usize,
    ctx: &ReadContext,
) -> SurfaceResult<Arc<Data>> {
    fetch_asset_from(asset, headers, expected, max_bytes, ctx, None).map(|(response, _)| response)
}

/// Delivery preference is transient and never enters canonical cache identity.
fn fetch_asset_from(
    asset: &AssetSpec,
    headers: HeaderMap,
    expected: reqwest::StatusCode,
    max_bytes: usize,
    ctx: &ReadContext,
    preferred: Option<&str>,
) -> SurfaceResult<(Arc<Data>, String)> {
    let identity = unsigned_url(&asset.url)?;
    let aliases = mirror_specs(asset)?;
    let urls: Vec<_> = aliases.iter().map(|alias| alias.url.clone()).collect();
    // Stable routing also keeps concurrent whole-asset callers on the same
    // delivery-bound Flight key. Native EPT balances after canonical coalescing.
    let affinity = Some(identity.as_str());
    crate::engine::lidar::mirrors::fetch_equivalent(&urls, affinity, preferred, |url| {
        let alias = aliases
            .iter()
            .find(|alias| alias.url == url)
            .ok_or_else(|| failure("Missing LiDAR delivery endpoint"))?;
        ctx.check()?;
        // Avoid asking the token service for an asset that its delivery
        // backend cannot currently serve. HTTP admission also rechecks after
        // acquiring the transport permits.
        super::super::net::health_source(asset.data_class.tracker_type(), url)
            .check_deferral()
            .map_err(super::super::net::deferred_error)?;
        let original =
            reqwest::Url::parse(&asset.url).map_err(|_| failure("invalid canonical LiDAR URL"))?;
        let target =
            reqwest::Url::parse(&alias.url).map_err(|_| failure("invalid LiDAR alias URL"))?;
        let same_azure = original.host_str() == target.host_str()
            && original
                .host_str()
                .is_some_and(|host| host.ends_with(".blob.core.windows.net"))
            && original.path_segments().and_then(|mut parts| parts.next())
                == target.path_segments().and_then(|mut parts| parts.next());
        // An arbitrary mirror is a public byte source. Original account SAS
        // credentials and token services never cross a delivery-host boundary.
        let delivery = if alias.url == asset.url || same_azure {
            delivery_url(alias, ctx)
        } else {
            Ok(alias.url.clone())
        };
        delivery.and_then(|url| {
            fetch(
                url,
                identity.clone(),
                headers.clone(),
                expected,
                max_bytes,
                ctx,
                asset.data_class,
            )
            .map(|response| (response, alias.url.clone()))
        })
    })
}

#[derive(Clone)]
struct Entity {
    header: header::HeaderName,
    value: HeaderValue,
    identity: String,
}
impl Entity {
    fn from_asset_headers(
        asset: &AssetSpec,
        headers: &HeaderMap,
        length: u64,
    ) -> SurfaceResult<Self> {
        let mexico = reqwest::Url::parse(&asset.url).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str() == Some("opentopography.s3.sdsc.edu")
                && url.path().starts_with("/raster/MX19_Inomata/")
        });
        if mexico
            && headers.get(header::ETAG).and_then(|v| v.to_str().ok())
                == Some("\"00000000000000000000000000000000-1\"")
        {
            let mut valid = headers.clone();
            valid.remove(header::ETAG);
            return Self::from_headers(&valid, length);
        }
        Self::from_headers(headers, length)
    }
    fn from_headers(headers: &HeaderMap, length: u64) -> SurfaceResult<Self> {
        if let Some(value) = headers.get(header::ETAG) {
            let text = value.to_str().map_err(|_| failure("invalid LiDAR ETag"))?;
            if text.len() <= 1024 && text.starts_with('"') && text.ends_with('"') {
                return Ok(Self {
                    header: header::IF_MATCH,
                    value: value.clone(),
                    identity: format!("etag:{text}:{length}"),
                });
            }
        }
        if let Some(value) = headers.get(header::LAST_MODIFIED) {
            let text = value
                .to_str()
                .map_err(|_| failure("invalid LiDAR modification date"))?;
            if !text.is_empty() && text.len() <= 128 {
                return Ok(Self {
                    header: header::IF_UNMODIFIED_SINCE,
                    value: value.clone(),
                    identity: format!("modified:{text}:{length}"),
                });
            }
        }
        Err(failure(
            "LiDAR byte-range source lacks a strong ETag or Last-Modified validator",
        ))
    }
    fn matches(&self, asset: &AssetSpec, headers: &HeaderMap, length: u64) -> bool {
        Self::from_asset_headers(asset, headers, length)
            .is_ok_and(|entity| entity.identity == self.identity)
    }
}

fn content_range(headers: &HeaderMap, start: u64, end: u64) -> SurfaceResult<u64> {
    if headers
        .get(header::CONTENT_ENCODING)
        .is_some_and(|encoding| encoding != "identity")
    {
        return Err(failure(
            "compressed transfer encoding cannot address LiDAR byte ranges",
        ));
    }
    let value = headers
        .get(header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| failure("LiDAR range response has no Content-Range"))?;
    let (range, length) = value
        .strip_prefix("bytes ")
        .and_then(|value| value.split_once('/'))
        .ok_or_else(|| failure("invalid LiDAR Content-Range"))?;
    let (first, last) = range
        .split_once('-')
        .ok_or_else(|| failure("invalid LiDAR Content-Range"))?;
    let number = |text: &str| -> Option<u64> {
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()
    };
    let length = number(length)
        .filter(|length| *length > end)
        .ok_or_else(|| failure("invalid LiDAR source length"))?;
    if number(first) != Some(start) || number(last) != Some(end) {
        return Err(failure("LiDAR provider returned a different byte range"));
    }
    Ok(length)
}

/// A seekable immutable entity with one bounded block resident at a time.
/// Seek operations, total network demand and total emitted bytes have independent
/// ceilings, so an adversarial directory cannot induce unbounded cyclic reads.
pub(crate) struct HttpRangeReader {
    asset: AssetSpec,
    context: ReadContext,
    unsigned: String,
    entity: Entity,
    delivery: Option<String>,
    length: u64,
    position: u64,
    block_start: u64,
    block: Vec<u8>,
    requests: usize,
    fetched: u64,
    emitted: u64,
    seeks: usize,
    raster_header_readahead: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RangeRead {
    OnDemand,
    RasterHeader,
    Canonical,
}

impl HttpRangeReader {
    pub(crate) fn open(asset: &AssetSpec, ctx: &ReadContext) -> SurfaceResult<Self> {
        ctx.check()?;
        let unsigned = unsigned_url(&asset.url)?;
        let cache_only = asset
            .mirrors
            .as_ref()
            .is_some_and(|mirrors| !mirrors.iter().any(|mirror| mirror.enabled))
            || download_tracker::current_download_policy().cached_only
            || download_tracker::control_state() == download_tracker::DownloadControlState::Offline;
        if cache_only && let Some((length, entity, first)) = cached_entity_for(asset, &unsigned) {
            return Ok(Self {
                asset: asset.clone(),
                context: ctx.clone(),
                unsigned,
                entity,
                delivery: None,
                length,
                position: 0,
                block_start: 0,
                block: vec![first],
                requests: 0,
                fetched: 0,
                emitted: 0,
                seeks: 0,
                raster_header_readahead: false,
            });
        }
        let mut headers = basic_headers();
        headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-0"));
        let (response, delivery) = fetch_asset_from(
            asset,
            headers,
            reqwest::StatusCode::PARTIAL_CONTENT,
            1,
            ctx,
            None,
        )?;
        let length = content_range(&response.headers, 0, 0)?;
        if response.body.as_slice().len() != 1 {
            return Err(failure("short LiDAR byte-range response"));
        }
        let entity = Entity::from_asset_headers(asset, &response.headers, length)?;
        store_entity(
            asset,
            &unsigned,
            length,
            &response.headers,
            response.body.as_slice()[0],
            ctx,
        );
        Ok(Self {
            asset: asset.clone(),
            context: ctx.clone(),
            unsigned,
            entity,
            delivery: Some(delivery),
            length,
            position: 0,
            block_start: 0,
            block: response.body.as_slice().to_vec(),
            requests: 1,
            fetched: 1,
            emitted: 0,
            seeks: 0,
            raster_header_readahead: false,
        })
    }
    pub(crate) fn len(&self) -> u64 {
        self.length
    }

    /// Large TIFF directories contain dense offset arrays; cache canonical
    /// blocks while parsing them to avoid thousands of tiny network requests.
    pub(crate) fn enable_raster_header_readahead(&mut self) {
        self.raster_header_readahead = true;
    }
    pub(crate) fn identity(&self) -> String {
        format!("{}|{}", self.unsigned, self.entity.identity)
    }

    /// Point prefetch writes stable full blocks even when earlier metadata
    /// reads retained smaller pieces of the same block.
    pub(crate) fn retain_point_blocks(&mut self, offset: u64, size: u64) -> SurfaceResult<()> {
        let end = offset
            .checked_add(size)
            .filter(|end| *end <= self.length)
            .ok_or_else(|| limit("point prefetch range exceeds source"))?;
        if size == 0 {
            return Ok(());
        }
        let saved = self.position;
        let result = (|| {
            let mut position = offset / RANGE_BYTES as u64 * RANGE_BYTES as u64;
            while position < end {
                self.context.check()?;
                self.position = position;
                self.fill(RANGE_BYTES, RangeRead::Canonical)?;
                position = position.saturating_add(RANGE_BYTES as u64);
            }
            Ok(())
        })();
        self.position = saved;
        result
    }

    fn fill(&mut self, requested: usize, mode: RangeRead) -> SurfaceResult<()> {
        self.context.check()?;
        // Frozen COPC plans warm canonical 1 MiB blocks. Prefer those retained
        // blocks even when a decoder subsequently asks for a tiny header/read.
        let canonical_start = self.position / RANGE_BYTES as u64 * RANGE_BYTES as u64;
        let canonical_end = canonical_start
            .saturating_add(RANGE_BYTES as u64 - 1)
            .min(self.length - 1);
        let canonical_key = format!("{}|{canonical_start}-{canonical_end}", self.identity());
        if let Some(bytes) = read_cache_for(
            &self.asset,
            &canonical_key,
            (canonical_end - canonical_start + 1) as usize,
        ) {
            self.block = bytes;
            self.block_start = canonical_start;
            return Ok(());
        }
        // Frozen raster plans retain small compressed strips/tiles as fixed
        // 8 KiB blocks. Header read-ahead also works with these older caches.
        let small_start = self.position / MIN_RANGE_BYTES as u64 * MIN_RANGE_BYTES as u64;
        let small_end = small_start
            .saturating_add(MIN_RANGE_BYTES as u64 - 1)
            .min(self.length - 1);
        let small_key = format!("{}|{small_start}-{small_end}", self.identity());
        if mode != RangeRead::Canonical
            && let Some(bytes) = read_cache_for(
                &self.asset,
                &small_key,
                (small_end - small_start + 1) as usize,
            )
        {
            self.block = bytes;
            self.block_start = small_start;
            return Ok(());
        }
        let canonical = mode != RangeRead::OnDemand;
        let start = if canonical {
            canonical_start
        } else {
            small_start
        };
        let wanted = if canonical {
            RANGE_BYTES
        } else {
            requested
                .saturating_add((self.position - start) as usize)
                .clamp(MIN_RANGE_BYTES, RANGE_BYTES)
        };
        let end = start.saturating_add(wanted as u64 - 1).min(self.length - 1);
        let size = (end - start + 1) as usize;
        // Charge the worst-case enabled alias attempts before any transport
        // work, including a short or failed body followed by mirror failover.
        let attempts = self.asset.mirrors.as_ref().map_or(1, |mirrors| {
            mirrors
                .iter()
                .filter(|mirror| mirror.enabled)
                .count()
                .max(1)
        });
        self.requests = self.requests.saturating_add(attempts);
        self.fetched = self
            .fetched
            .saturating_add((size as u64).saturating_mul(attempts as u64));
        if self.requests > MAX_REQUESTS || self.fetched > MAX_FETCHED_BYTES {
            return Err(limit("LiDAR byte-range request budget exceeded"));
        }
        let key = format!("{}|{start}-{end}", self.identity());
        if let Some(bytes) = read_cache_for(&self.asset, &key, size) {
            self.block = bytes;
            self.block_start = start;
            return Ok(());
        }
        let mut headers = basic_headers();
        headers.insert(
            header::RANGE,
            HeaderValue::from_str(&format!("bytes={start}-{end}"))
                .map_err(|_| failure("invalid LiDAR range"))?,
        );
        headers.insert(self.entity.header.clone(), self.entity.value.clone());
        let (response, delivery) = fetch_asset_from(
            &self.asset,
            headers,
            reqwest::StatusCode::PARTIAL_CONTENT,
            size,
            &self.context,
            self.delivery.as_deref(),
        )
        .map_err(|error| {
            SurfaceError::new(
                error.code,
                format!("{} (byte range {start}-{end})", error.detail),
            )
        })?;
        let length = content_range(&response.headers, start, end)?;
        if length != self.length || !self.entity.matches(&self.asset, &response.headers, length) {
            return Err(failure(
                "LiDAR source entity changed during byte-range acquisition",
            ));
        }
        if response.body.as_slice().len() != size {
            return Err(failure("short LiDAR byte-range response"));
        }
        self.context.check()?;
        self.delivery = Some(delivery);
        write_cache_for(&self.asset, &key, response.body.as_slice(), &self.context);
        self.block.clear();
        self.block
            .try_reserve_exact(size)
            .map_err(|_| limit("could not allocate LiDAR range buffer"))?;
        self.block.extend_from_slice(response.body.as_slice());
        self.block_start = start;
        Ok(())
    }
}
impl Read for HttpRangeReader {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        self.context.check().map_err(std::io::Error::other)?;
        if output.is_empty() || self.position == self.length {
            return Ok(0);
        }
        if self.position < self.block_start
            || self.position >= self.block_start + self.block.len() as u64
        {
            let mode = if self.raster_header_readahead {
                RangeRead::RasterHeader
            } else {
                RangeRead::OnDemand
            };
            self.fill(output.len(), mode)
                .map_err(std::io::Error::other)?;
        }
        let offset = (self.position - self.block_start) as usize;
        let count = output.len().min(self.block.len() - offset);
        self.emitted = self.emitted.saturating_add(count as u64);
        if self.emitted > MAX_FETCHED_BYTES {
            return Err(std::io::Error::other(limit(
                "LiDAR repeated-read budget exceeded",
            )));
        }
        output[..count].copy_from_slice(&self.block[offset..offset + count]);
        self.position += count as u64;
        Ok(count)
    }
}
impl Seek for HttpRangeReader {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        self.context.check().map_err(std::io::Error::other)?;
        self.seeks = self.seeks.saturating_add(1);
        if self.seeks > MAX_REQUESTS {
            return Err(std::io::Error::other(limit("LiDAR seek budget exceeded")));
        }
        let next = match from {
            SeekFrom::Start(value) => i128::from(value),
            SeekFrom::End(value) => i128::from(self.length) + i128::from(value),
            SeekFrom::Current(value) => i128::from(self.position) + i128::from(value),
        };
        if next < 0 || next > i128::from(self.length) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "LiDAR seek exceeds source bounds",
            ));
        }
        self.position = next as u64;
        Ok(self.position)
    }
}

fn cache_path(key: &str) -> Option<PathBuf> {
    Some(
        cache::Store::Tiles
            .path()?
            .join("remote-ranges-v1")
            .join(format!("{}.bin", hash(key.as_bytes()))),
    )
}

fn cache_path_for(asset: &AssetSpec, key: &str) -> Option<PathBuf> {
    match asset.data_class {
        super::RemoteDataClass::Lidar => cache_path(key),
        super::RemoteDataClass::Terrain | super::RemoteDataClass::LandCover => Some(
            asset
                .cache_root
                .as_ref()?
                .join("remote-ranges-v1")
                .join(format!("{}.bin", hash(key.as_bytes()))),
        ),
    }
}

fn store_entity(
    asset: &AssetSpec,
    unsigned: &str,
    length: u64,
    headers: &HeaderMap,
    first: u8,
    context: &ReadContext,
) {
    let value = serde_json::json!({"length":length,"etag":headers.get(header::ETAG).and_then(|value|value.to_str().ok()),"modified":headers.get(header::LAST_MODIFIED).and_then(|value|value.to_str().ok()),"first":first});
    if let Ok(bytes) = serde_json::to_vec(&value)
        && bytes.len() <= 4096
    {
        write_cache_for(asset, &format!("entity|{unsigned}"), &bytes, context);
    }
}
fn cached_entity_for(asset: &AssetSpec, unsigned: &str) -> Option<(u64, Entity, u8)> {
    let key = format!("entity|{unsigned}");
    let path = cache_path_for(asset, &key)?;
    let length = std::fs::metadata(path)
        .ok()?
        .len()
        .checked_sub(CACHE_HEADER_BYTES as u64)?;
    if length > 4096 {
        return None;
    }
    let bytes = read_cache_for(asset, &key, length as usize)?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let length = value.get("length")?.as_u64()?;
    if length == 0 {
        return None;
    }
    let first = u8::try_from(value.get("first")?.as_u64()?).ok()?;
    let mut headers = HeaderMap::new();
    if let Some(etag) = value.get("etag").and_then(serde_json::Value::as_str) {
        headers.insert(header::ETAG, HeaderValue::from_str(etag).ok()?);
    }
    if let Some(modified) = value.get("modified").and_then(serde_json::Value::as_str) {
        headers.insert(header::LAST_MODIFIED, HeaderValue::from_str(modified).ok()?);
    }
    Some((
        length,
        Entity::from_asset_headers(asset, &headers, length).ok()?,
        first,
    ))
}

/// Checks frozen-plan canonical blocks without contacting the provider. Every
/// candidate is size- and digest-validated, so corruption remains a cache miss.
pub(crate) fn range_cached(identity: &str, length: u64, offset: u64, size: u64) -> bool {
    range_cached_blocks(identity, length, offset, size, RANGE_BYTES as u64)
}

/// Raster plans use the minimum 8 KiB transport block rather than inflating
/// each compressed tile dependency to a 1 MiB point-cloud block.
pub(crate) fn range_cached_small(identity: &str, length: u64, offset: u64, size: u64) -> bool {
    range_cached_blocks(identity, length, offset, size, MIN_RANGE_BYTES as u64)
}

fn range_cached_blocks(
    identity: &str,
    length: u64,
    offset: u64,
    size: u64,
    block_size: u64,
) -> bool {
    range_cached_blocks_for(
        &AssetSpec::new(""),
        identity,
        length,
        offset,
        size,
        block_size,
    )
}

fn range_cached_blocks_for(
    asset: &AssetSpec,
    identity: &str,
    length: u64,
    offset: u64,
    size: u64,
    block_size: u64,
) -> bool {
    let Some(end) = offset.checked_add(size).filter(|end| *end <= length) else {
        return false;
    };
    if size == 0 {
        return true;
    }
    if size > MAX_FETCHED_BYTES || length == 0 {
        return false;
    }
    let mut start = offset / block_size * block_size;
    while start < end {
        let last = start.saturating_add(block_size - 1).min(length - 1);
        let key = format!("{identity}|{start}-{last}");
        if read_cache_for(asset, &key, (last - start + 1) as usize).is_none()
            && !(block_size == MIN_RANGE_BYTES as u64
                && range_cached_blocks_for(
                    asset,
                    identity,
                    length,
                    start,
                    last - start + 1,
                    RANGE_BYTES as u64,
                ))
        {
            return false;
        }
        start = last + 1;
    }
    true
}
fn read_cache_for(asset: &AssetSpec, key: &str, expected: usize) -> Option<Vec<u8>> {
    let path = cache_path_for(asset, key)?;
    let mut file = std::fs::File::open(&path).ok()?;
    let _lease = crate::engine::disk_cache::CacheLease::acquire(path.clone());
    if file.metadata().ok()?.len() != (expected + CACHE_HEADER_BYTES) as u64 {
        return None;
    }
    let mut header = [0; CACHE_HEADER_BYTES];
    file.read_exact(&mut header).ok()?;
    if &header[..8] != b"RCRANGE1" {
        return None;
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(expected).ok()?;
    bytes.resize(expected, 0);
    file.read_exact(&mut bytes).ok()?;
    if Sha256::digest(&bytes).as_slice() != &header[8..] {
        return None;
    }
    crate::engine::disk_cache::touch(&path);
    Some(bytes)
}
fn write_cache_for(asset: &AssetSpec, key: &str, bytes: &[u8], context: &ReadContext) {
    use std::io::Write;
    let Some(path) = cache_path_for(asset, key) else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    let category = match asset.data_class {
        super::RemoteDataClass::Lidar => crate::engine::disk_cache::CacheCategory::PointClouds,
        super::RemoteDataClass::Terrain => crate::engine::disk_cache::CacheCategory::Terrain,
        super::RemoteDataClass::LandCover => crate::engine::disk_cache::CacheCategory::LandCover,
    };
    let Ok(_reservation) = crate::engine::disk_cache::reserve_storage(
        category,
        &path,
        (bytes.len() + CACHE_HEADER_BYTES) as u64,
        || context.check().is_ok(),
    ) else {
        return;
    };
    let publish = || -> std::io::Result<()> {
        std::fs::create_dir_all(parent)?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(b"RCRANGE1")?;
        temporary.write_all(&Sha256::digest(bytes))?;
        temporary.write_all(bytes)?;
        temporary.as_file_mut().sync_all()?;
        context.check().map_err(std::io::Error::other)?;
        let _mutation = crate::engine::disk_cache::mutation_guard(&path);
        temporary.persist(&path).map_err(|error| error.error)?;
        crate::engine::disk_cache::note_file_written(
            &path,
            (bytes.len() + CACHE_HEADER_BYTES) as u64,
        );
        Ok(())
    };
    let _ = publish();
}

struct Token {
    value: String,
    expires: Instant,
}
static TOKENS: LazyLock<Mutex<HashMap<String, Token>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn token_endpoint(asset: &AssetSpec) -> SurfaceResult<Option<String>> {
    if let Some(endpoint) = &asset.token_url {
        unsigned_url(endpoint)?;
        return Ok(Some(endpoint.clone()));
    }
    if asset.public_azure {
        return Ok(None);
    }
    let url = reqwest::Url::parse(&asset.url).map_err(|_| failure("invalid LiDAR source URL"))?;
    let Some(account) = url
        .host_str()
        .and_then(|host| host.strip_suffix(".blob.core.windows.net"))
    else {
        return Ok(None);
    };
    let container = url
        .path_segments()
        .and_then(|mut parts| parts.next())
        .unwrap_or("");
    if account.is_empty()
        || container.is_empty()
        || !account.bytes().all(|byte| byte.is_ascii_alphanumeric())
        || !container
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(failure("invalid Azure LiDAR storage account or container"));
    }
    Ok(Some(format!(
        "https://planetarycomputer.microsoft.com/api/sas/v1/token/{account}/{container}"
    )))
}

fn delivery_url(asset: &AssetSpec, ctx: &ReadContext) -> SurfaceResult<String> {
    ctx.check()?;
    let Some(endpoint) = token_endpoint(asset)? else {
        return Ok(asset.url.clone());
    };
    let cache_key = hash(endpoint.as_bytes());
    let cached = TOKENS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&cache_key)
        .filter(|token| token.expires > Instant::now())
        .map(|token| token.value.clone());
    let token = if let Some(token) = cached {
        token
    } else {
        let response = fetch(
            endpoint.clone(),
            unsigned_url(&endpoint)?,
            basic_headers(),
            reqwest::StatusCode::OK,
            MAX_TOKEN_BYTES,
            ctx,
            asset.data_class,
        )?;
        let document: serde_json::Value = serde_json::from_slice(response.body.as_slice())
            .map_err(|_| failure("anonymous Microsoft SAS endpoint returned invalid JSON"))?;
        let token = document
            .get("token")
            .and_then(serde_json::Value::as_str)
            .filter(|token| !token.is_empty() && token.len() <= MAX_TOKEN_BYTES)
            .ok_or_else(|| failure("anonymous Microsoft SAS endpoint returned no usable token"))?
            .trim_start_matches('?')
            .to_string();
        let query = reqwest::Url::parse(&format!("https://localhost/?{token}"))
            .map_err(|_| failure("invalid anonymous Microsoft SAS token"))?;
        let expiry = document
            .get("msft:expiry")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                query
                    .query_pairs()
                    .find(|(key, _)| key == "se")
                    .map(|(_, value)| value.into_owned())
            });
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let ttl = expiry
            .as_deref()
            .and_then(utc_timestamp)
            .map(|expiry| expiry.saturating_sub(now).saturating_sub(30))
            .unwrap_or(30)
            .min(300);
        if ttl == 0 {
            return Err(failure(
                "anonymous Microsoft SAS token is expired or about to expire",
            ));
        }
        let mut tokens = TOKENS.lock().unwrap_or_else(|e| e.into_inner());
        tokens.retain(|_, token| token.expires > Instant::now());
        if tokens.len() >= MAX_FLIGHTS {
            tokens.clear();
        }
        tokens.insert(
            cache_key,
            Token {
                value: token.clone(),
                expires: Instant::now() + Duration::from_secs(ttl),
            },
        );
        token
    };
    let mut url = reqwest::Url::parse(&unsigned_url(&asset.url)?)
        .map_err(|_| failure("invalid Azure LiDAR URL"))?;
    let query = url.query().map(str::to_string);
    url.set_query(Some(&match query {
        Some(query) => format!("{query}&{token}"),
        None => token,
    }));
    Ok(url.into())
}

/// SAS v1 uses UTC RFC3339 dates. Parse its bounded Gregorian UTC form without
/// introducing a general datetime dependency into the transport.
fn utc_timestamp(text: &str) -> Option<u64> {
    if text.len() < 20 || text.len() > 32 || !text.is_ascii() || !text.ends_with('Z') {
        return None;
    }
    let bytes = text.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    if text.len() > 20
        && (text.len() < 22
            || bytes[19] != b'.'
            || !bytes[20..text.len() - 1].iter().all(u8::is_ascii_digit))
    {
        return None;
    }
    if [
        &text[..4],
        &text[5..7],
        &text[8..10],
        &text[11..13],
        &text[14..16],
        &text[17..19],
    ]
    .iter()
    .any(|part| !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    let year: i64 = text[..4].parse().ok()?;
    let month: i64 = text[5..7].parse().ok()?;
    let day: i64 = text[8..10].parse().ok()?;
    let hour: i64 = text[11..13].parse().ok()?;
    let minute: i64 = text[14..16].parse().ok()?;
    let second: i64 = text[17..19].parse().ok()?;
    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if day < 1 || day > days_in_month[(month - 1) as usize] {
        return None;
    }
    let adjusted = year - i64::from(month <= 2);
    let era = adjusted / 400;
    let year_of_era = adjusted - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let days = era * 146097 + year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year
        - 719468;
    u64::try_from(days * 86400 + hour * 3600 + minute * 60 + second).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct State(download_tracker::DownloadControlState);
    impl State {
        fn running() -> Self {
            let previous = Self(download_tracker::control_state());
            download_tracker::resume_all();
            previous
        }
    }
    impl Drop for State {
        fn drop(&mut self) {
            match self.0 {
                download_tracker::DownloadControlState::Running => download_tracker::resume_all(),
                download_tracker::DownloadControlState::Paused => {
                    download_tracker::resume_all();
                    download_tracker::pause_all();
                }
                download_tracker::DownloadControlState::Offline => {
                    download_tracker::set_offline(true)
                }
            }
        }
    }
    struct Server {
        url: String,
        count: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        worker: Option<std::thread::JoinHandle<()>>,
    }
    impl Server {
        fn new(reply: impl Fn(&str, usize) -> Vec<u8> + Send + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}/asset", listener.local_addr().unwrap());
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = stop.clone();
            let count = Arc::new(AtomicUsize::new(0));
            let worker_count = count.clone();
            let worker = std::thread::spawn(move || {
                while !worker_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            stream
                                .set_read_timeout(Some(Duration::from_secs(1)))
                                .unwrap();
                            stream
                                .set_write_timeout(Some(Duration::from_secs(1)))
                                .unwrap();
                            let mut request = Vec::new();
                            let mut chunk = [0; 1024];
                            while request.len() < 16 * 1024
                                && !request.windows(4).any(|bytes| bytes == b"\r\n\r\n")
                            {
                                match stream.read(&mut chunk) {
                                    Ok(0) | Err(_) => break,
                                    Ok(count) => request.extend_from_slice(&chunk[..count]),
                                }
                            }
                            if let Some(header_end) =
                                request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                            {
                                let content_length =
                                    String::from_utf8_lossy(&request[..header_end])
                                        .lines()
                                        .find_map(|line| {
                                            line.to_ascii_lowercase()
                                                .strip_prefix("content-length:")
                                                .and_then(|length| {
                                                    length.trim().parse::<usize>().ok()
                                                })
                                        })
                                        .unwrap_or(0);
                                let expected = (header_end + 4)
                                    .saturating_add(content_length)
                                    .min(16 * 1024);
                                while request.len() < expected {
                                    match stream.read(&mut chunk) {
                                        Ok(0) | Err(_) => break,
                                        Ok(count) => request.extend_from_slice(&chunk[..count]),
                                    }
                                }
                            }
                            let index = worker_count.fetch_add(1, Ordering::AcqRel);
                            let response = reply(&String::from_utf8_lossy(&request), index);
                            let _ = stream.write_all(&response);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2))
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                url,
                count,
                stop,
                worker: Some(worker),
            }
        }
        fn asset(&self) -> AssetSpec {
            AssetSpec::new(&self.url)
        }
    }
    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.worker.take().unwrap().join().unwrap();
        }
    }
    fn context() -> ReadContext {
        ReadContext {
            resolution_m: None,
            cancel: Arc::new(AtomicBool::new(false)),
            generation: download_tracker::cancel_all_generation(),
            bounds: crate::engine::lidar::net::world_bounds(),
        }
    }
    fn ranged(request: &str, _: usize) -> Vec<u8> {
        range_reply(request, "\"entity-one\"", 64 * 1024)
    }
    fn range_reply(request: &str, entity: &str, length: u64) -> Vec<u8> {
        let lower = request.to_ascii_lowercase();
        let value = lower
            .lines()
            .find_map(|line| line.strip_prefix("range: bytes="))
            .unwrap()
            .trim();
        let (start, end) = value.split_once('-').unwrap();
        let start: u64 = start.parse().unwrap();
        let end: u64 = end.parse().unwrap();
        assert!(end < length);
        let mut response = format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{length}\r\nETag: {entity}\r\nConnection: close\r\n\r\n", end - start + 1).into_bytes();
        response.extend((start..=end).map(|index| (index % 251) as u8));
        response
    }

    #[test]
    fn range_reads_validate_entity_and_bound_header_probes() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let server = Server::new(|request, index| {
            if index > 0 {
                assert!(
                    request
                        .to_ascii_lowercase()
                        .contains("if-match: \"entity-one\"")
                );
            }
            ranged(request, index)
        });
        let mut reader = HttpRangeReader::open(&server.asset(), &context()).unwrap();
        assert_eq!(reader.len(), 64 * 1024);
        assert!(reader.identity().contains("entity-one"));
        let mut header = [0; 589];
        reader.read_exact(&mut header).unwrap();
        assert_eq!(header, std::array::from_fn(|index| (index % 251) as u8));
        assert_eq!(reader.block.len(), MIN_RANGE_BYTES);
        reader.seek(SeekFrom::End(-32)).unwrap();
        let mut tail = [0; 32];
        reader.read_exact(&mut tail).unwrap();
        assert_eq!(tail[0], ((64 * 1024 - 32) % 251) as u8);
        assert!(reader.seek(SeekFrom::End(1)).is_err());
        assert_eq!(server.count.load(Ordering::Acquire), 3);
    }

    #[test]
    fn raster_header_readahead_reuses_bounded_canonical_block() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        let _state = State::running();
        let server =
            Server::new(|request, _| range_reply(request, "\"entity-one\"", 2 * 1024 * 1024));
        let mut reader = HttpRangeReader::open(&server.asset(), &context()).unwrap();
        reader.enable_raster_header_readahead();
        for offset in [1, 8193, 65537, 524289] {
            reader.seek(SeekFrom::Start(offset)).unwrap();
            let mut b = [0];
            reader.read_exact(&mut b).unwrap();
            assert_eq!(b[0], (offset % 251) as u8);
        }
        assert_eq!(server.count.load(Ordering::Acquire), 2);
        assert!(range_cached_small(
            &reader.identity(),
            reader.len(),
            8192,
            8192
        ));
    }

    #[test]
    fn raster_header_readahead_reads_legacy_small_blocks_offline() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        let _state = State::running();
        let server = Server::new(|request, _| range_reply(request, "\"entity\"", 2 * 1024 * 1024));
        let asset = server.asset();
        let ctx = context();
        let offset = 8193;
        let mut reader = HttpRangeReader::open(&asset, &ctx).unwrap();
        reader.seek(SeekFrom::Start(offset)).unwrap();
        reader.read_exact(&mut [0]).unwrap();
        drop(reader);

        download_tracker::set_offline(true);
        let mut reader = HttpRangeReader::open(&asset, &ctx).unwrap();
        reader.enable_raster_header_readahead();
        reader.seek(SeekFrom::Start(offset)).unwrap();
        let mut byte = [0];
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [(offset % 251) as u8]);
        assert_eq!(server.count.load(Ordering::Acquire), 2);
    }

    #[test]
    fn ranges_refuse_ignored_wrong_short_and_mutated_responses() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let ignored =
            Server::new(|_, _| b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n".to_vec());
        let error = HttpRangeReader::open(&ignored.asset(), &context())
            .err()
            .unwrap();
        assert!(error.detail.contains("ignored"), "{error}");
        let wrong = Server::new(|_, _| {
            b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 1-1/20\r\nETag: \"x\"\r\n\r\nx".to_vec()
        });
        assert!(HttpRangeReader::open(&wrong.asset(), &context()).is_err());
        let short = Server::new(|_, _| {
            b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/20\r\nETag: \"x\"\r\n\r\n".to_vec()
        });
        assert!(HttpRangeReader::open(&short.asset(), &context()).is_err());
        let mutation = Server::new(|request, index| {
            range_reply(
                request,
                if index == 0 { "\"one\"" } else { "\"two\"" },
                64 * 1024,
            )
        });
        let mut reader = HttpRangeReader::open(&mutation.asset(), &context()).unwrap();
        reader.seek(SeekFrom::Start(2)).unwrap();
        assert!(
            reader
                .read(&mut [0; 16])
                .unwrap_err()
                .to_string()
                .contains("changed")
        );
    }

    #[test]
    fn persistent_ranges_detect_corruption_and_refetch() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let directory = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(directory.path());
        let server = Server::new(ranged);
        let ctx = context();
        let asset = server.asset();
        let mut reader = HttpRangeReader::open(&asset, &ctx).unwrap();
        reader.seek(SeekFrom::Start(2)).unwrap();
        reader.read_exact(&mut [0; 16]).unwrap();
        let key = format!("{}|0-{}", reader.identity(), MIN_RANGE_BYTES - 1);
        let path = cache_path(&key).unwrap();
        let saved = std::fs::read(&path).unwrap();
        let mut second = HttpRangeReader::open(&asset, &ctx).unwrap();
        second.seek(SeekFrom::Start(2)).unwrap();
        second.read_exact(&mut [0; 16]).unwrap();
        assert_eq!(
            server.count.load(Ordering::Acquire),
            3,
            "warm immutable range should be a cache hit"
        );
        let mut corrupt = saved;
        corrupt[CACHE_HEADER_BYTES + 5] ^= 1;
        std::fs::write(path, corrupt).unwrap();
        let mut third = HttpRangeReader::open(&asset, &ctx).unwrap();
        third.seek(SeekFrom::Start(2)).unwrap();
        let mut output = [0; 16];
        third.read_exact(&mut output).unwrap();
        assert_eq!(output[0], 2);
        assert_eq!(server.count.load(Ordering::Acquire), 5);
    }

    #[test]
    fn small_frozen_raster_blocks_remain_reusable_for_larger_decoder_reads_offline() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let directory = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(directory.path());
        let server = Server::new(ranged);
        let ctx = context();
        let mut reader = HttpRangeReader::open(&server.asset(), &ctx).unwrap();
        let identity = reader.identity();
        reader
            .seek(SeekFrom::Start(MIN_RANGE_BYTES as u64))
            .unwrap();
        reader.read_exact(&mut vec![0; MIN_RANGE_BYTES]).unwrap();
        assert!(range_cached_small(
            &identity,
            reader.len(),
            MIN_RANGE_BYTES as u64,
            MIN_RANGE_BYTES as u64
        ));
        assert!(!range_cached(
            &identity,
            reader.len(),
            MIN_RANGE_BYTES as u64,
            MIN_RANGE_BYTES as u64
        ));
        download_tracker::set_offline(true);
        let mut warm = HttpRangeReader::open(&server.asset(), &ctx).unwrap();
        warm.seek(SeekFrom::Start(MIN_RANGE_BYTES as u64)).unwrap();
        let mut larger = vec![0; MIN_RANGE_BYTES * 2];
        let count = warm.read(&mut larger).unwrap();
        assert_eq!(count, MIN_RANGE_BYTES);
        assert_eq!(larger[0], (MIN_RANGE_BYTES % 251) as u8);
        assert_eq!(server.count.load(Ordering::Acquire), 2);
    }

    #[test]
    fn terrain_and_landcover_ranges_use_distinct_roots_and_survive_offline() {
        use super::super::RemoteDataClass;
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let directory = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(&directory.path().join("lidar"));
        let terrain_root = directory.path().join("terrain").join("gedtm30");
        let cover_root = directory.path().join("landcover");
        let server = Server::new(ranged);
        let ctx = context();
        let terrain = server
            .asset()
            .with_data_class(RemoteDataClass::Terrain)
            .with_cache_root(terrain_root.clone());
        let cover = server
            .asset()
            .with_data_class(RemoteDataClass::LandCover)
            .with_cache_root(cover_root.clone());
        for asset in [&terrain, &cover] {
            let mut reader = HttpRangeReader::open(asset, &ctx).unwrap();
            reader.seek(SeekFrom::Start(2)).unwrap();
            reader.read_exact(&mut [0; 16]).unwrap();
            let key = format!("{}|0-{}", reader.identity(), MIN_RANGE_BYTES - 1);
            let path = cache_path_for(asset, &key).unwrap();
            assert!(path.exists(), "missing cached range {path:?}");
            assert!(path.starts_with(asset.cache_root.as_ref().unwrap()));
        }
        assert_ne!(terrain_root, cover_root);
        let count = server.count.load(Ordering::Acquire);
        download_tracker::set_offline(true);
        for asset in [&terrain, &cover] {
            let mut reader = HttpRangeReader::open(asset, &ctx).unwrap();
            reader.seek(SeekFrom::Start(2)).unwrap();
            let mut bytes = [0; 16];
            reader.read_exact(&mut bytes).unwrap();
            assert_eq!(bytes[0], 2);
        }
        assert_eq!(server.count.load(Ordering::Acquire), count);
        std::fs::remove_dir_all(cover_root.join("remote-ranges-v1")).unwrap();
        assert!(HttpRangeReader::open(&cover, &ctx).is_err());
        assert!(HttpRangeReader::open(&terrain, &ctx).is_ok());
    }

    #[test]
    fn canceled_offline_and_stale_readers_send_no_request() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let server = Server::new(ranged);
        let canceled = context();
        canceled.cancel.store(true, Ordering::Release);
        assert_eq!(
            HttpRangeReader::open(&server.asset(), &canceled)
                .err()
                .unwrap()
                .code,
            SurfaceErrorCode::Canceled
        );
        download_tracker::set_offline(true);
        assert_eq!(
            HttpRangeReader::open(&server.asset(), &context())
                .err()
                .unwrap()
                .code,
            SurfaceErrorCode::DownloadsOffline
        );
        download_tracker::resume_all();
        let stale = context();
        download_tracker::cancel_all();
        assert_eq!(
            HttpRangeReader::open(&server.asset(), &stale)
                .err()
                .unwrap()
                .code,
            SurfaceErrorCode::Canceled
        );
        assert_eq!(server.count.load(Ordering::Acquire), 0);
    }

    #[test]
    fn silent_headers_cancel_promptly_and_shared_interest_survives_one_caller() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let release = Arc::new(AtomicBool::new(false));
        let worker_release = release.clone();
        let server = Server::new(move |request, index| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !worker_release.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            ranged(request, index)
        });
        let first = context();
        let second = context();
        let asset = server.asset();
        let (sender, receiver) = std::sync::mpsc::channel();
        let first_worker = first.clone();
        let first_asset = asset.clone();
        let first_sender = sender.clone();
        let worker_one = std::thread::spawn(move || {
            first_sender
                .send(HttpRangeReader::open(&first_asset, &first_worker).map(|reader| reader.len()))
                .unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while server.count.load(Ordering::Acquire) == 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        let worker_two = std::thread::spawn(move || {
            sender
                .send(HttpRangeReader::open(&asset, &second).map(|reader| reader.len()))
                .unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let joined = FLIGHTS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .any(|flight| {
                    flight
                        .consumers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .len()
                        == 2
                });
            if joined {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        first.cancel.store(true, Ordering::Release);
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .unwrap_err()
                .code,
            SurfaceErrorCode::Canceled
        );
        assert!(!release.load(Ordering::Acquire));
        release.store(true, Ordering::Release);
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap(),
            64 * 1024
        );
        worker_one.join().unwrap();
        worker_two.join().unwrap();
        assert_eq!(server.count.load(Ordering::Acquire), 1);
    }

    #[test]
    fn mexico_placeholder_etag_uses_last_modified_only_for_published_rasters() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ETAG,
            HeaderValue::from_static("\"00000000000000000000000000000000-1\""),
        );
        headers.insert(
            header::LAST_MODIFIED,
            HeaderValue::from_static("Mon, 30 May 2022 22:15:20 GMT"),
        );
        let asset = AssetSpec::new(
            "https://opentopography.s3.sdsc.edu/raster/MX19_Inomata/MX19_Inomata_be/tile.tif",
        );
        let entity = Entity::from_asset_headers(&asset, &headers, 100).unwrap();
        assert_eq!(entity.header, header::IF_UNMODIFIED_SINCE);
        assert!(entity.matches(&asset, &headers, 100));
        headers.insert(
            header::LAST_MODIFIED,
            HeaderValue::from_static("Tue, 31 May 2022 22:15:20 GMT"),
        );
        assert!(!entity.matches(&asset, &headers, 100));
        let other = AssetSpec::new("https://example.test/tile.tif");
        assert_eq!(
            Entity::from_asset_headers(&other, &headers, 100)
                .unwrap()
                .header,
            header::IF_MATCH
        );
        headers.remove(header::LAST_MODIFIED);
        assert!(Entity::from_asset_headers(&asset, &headers, 100).is_err());
    }

    #[test]
    fn validators_credentials_and_sas_dates_have_stable_identities() {
        assert_eq!(
            unsigned_url("https://example.test/a?bbox=1%2C2&sig=secret&se=expiry#fragment")
                .unwrap(),
            "https://example.test/a?bbox=1%2C2"
        );
        assert!(unsigned_url("https://name:secret@example.test/a").is_err());
        let mut headers = HeaderMap::new();
        headers.insert(header::ETAG, HeaderValue::from_static("W/\"weak\""));
        assert!(Entity::from_headers(&headers, 100).is_err());
        headers.insert(
            header::LAST_MODIFIED,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        assert!(Entity::from_headers(&headers, 100).is_ok());
        assert_eq!(utc_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(utc_timestamp("2000-01-01T00:00:00.000Z"), Some(946684800));
        assert!(utc_timestamp("2026-02-30T00:00:00Z").is_none());
        assert!(utc_timestamp("2026-01-01T-1:00:00Z").is_none());
        let azure =
            AssetSpec::new("https://account.blob.core.windows.net/container/asset.copc.laz");
        assert_eq!(
            token_endpoint(&azure).unwrap().unwrap(),
            "https://planetarycomputer.microsoft.com/api/sas/v1/token/account/container"
        );
    }

    #[test]
    fn explicitly_public_azure_assets_do_not_use_planetary_computer_sas() {
        let mut asset = AssetSpec::new("https://public.blob.core.windows.net/cogs/terrain.tif");
        asset.public_azure = true;
        assert!(token_endpoint(&asset).unwrap().is_none());
        asset.public_azure = false;
        assert!(token_endpoint(&asset).unwrap().is_some());
    }

    #[test]
    fn range_transfer_classification_is_explicit_and_defaults_to_lidar() {
        use super::super::RemoteDataClass;
        let legacy: AssetSpec =
            serde_json::from_str(r#"{"url":"https://example.test/a.tif"}"#).unwrap();
        assert_eq!(legacy.data_class, RemoteDataClass::Lidar);
        assert_eq!(legacy.data_class.tracker_type(), "LiDAR source");
        let terrain = legacy.clone().with_data_class(RemoteDataClass::Terrain);
        let cover = legacy.with_data_class(RemoteDataClass::LandCover);
        assert_eq!(terrain.data_class.tracker_type(), "GEDTM-30");
        assert_eq!(cover.data_class.tracker_type(), "LandCover");
        let authored: AssetSpec = serde_json::from_str(r#"{"url":"https://example.test/a.tif","data_class":"Terrain","cache_root":"C:\\arbitrary"}"#).unwrap();
        assert!(authored.cache_root.is_none());
    }

    #[test]
    fn concurrent_metadata_cursor_tokens_never_share_a_response() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let release = Arc::new(AtomicBool::new(false));
        let server_release = release.clone();
        let server = Server::new(move |request, index| {
            if index == 0 {
                while !server_release.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            let body = if request.lines().next().unwrap().contains("token=one") {
                br#"{"page":1}"#.as_slice()
            } else {
                br#"{"page":2}"#.as_slice()
            };
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            response.extend_from_slice(body);
            response
        });
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let workers: Vec<_> = ["one", "two"]
            .into_iter()
            .map(|token| {
                let url = format!("{}?token={token}", server.url);
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    get_json(&url, &context())
                })
            })
            .collect();
        barrier.wait();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let flights = FLIGHTS.lock().unwrap_or_else(|e| e.into_inner());
            let joined = flights.len() >= 2
                || flights.values().any(|flight| {
                    flight
                        .consumers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .len()
                        >= 2
                });
            drop(flights);
            if joined || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        release.store(true, Ordering::Release);
        let pages: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap().unwrap()["page"].clone())
            .collect();
        assert_eq!(pages, vec![serde_json::json!(1), serde_json::json!(2)]);
        assert_eq!(server.count.load(Ordering::Acquire), 2);
    }

    #[test]
    fn anonymous_sas_is_transient_and_absent_from_entity_identity() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let token_server = Server::new(|_, _| {
            let body = br#"{"token":"sig=hidden-signature&se=2099-01-01T00%3A00%3A00Z","msft:expiry":"2099-01-01T00:00:00Z"}"#;
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            response.extend_from_slice(body);
            response
        });
        let asset_server = Server::new(|request, index| {
            assert!(
                request
                    .lines()
                    .next()
                    .unwrap()
                    .contains("sig=hidden-signature")
            );
            ranged(request, index)
        });
        let mut asset = asset_server.asset();
        asset.token_url = Some(token_server.url.clone());
        let first = HttpRangeReader::open(&asset, &context()).unwrap();
        let second = HttpRangeReader::open(&asset, &context()).unwrap();
        assert_eq!(first.identity(), second.identity());
        assert!(!first.identity().contains("hidden-signature"));
        assert_eq!(token_server.count.load(Ordering::Acquire), 1);
        TOKENS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&hash(token_server.url.as_bytes()))
            .unwrap()
            .expires = Instant::now();
        HttpRangeReader::open(&asset, &context()).unwrap();
        assert_eq!(token_server.count.load(Ordering::Acquire), 2);
    }

    #[test]
    fn cyclic_seek_and_request_budgets_fail_without_more_network() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let server = Server::new(ranged);
        let mut reader = HttpRangeReader::open(&server.asset(), &context()).unwrap();
        reader.seeks = MAX_REQUESTS;
        assert!(
            reader
                .seek(SeekFrom::Start(2))
                .unwrap_err()
                .to_string()
                .contains("seek budget")
        );
        reader.position = 2;
        reader.requests = MAX_REQUESTS;
        assert!(
            reader
                .read(&mut [0; 8])
                .unwrap_err()
                .to_string()
                .contains("request budget")
        );
        assert_eq!(server.count.load(Ordering::Acquire), 1);
    }

    #[test]
    fn catalog_get_json_and_post_json_and_form_use_controlled_requests() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let server = Server::new(|request, index| {
            match index {
                0 => assert!(request.starts_with("GET ")),
                1 => {
                    assert!(request.starts_with("POST "));
                    assert!(request.contains("application/json"));
                    assert_eq!(
                        request.split_once("\r\n\r\n").unwrap().1,
                        r#"{"bbox":[1,2]}"#
                    );
                }
                2 => {
                    assert!(request.starts_with("POST "));
                    assert!(request.contains("application/x-www-form-urlencoded"));
                    assert_eq!(
                        request.split_once("\r\n\r\n").unwrap().1,
                        "where=tile+%26+year&f=json"
                    );
                }
                _ => panic!("unexpected metadata request"),
            }
            b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"value\":7}"
                .to_vec()
        });
        let ctx = context();
        assert_eq!(get_json(&server.url, &ctx).unwrap()["value"], 7);
        assert_eq!(
            post_json(&server.url, &serde_json::json!({"bbox":[1,2]}), &ctx).unwrap()["value"],
            7
        );
        let fields = vec![
            ("where".into(), "tile & year".into()),
            ("f".into(), "json".into()),
        ];
        assert_eq!(post_form(&server.url, &fields, &ctx).unwrap()["value"], 7);
        assert_eq!(server.count.load(Ordering::Acquire), 3);
    }

    #[test]
    fn canonical_prefetch_is_readable_with_every_endpoint_disabled() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let directory = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(directory.path());
        let server = Server::new(ranged);
        let mut asset = server.asset();
        let ctx = context();
        let mut reader = HttpRangeReader::open(&asset, &ctx).unwrap();
        let identity = reader.identity();
        let length = reader.len();
        let mut payload = vec![0; length as usize];
        reader.read_exact(&mut payload).unwrap();
        assert!(range_cached(&identity, length, 0, length));
        assert!(!range_cached(&identity, length, length, 1));
        asset.mirrors = Some(Vec::new());
        let mut cached = HttpRangeReader::open(&asset, &ctx).unwrap();
        cached.seek(SeekFrom::Start(12000)).unwrap();
        let mut sample = [0; 32];
        cached.read_exact(&mut sample).unwrap();
        assert_eq!(sample[0], (12000 % 251) as u8);
        assert_eq!(get(&asset, length as usize, &ctx).unwrap(), payload);
        assert_eq!(server.count.load(Ordering::Acquire), 2);
    }

    #[test]
    fn mirror_failover_preserves_canonical_identity_and_refusals_stop_retries() {
        use crate::engine::geodata_sources::MirrorEndpoint;
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let directory = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(directory.path());
        let bad = Server::new(|_, _| {
            b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        });
        let good = Server::new(ranged);
        let mut asset = bad.asset();
        asset.mirrors = Some(vec![
            MirrorEndpoint::new("first", &bad.url),
            MirrorEndpoint::new("second", &good.url),
        ]);
        let reader = HttpRangeReader::open(&asset, &context()).unwrap();
        assert!(reader.identity().starts_with(&bad.url));
        assert_eq!(good.count.load(Ordering::Acquire), 1);
        download_tracker::set_offline(true);
        assert!(
            HttpRangeReader::open(&asset, &context()).is_ok(),
            "warm entity metadata remains usable offline"
        );
        let mut cold = asset.clone();
        cold.url.push_str("/uncached");
        let error = HttpRangeReader::open(&cold, &context()).err().unwrap();
        assert_eq!(error.code, SurfaceErrorCode::DownloadsOffline);
        assert_eq!(good.count.load(Ordering::Acquire), 1);
        download_tracker::resume_all();
        let canceled = context();
        canceled.cancel.store(true, Ordering::Release);
        assert_eq!(
            HttpRangeReader::open(&asset, &canceled).err().unwrap().code,
            SurfaceErrorCode::Canceled
        );
        assert_eq!(good.count.load(Ordering::Acquire), 1);
        asset.mirrors = Some(vec![MirrorEndpoint::new(
            "bad credential",
            "https://example.test/a?sig=secret",
        )]);
        assert!(mirror_specs(&asset).is_err());
        asset.mirrors = Some(vec![MirrorEndpoint::new(
            "unresolved",
            "https://example.test/{unknown}",
        )]);
        assert!(mirror_specs(&asset).is_err());
    }

    #[test]
    fn concurrent_whole_assets_share_one_transfer_with_multiple_equivalent_mirrors() {
        use crate::engine::geodata_sources::MirrorEndpoint;
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let release = Arc::new(AtomicBool::new(false));
        let replica = || {
            let release = release.clone();
            Server::new(move |_, _| {
                while !release.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx".to_vec()
            })
        };
        let first = replica();
        let second = replica();
        let mut asset = first.asset();
        asset.mirrors = Some(vec![
            MirrorEndpoint::new("one", &first.url),
            MirrorEndpoint::new("two", &second.url),
        ]);
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let asset = asset.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    get(&asset, 1, &context())
                })
            })
            .collect();
        barrier.wait();
        let deadline = Instant::now() + Duration::from_secs(2);
        let joined = loop {
            let flights = FLIGHTS.lock().unwrap_or_else(|e| e.into_inner());
            let joined = flights.values().any(|flight| {
                flight
                    .consumers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .len()
                    == 2
            });
            let split = flights.len() >= 2;
            drop(flights);
            if joined || split || Instant::now() >= deadline {
                break joined;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        release.store(true, Ordering::Release);
        for worker in workers {
            assert_eq!(worker.join().unwrap().unwrap(), b"x");
        }
        assert!(
            joined,
            "same canonical asset must join one in-flight transfer"
        );
        assert_eq!(
            first.count.load(Ordering::Acquire) + second.count.load(Ordering::Acquire),
            1
        );
    }

    #[test]
    fn range_reader_keeps_the_replica_that_supplied_its_validator_after_failover() {
        use crate::engine::geodata_sources::MirrorEndpoint;
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let directory = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(directory.path());
        let probed = Arc::new(AtomicBool::new(false));
        let replica = |entity: &'static str| {
            let probed = probed.clone();
            Server::new(move |request, _| {
                if !probed.swap(true, Ordering::AcqRel) {
                    // No transient cooldown: the first replica is immediately
                    // available again, with a different validator convention.
                    b"HTTP/1.1 404 Missing\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_vec()
                } else {
                    range_reply(request, entity, 64 * 1024)
                }
            })
        };
        let first = replica("\"replica-one\"");
        let second = replica("\"replica-two\"");
        let mut asset = first.asset();
        asset.mirrors = Some(vec![
            MirrorEndpoint::new("one", &first.url),
            MirrorEndpoint::new("two", &second.url),
        ]);
        let mut reader = HttpRangeReader::open(&asset, &context()).unwrap();
        assert_eq!(first.count.load(Ordering::Acquire), 1);
        assert_eq!(second.count.load(Ordering::Acquire), 1);
        let pinned = reader.delivery.clone().unwrap();
        reader.seek(SeekFrom::Start(16 * 1024)).unwrap();
        reader.read_exact(&mut [0; 8]).unwrap();
        assert_eq!(reader.delivery.as_deref(), Some(pinned.as_str()));
        assert_eq!(
            if pinned == first.url {
                first.count.load(Ordering::Acquire)
            } else {
                second.count.load(Ordering::Acquire)
            },
            2
        );
        assert_eq!(
            if pinned == first.url {
                second.count.load(Ordering::Acquire)
            } else {
                first.count.load(Ordering::Acquire)
            },
            1
        );
    }

    #[test]
    fn mirror_entity_mutations_never_mix_ranges() {
        use crate::engine::geodata_sources::MirrorEndpoint;
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = State::running();
        let first = Server::new(|request, index| {
            if index == 0 {
                ranged(request, index)
            } else {
                b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
        });
        let changed =
            Server::new(|request, _| range_reply(request, "\"different-entity\"", 64 * 1024));
        let mut asset = first.asset();
        asset.mirrors = Some(vec![
            MirrorEndpoint::new("first", &first.url),
            MirrorEndpoint::new("changed", &changed.url),
        ]);
        let mut reader = HttpRangeReader::open(&first.asset(), &context()).unwrap();
        reader.asset = asset;
        reader.seek(SeekFrom::Start(2)).unwrap();
        assert!(
            reader
                .read(&mut [0; 8])
                .unwrap_err()
                .to_string()
                .contains("changed")
        );
        assert_eq!(changed.count.load(Ordering::Acquire), 1);
    }
}
