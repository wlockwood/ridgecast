//! Every byte the LiDAR/DSM pipeline pulls off the network.
//!
//! These fetches used to call `reqwest` directly, which put them outside
//! everything the rest of the app uses to stay in control of the network: they
//! did not appear in the Downloads window, Pause and Cancel All could not reach
//! them, and Work Offline did not stop them — a "no network" session would
//! still stream hundreds of megabytes of point cloud. Routing them through
//! [`crate::engine::download_tracker`] fixes all four at once.

mod batch_activity;

use super::{SurfaceError, SurfaceErrorCode, SurfaceResult};
use crate::engine::download_tracker::{
    self, DownloadControlState, DownloadTrigger, ProgressReporter,
};
use crate::engine::source_health::{Outcome, Source, http_outcome};
use crate::engine::terrain::RasterBounds;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Chunk size for the streaming read. Large enough that the per-chunk work is
/// noise against the transfer, small enough that a pause or cancel lands
/// promptly inside a multi-hundred-megabyte point cloud tile.
const READ_CHUNK_BYTES: usize = 64 * 1024;
/// Hard ceiling on any single buffered response body; larger declared or streamed bodies are
/// refused with `SurfaceTooLarge` rather than truncated.
const MAX_RESPONSE_BYTES: usize = 512 * 1024 * 1024;

#[cfg(test)]
use crate::engine::source_health::retry_after;

pub(super) fn health_source(download_type: &str, url: &str) -> Source {
    let dataset = match download_type {
        "GEDTM-30" => "GEDTM-30",
        "LandCover" => "Land cover",
        _ => "LiDAR",
    };
    Source::new(dataset, url)
}

pub(super) fn deferred_error(delay: std::time::Duration) -> SurfaceError {
    SurfaceError::new(
        SurfaceErrorCode::ProviderUnavailable,
        format!(
            "Download source is cooling down. Retry in {:.0} s",
            delay.as_secs_f64().ceil()
        ),
    )
}

fn send_error(error: &reqwest::Error) -> Outcome {
    if error.is_builder() {
        Outcome::LocalError
    } else {
        Outcome::Transport
    }
}

fn status_error_code(
    download_type: &str,
    outcome: Outcome,
    fallback: SurfaceErrorCode,
) -> SurfaceErrorCode {
    if download_type.starts_with("LiDAR") && outcome == Outcome::Missing {
        SurfaceErrorCode::AssetMissing
    } else {
        fallback
    }
}

/// Process-wide counter that keeps tracker ids unique across concurrent fetches.
static NEXT_DOWNLOAD_ID: AtomicU64 = AtomicU64::new(0);

/// Unregisters the download however the fetch exits, including on the `?` paths.
struct Registration(String);

impl Drop for Registration {
    fn drop(&mut self) {
        download_tracker::unregister_download(&self.0);
    }
}

/// The whole geographic extent, used when a request has no meaningful bounds of
/// its own (a nationwide catalog index, for instance).
pub fn world_bounds() -> RasterBounds {
    RasterBounds {
        west: -180.0,
        south: -90.0,
        east: 180.0,
        north: 90.0,
    }
}

/// The error for a download the tracker declined to start: `DownloadsOffline` when Work Offline
/// is set, otherwise `Canceled` (a Cancel All raced the start).
pub(crate) fn refuse_start() -> SurfaceError {
    match download_tracker::control_state() {
        DownloadControlState::Offline => SurfaceError::new(
            SurfaceErrorCode::DownloadsOffline,
            "Work Offline is enabled, so no LiDAR surface was fetched",
        ),
        _ => SurfaceError::canceled(),
    }
}

/// Sets the download trigger for a LiDAR fetch on this thread until the guard drops.
///
/// The caller's `LidarLinkCorridor` / `LidarProximityBlob` trigger is kept; any
/// other trigger becomes `LidarSurface`.
fn set_lidar_trigger() -> impl Drop {
    let existing_trigger = download_tracker::current_trigger();
    let trigger = match existing_trigger {
        DownloadTrigger::LidarLinkCorridor | DownloadTrigger::LidarProximityBlob => {
            existing_trigger
        }
        _ => DownloadTrigger::LidarSurface,
    };
    download_tracker::set_download_trigger(trigger)
}

/// Grows `body` by `additional` bytes under the global [`MAX_RESPONSE_BYTES`] cap. The error
/// code is accepted for call-site symmetry but unused: memory refusals carry their own code.
fn reserve_body(body: &mut Vec<u8>, additional: usize, url: &str) -> SurfaceResult<()> {
    reserve_body_bounded(body, additional, MAX_RESPONSE_BYTES, url)
}

fn reserve_body_bounded(
    body: &mut Vec<u8>,
    additional: usize,
    limit: usize,
    url: &str,
) -> SurfaceResult<()> {
    super::surface::memory::reserve_encoded(body, additional, limit).map_err(|error| {
        SurfaceError::new(
            error.code,
            format!(
                "could not buffer LiDAR response from {url}: {}",
                error.detail
            ),
        )
    })
}

/// Fetches a URL through the download manager and returns the whole body.
///
/// Refuses to start while Work Offline is set, appears in the Downloads window
/// while it runs, and honours Pause and Cancel All mid-transfer.
///
/// Blocking: call from a worker thread, never the UI thread. The caller's `LidarLinkCorridor` /
/// `LidarProximityBlob` download trigger is kept; any other trigger becomes `LidarSurface`.
pub fn tracked_get(
    client: &reqwest::blocking::Client,
    url: &str,
    download_type: &str,
    bounds: RasterBounds,
    resolution: &str,
    error_code: SurfaceErrorCode,
) -> SurfaceResult<Vec<u8>> {
    let _trigger = set_lidar_trigger();

    let Some(ticket) = download_tracker::begin_download() else {
        return Err(refuse_start());
    };
    if !download_tracker::checkpoint(ticket) {
        return Err(refuse_start());
    }
    let attempt = health_source(download_type, url)
        .with_bounds(bounds)
        .admit()
        .map_err(deferred_error)?;

    let id = format!(
        "lidar-{}-{}",
        std::process::id(),
        NEXT_DOWNLOAD_ID.fetch_add(1, Ordering::Relaxed)
    );
    download_tracker::register_download(
        id.clone(),
        download_type.to_string(),
        bounds,
        resolution.to_string(),
        None,
        Some(url.to_string()),
    );
    let _registration = Registration(id.clone());

    let mut response = match client.get(url).send() {
        Ok(response) => response,
        Err(error) => {
            if !download_tracker::checkpoint(ticket) {
                return Err(refuse_start());
            }
            download_tracker::mark_download_failed(&id);
            attempt.finish(send_error(&error));
            let code = if error.is_timeout() || error.is_connect() {
                SurfaceErrorCode::ProviderUnavailable
            } else {
                error_code
            };
            return Err(SurfaceError::new(
                code,
                format!("could not fetch response: {}", error.without_url()),
            ));
        }
    };
    if !download_tracker::checkpoint(ticket) {
        return Err(refuse_start());
    }
    if let Err(error) = response.error_for_status_ref() {
        let status = response.status();
        download_tracker::mark_download_failed(&id);
        attempt.finish(http_outcome(status, response.headers()));
        let code = if status.is_server_error() || status.as_u16() == 429 {
            SurfaceErrorCode::ProviderUnavailable
        } else {
            error_code
        };
        return Err(SurfaceError::new(
            code,
            format!("could not fetch response: {}", error.without_url()),
        ));
    }

    if response
        .content_length()
        .is_some_and(|total| total > MAX_RESPONSE_BYTES as u64)
    {
        download_tracker::mark_download_failed(&id);
        attempt.finish(Outcome::InvalidData);
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            format!("refusing oversized LiDAR response from {url}"),
        ));
    }

    if let Some(total) = response.content_length() {
        download_tracker::update_download_total_bytes(&id, total as usize);
    }

    let expected = response
        .content_length()
        .unwrap_or(0)
        .min(MAX_RESPONSE_BYTES as u64) as usize;
    let mut body = Vec::new();
    reserve_body(&mut body, expected, url)?;
    let mut reporter = ProgressReporter::new(ticket, id.clone());
    let mut chunk = vec![0u8; READ_CHUNK_BYTES];
    loop {
        let read = match response.read(&mut chunk) {
            Ok(read) => read,
            Err(error) => {
                if !download_tracker::checkpoint(ticket) {
                    return Err(refuse_start());
                }
                download_tracker::mark_download_failed(&id);
                attempt.finish(Outcome::Transport);
                return Err(SurfaceError::new(
                    error_code,
                    format!("could not read LiDAR response: {error}"),
                ));
            }
        };
        if read == 0 {
            break;
        }
        if body.len().saturating_add(read) > MAX_RESPONSE_BYTES {
            download_tracker::mark_download_failed(&id);
            attempt.finish(Outcome::InvalidData);
            return Err(SurfaceError::new(
                SurfaceErrorCode::SurfaceTooLarge,
                format!("LiDAR response exceeded {MAX_RESPONSE_BYTES} bytes from {url}"),
            ));
        }
        reserve_body(&mut body, read, url)?;
        body.extend_from_slice(&chunk[..read]);
        if !reporter.tick(body.len()) {
            return Err(SurfaceError::canceled());
        }
    }
    if !download_tracker::checkpoint(ticket) {
        return Err(refuse_start());
    }
    reporter.finish(body.len());
    attempt.finish(Outcome::Success);
    Ok(body)
}

/// True when a failure means "we chose not to go to the network", as opposed to
/// the data being missing or broken. A partially built DSM reads as free space,
/// so these must abort the whole surface rather than leaving a hole in it.
pub fn is_refusal(code: SurfaceErrorCode) -> bool {
    matches!(
        code,
        SurfaceErrorCode::DownloadsOffline | SurfaceErrorCode::Canceled
    )
}

/// [`tracked_get`] for a JSON document.
pub fn tracked_get_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::blocking::Client,
    url: &str,
    download_type: &str,
    bounds: RasterBounds,
    error_code: SurfaceErrorCode,
) -> SurfaceResult<T> {
    let body = tracked_get(client, url, download_type, bounds, "metadata", error_code)?;
    serde_json::from_slice(&body).map_err(|error| {
        SurfaceError::new(error_code, format!("{url} returned invalid JSON: {error}"))
    })
}

/// A shared download tracker for batching multiple parallel tile fetches into a
/// single Downloads UI entry.
///
/// Workers share it through an `Arc`; byte totals are summed atomically and the tracker is
/// updated at most every 100 ms. Dropping the last handle posts a final total and unregisters.
pub struct TrackedBatch {
    id: String,
    ticket: download_tracker::DownloadTicket,
    total_downloaded: std::sync::atomic::AtomicUsize,
    last_report: std::sync::Mutex<std::time::Instant>,
    activity: std::sync::Mutex<batch_activity::Activity>,
    task: Option<std::sync::Arc<AtomicU64>>,
}

thread_local! {
    static TRANSFER_BATCH: std::cell::RefCell<Option<Arc<TrackedBatch>>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn current_transfer_batch() -> Option<Arc<TrackedBatch>> {
    TRANSFER_BATCH.with(|scope| scope.borrow().clone())
}

pub(crate) struct TransferBatchScope(Option<Arc<TrackedBatch>>);

impl Drop for TransferBatchScope {
    fn drop(&mut self) {
        TRANSFER_BATCH.set(self.0.take());
    }
}

pub(crate) fn enter_transfer_batch(batch: Option<Arc<TrackedBatch>>) -> TransferBatchScope {
    TransferBatchScope(TRANSFER_BATCH.replace(batch))
}

impl TrackedBatch {
    pub(crate) fn is_active(&self) -> bool {
        self.flush_activity();
        download_tracker::is_cancel_generation_current(self.ticket.generation())
            && self
                .task
                .as_ref()
                .is_none_or(|task| task.load(Ordering::Acquire) == 1)
    }

    pub(crate) fn activity(&self, activity: impl Into<String>) {
        self.activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fallback(activity.into());
        self.flush_activity();
    }

    pub(crate) fn set_work(
        &self,
        completed_label: &'static str,
        ready: usize,
        unavailable: usize,
        total: usize,
    ) {
        download_tracker::set_download_work(
            &self.id,
            Some(download_tracker::DownloadWork {
                completed_label,
                ready,
                unavailable,
                total,
            }),
        );
    }

    pub(crate) fn clear_work(&self) {
        download_tracker::set_download_work(&self.id, None);
    }

    pub(crate) fn queued(
        download_type: &str,
        bounds: RasterBounds,
        resolution: &str,
        generation: u64,
    ) -> Option<Arc<Self>> {
        let ticket = download_tracker::queued_download_ticket(generation)?;
        let batch = Self::with_ticket(download_type, bounds, resolution, ticket);
        batch.is_active().then_some(batch)
    }
    fn flush_activity(&self) {
        let mut activity = self.activity.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(text) = activity.publish(std::time::Instant::now()) {
            download_tracker::set_download_activity(&self.id, text);
        }
    }
    /// `None` when the tracker refuses to start (Work Offline, or a Cancel All in progress).
    pub fn new(
        download_type: &str,
        bounds: RasterBounds,
        resolution: &str,
    ) -> Option<std::sync::Arc<Self>> {
        let ticket = download_tracker::begin_download()?;
        Some(Self::with_ticket(download_type, bounds, resolution, ticket))
    }

    /// Starts only if the caller's pre-Cancel-All generation is still valid.
    pub fn new_for_generation(
        download_type: &str,
        bounds: RasterBounds,
        resolution: &str,
        generation: u64,
    ) -> Option<std::sync::Arc<Self>> {
        let ticket = download_tracker::begin_download_for_generation(generation)?;
        Some(Self::with_ticket(download_type, bounds, resolution, ticket))
    }

    fn with_ticket(
        download_type: &str,
        bounds: RasterBounds,
        resolution: &str,
        ticket: download_tracker::DownloadTicket,
    ) -> std::sync::Arc<Self> {
        let id = format!(
            "lidar-batch-{}-{}",
            std::process::id(),
            NEXT_DOWNLOAD_ID.fetch_add(1, Ordering::Relaxed)
        );
        download_tracker::register_download(
            id.clone(),
            download_type.to_string(),
            bounds,
            resolution.to_string(),
            None,
            None,
        );
        std::sync::Arc::new(Self {
            id,
            ticket,
            total_downloaded: std::sync::atomic::AtomicUsize::new(0),
            last_report: std::sync::Mutex::new(std::time::Instant::now()),
            activity: std::sync::Mutex::new(batch_activity::Activity::default()),
            task: download_tracker::current_task_cancellation(),
        })
    }

    /// Records `chunk_bytes` received, then waits at the tracker checkpoint while paused.
    /// Returns false once Cancel All has invalidated the batch. Callable concurrently from
    /// many workers.
    pub fn tick(&self, chunk_bytes: usize) -> bool {
        self.flush_activity();
        self.total_downloaded
            .fetch_add(chunk_bytes, Ordering::Relaxed);
        // The guarded value is only a timestamp, so a poisoned lock is safe to keep using.
        let mut last = self.last_report.lock().unwrap_or_else(|e| e.into_inner());
        if last.elapsed() >= std::time::Duration::from_millis(100) {
            download_tracker::update_download_progress(
                &self.id,
                self.total_downloaded.load(Ordering::Relaxed),
            );
            *last = std::time::Instant::now();
        }
        drop(last);
        download_tracker::checkpoint(self.ticket)
    }
}

impl Drop for TrackedBatch {
    fn drop(&mut self) {
        // One final update to ensure progress isn't dropped between ticks before unregistering
        download_tracker::update_download_progress(
            &self.id,
            self.total_downloaded.load(Ordering::Relaxed),
        );
        download_tracker::unregister_download(&self.id);
    }
}

/// Fetches a URL, attributing its downloaded bytes to a shared `TrackedBatch` instead
/// of creating a new entry in the Downloads UI.
///
/// Blocking; worker threads only. Pause/cancel are observed through `batch.tick`, so unlike
/// [`tracked_get`] this does not check Work Offline itself: the batch's creation did.
pub fn batched_get(
    client: &reqwest::blocking::Client,
    url: &str,
    batch: &TrackedBatch,
    error_code: SurfaceErrorCode,
) -> SurfaceResult<Vec<u8>> {
    let _trigger = set_lidar_trigger();

    let mut response = client
        .get(url)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|error| {
            SurfaceError::new(error_code, format!("could not fetch {url}: {error}"))
        })?;

    if response
        .content_length()
        .is_some_and(|total| total > MAX_RESPONSE_BYTES as u64)
    {
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            format!("refusing oversized LiDAR response from {url}"),
        ));
    }
    let expected = response
        .content_length()
        .unwrap_or(0)
        .min(MAX_RESPONSE_BYTES as u64) as usize;
    let mut body = Vec::new();
    reserve_body(&mut body, expected, url)?;
    let mut chunk = vec![0u8; READ_CHUNK_BYTES];
    loop {
        let read = response.read(&mut chunk).map_err(|error| {
            SurfaceError::new(error_code, format!("could not read {url}: {error}"))
        })?;
        if read == 0 {
            break;
        }
        if body.len().saturating_add(read) > MAX_RESPONSE_BYTES {
            return Err(SurfaceError::new(
                SurfaceErrorCode::SurfaceTooLarge,
                format!("LiDAR response exceeded {MAX_RESPONSE_BYTES} bytes from {url}"),
            ));
        }
        reserve_body(&mut body, read, url)?;
        body.extend_from_slice(&chunk[..read]);
        if !batch.tick(read) {
            return Err(SurfaceError::canceled());
        }
    }
    Ok(body)
}

/// EPT data transfers use the cancelable transport. Legacy metadata clients keep
/// their caller-selected deadlines; tile attempts share one finite retry budget.
pub(crate) fn tile_get(
    url: &str,
    download_type: &str,
    bounds: RasterBounds,
    resolution: &str,
    batch: Option<&TrackedBatch>,
    canceled: Option<&std::sync::atomic::AtomicBool>,
) -> SurfaceResult<controlled::ResponseBody> {
    use std::time::{Duration, Instant};
    struct Interest<'a> {
        generation: u64,
        task: Option<std::sync::Arc<AtomicU64>>,
        batch: Option<&'a TrackedBatch>,
        canceled: Option<&'a std::sync::atomic::AtomicBool>,
    }
    impl super::control::TransferInterest for Interest<'_> {
        fn is_interested(&self) -> bool {
            self.task
                .as_ref()
                .is_none_or(|task| task.load(Ordering::Acquire) == 1)
                && self.batch.is_none_or(TrackedBatch::is_active)
                && self
                    .canceled
                    .is_none_or(|flag| !flag.load(Ordering::Acquire))
        }
        fn download_generation(&self) -> u64 {
            self.generation
        }
    }
    use super::control::TransferInterest;
    let interest = Interest {
        generation: batch.map_or_else(download_tracker::current_download_generation, |batch| {
            batch.ticket.generation()
        }),
        task: download_tracker::current_task_cancellation(),
        batch,
        canceled,
    };
    let started = Instant::now();
    let timeout = Duration::from_secs(45);
    for attempt in 0..3 {
        if download_tracker::control_state() == DownloadControlState::Offline {
            return Err(refuse_start());
        }
        if !interest.is_interested()
            || !download_tracker::is_cancel_generation_current(interest.generation)
        {
            return Err(SurfaceError::canceled());
        }
        if let Some(batch) = batch {
            let host = reqwest::Url::parse(url)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .unwrap_or_default();
            batch.activity(format!(
                "Scheduling requests for {host} (attempt {})",
                attempt + 1
            ));
        }
        let request = controlled::TransferRequest {
            url,
            download_type,
            bounds,
            resolution,
            error_code: SurfaceErrorCode::PdalFailed,
            timeout: timeout
                .saturating_sub(started.elapsed())
                .max(Duration::from_millis(1)),
            max_response_bytes: MAX_RESPONSE_BYTES
                .min(
                    super::surface::memory::available().saturating_sub(READ_CHUNK_BYTES as u64)
                        as usize
                        / 2,
                )
                .max(1),
        };
        let result = if let Some(batch) = batch {
            controlled::batched_get_controlled(&request, batch, &interest)
        } else {
            controlled::tracked_get_controlled(&request, &interest)
        };
        match result {
            Ok(body) => return Ok(body),
            Err(error) if error.code == SurfaceErrorCode::ProviderUnavailable && attempt < 2 => {
                if !health_source(download_type, url).remaining().is_zero() {
                    return Err(error);
                }
                let delay = Duration::from_millis(250 * (1 << attempt));
                if started.elapsed().saturating_add(delay) >= timeout {
                    return Err(error);
                }
                if let Some(batch) = batch {
                    batch.activity(format!(
                        "Provider retry in {:.1} s (attempt {} of 3)",
                        delay.as_secs_f64(),
                        attempt + 2
                    ));
                }
                let retry = Instant::now() + delay;
                while Instant::now() < retry {
                    if download_tracker::control_state() == DownloadControlState::Offline {
                        return Err(refuse_start());
                    }
                    if !interest.is_interested()
                        || !download_tracker::is_cancel_generation_current(interest.generation)
                    {
                        return Err(SurfaceError::canceled());
                    }
                    std::thread::sleep(
                        Duration::from_millis(25)
                            .min(retry.saturating_duration_since(Instant::now())),
                    );
                }
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("last attempt returns its result")
}

/// Worker transport that couples download admission to a cancellation scope.
pub(crate) mod controlled {
    use super::*;
    use crate::engine::download_tracker::{DownloadAdmission, DownloadTicket};
    use crate::engine::lidar::control::TransferInterest;
    use std::future::Future;
    use std::net::{SocketAddr, ToSocketAddrs};
    use std::sync::{Arc, LazyLock};
    use std::time::{Duration, Instant};
    use tokio::sync::{OwnedSemaphorePermit, Semaphore};

    pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(25);
    pub(crate) const MAX_BODY_BYTES: usize = MAX_RESPONSE_BYTES;
    pub(crate) const RESPONSE_BODY_OVERHEAD_BYTES: usize = 128;
    pub(crate) const MAX_RETAINED_BODY_BYTES: usize = MAX_BODY_BYTES + RESPONSE_BODY_OVERHEAD_BYTES;
    pub(crate) const HTTP_SLOTS: usize = 4;
    pub(crate) const MAX_PENDING_REQUESTS: usize = 64;
    pub(crate) const DNS_SLOTS: usize = 2;
    const MAX_TIMEOUT: Duration = Duration::from_secs(600);
    const MAX_URL_BYTES: usize = 16 * 1024;
    const MAX_DNS_ADDRESSES: usize = 64;

    /// One bounded fetch. `max_response_bytes` is the caller's admitted allowance (at most
    /// [`MAX_BODY_BYTES`]) and `timeout` covers the whole request, queueing included.
    pub(crate) struct TransferRequest<'a> {
        pub(crate) url: &'a str,
        pub(crate) download_type: &'a str,
        pub(crate) bounds: RasterBounds,
        pub(crate) resolution: &'a str,
        pub(crate) error_code: SurfaceErrorCode,
        pub(crate) timeout: Duration,
        pub(crate) max_response_bytes: usize,
    }

    impl TransferRequest<'_> {
        /// Rejects zero or oversized limits up front so later arithmetic (deadline, byte
        /// reservation) cannot overflow.
        fn validate(&self) -> SurfaceResult<()> {
            let parsed = reqwest::Url::parse(self.url)
                .map_err(|_| SurfaceError::new(self.error_code, "invalid LiDAR HTTP URL"))?;
            let fixture_http = cfg!(test)
                && parsed.scheme() == "http"
                && parsed
                    .host_str()
                    .is_some_and(|host| matches!(host, "127.0.0.1" | "localhost" | "[::1]"));
            if (parsed.scheme() != "https" && !fixture_http)
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err(SurfaceError::new(
                    self.error_code,
                    "LiDAR transport requires HTTPS without embedded credentials",
                ));
            }
            if self.max_response_bytes == 0 || self.max_response_bytes > MAX_BODY_BYTES {
                return Err(too_large("invalid LiDAR response byte allowance"));
            }
            if self.timeout.is_zero()
                || self.timeout > MAX_TIMEOUT
                || self.url.len() > MAX_URL_BYTES
                || self.download_type.len() > 256
                || self.resolution.len() > 256
            {
                return Err(SurfaceError::new(
                    self.error_code,
                    "invalid LiDAR request limits",
                ));
            }
            Ok(())
        }
    }

    /// No Clone/into-Vec escape: an AssetPayload retains this value (typically
    /// in an Arc) until its last reader releases the bytes and their charge.
    #[derive(Debug)]
    pub(crate) struct ResponseBody {
        bytes: Vec<u8>,
        // Keep admission charged until the final reader drops this body.
        _charge: OwnedSemaphorePermit,
    }

    /// Additive protocol controls for range readers. `display_url` is the unsigned
    /// identity shown in Downloads; signed delivery URLs never enter tracker state.
    pub(crate) struct HttpOptions<'a> {
        pub(crate) method: reqwest::Method,
        pub(crate) headers: reqwest::header::HeaderMap,
        pub(crate) display_url: &'a str,
        pub(crate) expected_status: reqwest::StatusCode,
        pub(crate) body: Option<Vec<u8>>,
    }

    pub(crate) struct HttpResponse {
        pub(crate) headers: reqwest::header::HeaderMap,
        pub(crate) body: ResponseBody,
    }

    pub(crate) fn request_controlled(
        request: &TransferRequest<'_>,
        options: &HttpOptions<'_>,
        interest: &dyn TransferInterest,
        batch: Option<&TrackedBatch>,
    ) -> SurfaceResult<HttpResponse> {
        run_http(
            request,
            interest,
            batch,
            TRANSPORT.as_ref().map_err(Clone::clone)?,
            Some(options),
        )
    }

    const _: () = assert!(
        std::mem::size_of::<ResponseBody>() + 2 * std::mem::size_of::<usize>()
            <= RESPONSE_BODY_OVERHEAD_BYTES
    );

    impl ResponseBody {
        pub(crate) fn as_slice(&self) -> &[u8] {
            &self.bytes
        }
        pub(crate) fn capacity_bytes(&self) -> usize {
            self.bytes.capacity()
        }
        #[cfg(test)]
        pub(crate) fn reserved_bytes(&self) -> usize {
            self._charge.num_permits()
        }
    }

    impl AsRef<[u8]> for ResponseBody {
        fn as_ref(&self) -> &[u8] {
            self.as_slice()
        }
    }

    fn too_large(detail: impl AsRef<str>) -> SurfaceError {
        SurfaceError::new(SurfaceErrorCode::SurfaceTooLarge, detail)
    }

    type ResolveHost = dyn Fn(&str) -> std::io::Result<Vec<SocketAddr>> + Send + Sync;

    /// DNS resolver that runs at most [`DNS_SLOTS`] blocking OS lookups at once. A slot stays
    /// held until the OS call returns, even if the requesting future is dropped, so hung DNS
    /// cannot pile up blocking-pool work.
    struct BoundedResolver {
        slots: Arc<Semaphore>,
        resolve_host: Arc<ResolveHost>,
        #[cfg(test)]
        submitted: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl BoundedResolver {
        fn new() -> Self {
            Self {
                slots: Arc::new(Semaphore::new(DNS_SLOTS)),
                resolve_host: Arc::new(|name| {
                    (name, 0)
                        .to_socket_addrs()
                        .map(|addrs| addrs.take(MAX_DNS_ADDRESSES).collect())
                }),
                #[cfg(test)]
                submitted: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }
    }

    struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
    impl<T> Drop for AbortOnDrop<T> {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    impl reqwest::dns::Resolve for BoundedResolver {
        fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            let slots = self.slots.clone();
            let resolve_host = self.resolve_host.clone();
            #[cfg(test)]
            let submitted = self.submitted.clone();
            Box::pin(async move {
                if name.as_str().len() > 253 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "DNS name too long",
                    )
                    .into());
                }
                // Acquired BEFORE spawning; owned by the OS call, not its
                // canceled waiter. Even stuck DNS cannot grow the task queue.
                let permit = slots.acquire_owned().await.map_err(std::io::Error::other)?;
                #[cfg(test)]
                submitted.fetch_add(1, Ordering::Relaxed);
                let mut work = AbortOnDrop(tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    resolve_host(name.as_str())
                }));
                let addresses = (&mut work.0).await.map_err(std::io::Error::other)??;
                Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
            })
        }
    }

    /// Private runtime that drives every controlled transfer; callers block on it from native
    /// worker threads (never from inside another async runtime).
    static RUNTIME: LazyLock<SurfaceResult<tokio::runtime::Runtime>> = LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(DNS_SLOTS)
            .thread_name("lidar-http")
            .enable_all()
            .build()
            .map_err(|error| {
                SurfaceError::new(
                    SurfaceErrorCode::PdalFailed,
                    format!("could not initialize LiDAR transport: {error}"),
                )
            })
    });

    /// Shared HTTP client plus the admission limits: `slots` bounds concurrent requests, `bytes`
    /// is the aggregate budget for retained bodies (one permit per byte), and `pending` bounds
    /// requests queued or running so the queue itself stays finite.
    pub(super) struct Transport {
        client: reqwest::Client,
        pub(super) slots: Semaphore,
        pub(super) bytes: Arc<Semaphore>,
        pub(super) pending: Semaphore,
        byte_limit: usize,
        hosts: std::sync::Mutex<std::collections::HashMap<String, std::sync::Weak<Semaphore>>>,
    }

    impl Transport {
        pub(super) fn new(byte_limit: usize) -> SurfaceResult<Self> {
            let runtime = runtime()?;
            let _entered = runtime.enter();
            let client = reqwest::Client::builder()
                .http1_only()
                .connect_timeout(Duration::from_secs(8))
                .read_timeout(Duration::from_secs(10))
                .pool_max_idle_per_host(0)
                .redirect(reqwest::redirect::Policy::none())
                .dns_resolver(Arc::new(BoundedResolver::new()))
                .build()
                .map_err(|error| {
                    SurfaceError::new(
                        SurfaceErrorCode::PdalFailed,
                        format!("could not initialize LiDAR HTTP client: {error}"),
                    )
                })?;
            Ok(Self {
                client,
                slots: Semaphore::new(HTTP_SLOTS),
                bytes: Arc::new(Semaphore::new(byte_limit)),
                pending: Semaphore::new(MAX_PENDING_REQUESTS),
                byte_limit,
                hosts: std::sync::Mutex::new(std::collections::HashMap::new()),
            })
        }

        pub(super) fn host_slots(&self, url: &str) -> Arc<Semaphore> {
            let group = crate::engine::lidar::mirrors::resilience::host_group(url);
            let mut hosts = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
            hosts.retain(|_, semaphore| semaphore.strong_count() > 0);
            if let Some(slots) = hosts.get(&group).and_then(std::sync::Weak::upgrade) {
                return slots;
            }
            let slots = Arc::new(Semaphore::new(2));
            hosts.insert(group, Arc::downgrade(&slots));
            slots
        }
    }

    static TRANSPORT: LazyLock<SurfaceResult<Transport>> =
        LazyLock::new(|| Transport::new(MAX_RETAINED_BODY_BYTES));

    fn runtime() -> SurfaceResult<&'static tokio::runtime::Runtime> {
        RUNTIME.as_ref().map_err(Clone::clone)
    }

    /// Cancellation and deadline state for one request. The request is wanted while the
    /// caller's interest holds, the Cancel All generation it started under is current, and the
    /// deadline has not passed.
    struct Waiting<'a> {
        interest: &'a dyn TransferInterest,
        batch: Option<&'a TrackedBatch>,
        generation: u64,
        deadline: Instant,
        error_code: SurfaceErrorCode,
    }

    impl<'a> Waiting<'a> {
        fn new(
            interest: &'a dyn TransferInterest,
            timeout: Duration,
            error_code: SurfaceErrorCode,
        ) -> Self {
            Self {
                interest,
                batch: None,
                generation: interest.download_generation(),
                deadline: Instant::now() + timeout,
                error_code,
            }
        }

        fn check(&self) -> SurfaceResult<()> {
            if let Some(batch) = self.batch {
                batch.flush_activity();
            }
            if !self.interest.is_interested()
                || self.interest.download_generation() != self.generation
                || !download_tracker::is_cancel_generation_current(self.generation)
            {
                return Err(SurfaceError::canceled());
            }
            if Instant::now() >= self.deadline {
                return Err(SurfaceError::new(
                    self.error_code,
                    "LiDAR request deadline exceeded",
                ));
            }
            Ok(())
        }

        /// Polls the download tracker every [`POLL_INTERVAL`] until it admits the transfer
        /// (start, or checkpoint when `ticket` is given). Returns the ticket; errors on
        /// cancel, offline, or deadline. Pausing makes this wait without failing.
        async fn ready(&self, ticket: Option<DownloadTicket>) -> SurfaceResult<DownloadTicket> {
            loop {
                self.check()?;
                let poll = match ticket {
                    Some(ticket) => download_tracker::poll_download_checkpoint(ticket),
                    None => download_tracker::poll_download_start(self.generation),
                };
                match poll {
                    DownloadAdmission::Ready(ticket) => return Ok(ticket),
                    DownloadAdmission::Wait => tokio::time::sleep(POLL_INTERVAL).await,
                    DownloadAdmission::Offline => {
                        return Err(SurfaceError::new(
                            SurfaceErrorCode::DownloadsOffline,
                            "Work Offline is enabled",
                        ));
                    }
                    DownloadAdmission::Canceled => return Err(SurfaceError::canceled()),
                }
            }
        }

        /// Drives `future` to completion while re-checking cancel, pause and deadline every
        /// [`POLL_INTERVAL`], so even a silent server cannot make a cancel wait.
        async fn wait<F: Future>(
            &self,
            future: F,
            ticket: Option<DownloadTicket>,
        ) -> SurfaceResult<F::Output> {
            let mut future = std::pin::pin!(future);
            loop {
                self.ready(ticket).await?;
                // Timeout borrows the SAME pinned future; a timer tick must
                // never recreate/reissue the HTTP request or lose body bytes.
                if let Ok(value) = tokio::time::timeout(POLL_INTERVAL, future.as_mut()).await {
                    self.ready(ticket).await?;
                    return Ok(value);
                }
            }
        }
    }

    /// Where a transfer reports bytes: its own Downloads entry, or a shared batch.
    enum Progress<'a> {
        Single {
            registration: Registration,
            last: Instant,
        },
        Batch {
            batch: &'a TrackedBatch,
            activity: u64,
        },
    }

    impl Progress<'_> {
        fn activity(&self, phase: super::batch_activity::Phase, url: &reqwest::Url) {
            match self {
                Self::Single { registration, .. } => {
                    let action = match phase {
                        super::batch_activity::Phase::Waiting => {
                            "Waiting for a connection slot for"
                        }
                        super::batch_activity::Phase::Connecting => "Connecting to",
                        super::batch_activity::Phase::Receiving => "Receiving bytes from",
                    };
                    download_tracker::set_download_activity(
                        &registration.0,
                        format!("{action} {}", url.host_str().unwrap_or_default()),
                    );
                }
                Self::Batch { batch, activity } => {
                    batch
                        .activity
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .update(*activity, phase, url.as_str());
                    batch.flush_activity();
                }
            }
        }
        /// `total` is this transfer's bytes so far, `delta` the newest chunk (only the batch
        /// variant sums deltas). Updates are throttled to 100 ms unless `finish`.
        fn report(&mut self, total: usize, delta: usize, finish: bool) {
            match self {
                Self::Single { registration, last } => {
                    if finish || last.elapsed() >= Duration::from_millis(100) {
                        download_tracker::update_download_progress(&registration.0, total);
                        *last = Instant::now();
                    }
                }
                Self::Batch { batch, .. } => {
                    batch.flush_activity();
                    batch.total_downloaded.fetch_add(delta, Ordering::Relaxed);
                    let mut last = batch.last_report.lock().unwrap_or_else(|e| e.into_inner());
                    if finish || last.elapsed() >= Duration::from_millis(100) {
                        download_tracker::update_download_progress(
                            &batch.id,
                            batch.total_downloaded.load(Ordering::Relaxed),
                        );
                        *last = Instant::now();
                    }
                }
            }
        }
    }

    impl Drop for Progress<'_> {
        fn drop(&mut self) {
            if let Self::Batch { batch, activity } = self {
                batch
                    .activity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .finish(*activity);
                batch.flush_activity();
            }
        }
    }

    /// Blocking fetch of one URL with admission, cancellation and byte accounting. Worker
    /// threads only; see [`run`].
    pub(crate) fn tracked_get_controlled(
        request: &TransferRequest<'_>,
        interest: &dyn TransferInterest,
    ) -> SurfaceResult<ResponseBody> {
        run(
            request,
            interest,
            None,
            TRANSPORT.as_ref().map_err(Clone::clone)?,
        )
    }

    /// [`tracked_get_controlled`] that reports into `batch`. Canceled if the batch was created
    /// under an older Cancel All generation than `interest`.
    pub(crate) fn batched_get_controlled(
        request: &TransferRequest<'_>,
        batch: &TrackedBatch,
        interest: &dyn TransferInterest,
    ) -> SurfaceResult<ResponseBody> {
        run(
            request,
            interest,
            Some(batch),
            TRANSPORT.as_ref().map_err(Clone::clone)?,
        )
    }

    /// Runs one transfer to completion on the private runtime, blocking the calling thread.
    ///
    /// Errors immediately if called from inside an async runtime or if the pending queue is
    /// full. The returned body holds a permit for its capacity until dropped, so retained
    /// bodies count against the transport's aggregate budget.
    pub(super) fn run(
        request: &TransferRequest<'_>,
        interest: &dyn TransferInterest,
        batch: Option<&TrackedBatch>,
        transport: &Transport,
    ) -> SurfaceResult<ResponseBody> {
        run_http(request, interest, batch, transport, None).map(|response| response.body)
    }

    fn run_http(
        request: &TransferRequest<'_>,
        interest: &dyn TransferInterest,
        batch: Option<&TrackedBatch>,
        transport: &Transport,
        options: Option<&HttpOptions<'_>>,
    ) -> SurfaceResult<HttpResponse> {
        request.validate()?;
        let mut waiting = Waiting::new(interest, request.timeout, request.error_code);
        waiting.batch = batch;
        waiting.check()?;
        if batch.is_some_and(|batch| batch.ticket.generation() != waiting.generation) {
            return Err(SurfaceError::canceled());
        }
        if download_tracker::control_state() == DownloadControlState::Running {
            health_source(request.download_type, request.url)
                .check_deferral()
                .map_err(deferred_error)?;
        }
        let _pending = transport
            .pending
            .try_acquire()
            .map_err(|_| too_large("LiDAR transport queue is full"))?;
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(SurfaceError::new(
                request.error_code,
                "LiDAR blocking worker API called from an async runtime",
            ));
        }
        // The tracker trigger belongs to the native caller thread. Registration
        // is created outside runtime tasks and never inherited from a waiter.
        let _trigger = request
            .download_type
            .starts_with("LiDAR")
            .then(super::set_lidar_trigger);
        runtime()?.block_on(async {
            let ticket = waiting.ready(None).await?;
            let mut progress = if let Some(batch) = batch {
                let activity = batch.activity.lock().unwrap_or_else(|e| e.into_inner()).begin();
                Progress::Batch { batch, activity }
            } else {
                let id = format!(
                    "lidar-controlled-{}-{}",
                    std::process::id(),
                    NEXT_DOWNLOAD_ID.fetch_add(1, Ordering::Relaxed)
                );
                download_tracker::register_download(
                    id.clone(),
                    request.download_type.to_string(),
                    request.bounds,
                    request.resolution.to_string(),
                    None,
                    Some(options.map_or(request.url, |options| options.display_url).to_string()),
                );
                Progress::Single {
                    registration: Registration(id),
                    last: Instant::now(),
                }
            };
            let mut current_url = reqwest::Url::parse(request.url).map_err(|_| SurfaceError::new(request.error_code, "Invalid LiDAR request URL"))?;
            let mut method = options.map_or(reqwest::Method::GET, |options| options.method.clone());
            let mut request_headers = options.map(|options| options.headers.clone()).unwrap_or_default();
            let mut request_body = options.and_then(|options| options.body.clone());
            let mut redirects = 0;
            let (mut response, _slot, _host, attempt) = loop {
                let source = health_source(request.download_type, current_url.as_str()).with_bounds(request.bounds);
                source.check_deferral().map_err(deferred_error)?;
                progress.activity(super::batch_activity::Phase::Waiting, &current_url);
                let host_slots = transport.host_slots(current_url.as_str());
                let host = waiting.wait(host_slots.acquire_owned(), Some(ticket)).await?.map_err(|error| too_large(error.to_string()))?;
                let slot = waiting.wait(transport.slots.acquire(), Some(ticket)).await?.map_err(|error| too_large(error.to_string()))?;
                // A request ahead of us may have established a cooldown while
                // this transfer was queued for either admission permit.
                let attempt = source.admit().map_err(deferred_error)?;
                progress.activity(super::batch_activity::Phase::Connecting, &current_url);
                let mut builder = transport.client.request(method.clone(), current_url.clone()).headers(request_headers.clone()).timeout(request.timeout);
                if let Some(body) = &request_body { builder = builder.body(body.clone()); }
                let response = match waiting.wait(builder.send(), Some(ticket)).await {
                    Ok(Ok(response)) => response,
                    Ok(Err(error)) => {
                        let outcome = send_error(&error);
                        attempt.finish(outcome);
                        return Err(SurfaceError::new(
                            if outcome == Outcome::Transport { SurfaceErrorCode::ProviderUnavailable } else { request.error_code },
                            format!("could not fetch LiDAR response: {}", error.without_url()),
                        ));
                    }
                    Err(error) => {
                        let outcome = wait_failure(&waiting, &error);
                        attempt.finish(outcome);
                        return Err(wait_error(error, outcome));
                    }
                };
                let status = response.status();
                if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) { break (response, slot, host, attempt); }
                attempt.finish(Outcome::Redirect);
                if redirects >= 8 { return Err(SurfaceError::new(request.error_code, "LiDAR redirect limit exceeded")); }
                let location = response.headers().get(reqwest::header::LOCATION).and_then(|value| value.to_str().ok()).ok_or_else(|| SurfaceError::new(request.error_code, "LiDAR redirect is missing its destination"))?;
                let next = current_url.join(location).map_err(|_| SurfaceError::new(request.error_code, "Invalid LiDAR redirect destination"))?;
                if next.as_str().len() > MAX_URL_BYTES || !matches!(next.scheme(), "http" | "https")
                    || (current_url.scheme() == "https" && next.scheme() != "https") || !next.username().is_empty() || next.password().is_some() {
                    return Err(SurfaceError::new(request.error_code, "Unsupported LiDAR redirect destination"));
                }
                if next.origin() != current_url.origin() {
                    for header in [reqwest::header::AUTHORIZATION, reqwest::header::COOKIE, reqwest::header::PROXY_AUTHORIZATION, reqwest::header::HOST] { request_headers.remove(header); }
                }
                if status.as_u16() == 303 || (matches!(status.as_u16(), 301 | 302) && method == reqwest::Method::POST) {
                    method = reqwest::Method::GET;
                    request_body = None;
                    request_headers.remove(reqwest::header::CONTENT_LENGTH);
                    request_headers.remove(reqwest::header::CONTENT_TYPE);
                }
                redirects += 1;
                current_url = next;
                // Reacquire both limits for the destination; never retain a global
                // slot while waiting for another host's permit.
                drop(response); drop(slot); drop(host);
            };
            if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS || response.status().is_server_error() {
                let outcome = http_outcome(response.status(), response.headers());
                if redirects > 0 && let Some(delay) = outcome.retry_after() {
                    health_source(request.download_type, request.url).defer(delay);
                }
                attempt.finish(outcome);
                return Err(SurfaceError::new(SurfaceErrorCode::ProviderUnavailable, format!("LiDAR provider returned HTTP {}", response.status())));
            }
            if let Some(options) = options {
                let status = response.status();
                if status != options.expected_status {
                    let outcome = http_outcome(status, response.headers());
                    attempt.finish(outcome);
                    let detail = match status.as_u16() {
                        401 | 403 => "LiDAR provider authentication denied (HTTP 401/403); anonymous access or a current SAS token is required".to_string(),
                        412 => "LiDAR source changed during acquisition (HTTP 412)".to_string(),
                        200 if options.expected_status == reqwest::StatusCode::PARTIAL_CONTENT => "LiDAR provider ignored the requested byte range (HTTP 200)".to_string(),
                        _ => format!("unexpected LiDAR provider response: HTTP {status}"),
                    };
                    return Err(SurfaceError::new(status_error_code(request.download_type, outcome, request.error_code), detail));
                }
            } else if !response.status().is_success() {
                let outcome = http_outcome(response.status(), response.headers());
                attempt.finish(outcome);
                return Err(SurfaceError::new(status_error_code(request.download_type, outcome, request.error_code), format!("could not fetch LiDAR response: HTTP {}", response.status())));
            }
            let headers = response.headers().clone();
            progress.activity(super::batch_activity::Phase::Receiving, &current_url);
            if response
                .content_length()
                .is_some_and(|length| length > request.max_response_bytes as u64)
            {
                attempt.finish(Outcome::InvalidData);
                return Err(too_large("LiDAR response exceeds admitted byte allowance"));
            }
            if let (Some(total), Progress::Single { registration, .. }) =
                (response.content_length(), &progress)
            {
                download_tracker::update_download_total_bytes(&registration.0, total as usize);
            }
            // Headers and any transport-owned read-ahead remain bounded by
            // HTTP_SLOTS and its workspace allowance. Declared lengths let a
            // tiny asset fit even when the caller permits a much larger one.
            let capacity = response
                .content_length()
                .map(|length| length as usize)
                .unwrap_or(request.max_response_bytes);
            let reservation = capacity
                .checked_add(RESPONSE_BODY_OVERHEAD_BYTES)
                .filter(|amount| *amount <= transport.byte_limit)
                .ok_or_else(|| {
                    too_large("LiDAR response cannot fit the aggregate transport budget")
                })?;
            let mut charge = waiting
                .wait(
                    transport
                        .bytes
                        .clone()
                        .acquire_many_owned(reservation as u32),
                    Some(ticket),
                )
                .await?
                .map_err(|error| too_large(error.to_string()))?;
            let mut bytes = Vec::new();
            // One allocation avoids an unaccounted old+new Vec during growth.
            // Unknown-length bodies conservatively reserve their entire cap.
            bytes.try_reserve_exact(capacity).map_err(|error| {
                too_large(format!("could not allocate LiDAR response: {error}"))
            })?;
            if bytes.capacity() > capacity {
                return Err(too_large("LiDAR buffer capacity exceeds admission"));
            }
            loop {
                let chunk = match waiting.wait(response.chunk(), Some(ticket)).await {
                    Ok(Ok(chunk)) => chunk,
                    Ok(Err(error)) => {
                        attempt.finish(Outcome::Transport);
                        return Err(SurfaceError::new(
                            SurfaceErrorCode::ProviderUnavailable,
                            format!("could not read LiDAR response: {}", error.without_url()),
                        ));
                    }
                    Err(error) => {
                        let outcome = wait_failure(&waiting, &error);
                        attempt.finish(outcome);
                        return Err(wait_error(error, outcome));
                    }
                };
                let Some(chunk) = chunk else { break };
                let Some(required) = bytes
                    .len()
                    .checked_add(chunk.len())
                    .filter(|size| *size <= capacity)
                else {
                    attempt.finish(Outcome::InvalidData);
                    return Err(too_large("streamed LiDAR response exceeds admitted byte allowance"));
                };
                debug_assert!(required <= bytes.capacity());
                bytes.extend_from_slice(&chunk);
                progress.report(bytes.len(), chunk.len(), false);
            }
            waiting.check()?;
            progress.report(bytes.len(), 0, true);
            attempt.finish(Outcome::Success);
            let unused = charge.num_permits() - (bytes.capacity() + RESPONSE_BODY_OVERHEAD_BYTES);
            drop(charge.split(unused));
            Ok(HttpResponse { headers, body: ResponseBody { bytes, _charge: charge } })
        })
    }

    fn wait_failure(waiting: &Waiting<'_>, error: &SurfaceError) -> Outcome {
        if !is_refusal(error.code)
            && Instant::now() >= waiting.deadline
            && download_tracker::control_state() == DownloadControlState::Running
        {
            Outcome::Transport
        } else {
            Outcome::Canceled
        }
    }

    fn wait_error(mut error: SurfaceError, outcome: Outcome) -> SurfaceError {
        if outcome == Outcome::Transport {
            error.code = SurfaceErrorCode::ProviderUnavailable;
        }
        error
    }

    /// Admits a new shared [`TrackedBatch`] under `interest`'s generation. Blocks until the
    /// tracker allows a start (so it waits while paused); worker threads only.
    #[cfg(test)]
    pub(crate) fn new_batch_controlled(
        request: &TransferRequest<'_>,
        interest: &dyn TransferInterest,
    ) -> SurfaceResult<Arc<TrackedBatch>> {
        request.validate()?;
        let waiting = Waiting::new(interest, request.timeout, request.error_code);
        waiting.check()?;
        let transport = TRANSPORT.as_ref().map_err(Clone::clone)?;
        let _pending = transport
            .pending
            .try_acquire()
            .map_err(|_| too_large("LiDAR transport queue is full"))?;
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(SurfaceError::new(
                request.error_code,
                "LiDAR batch creation needs a native worker",
            ));
        }
        let ticket = runtime()?.block_on(waiting.ready(None))?;
        let _trigger = request
            .download_type
            .starts_with("LiDAR")
            .then(super::set_lidar_trigger);
        Ok(TrackedBatch::with_ticket(
            request.download_type,
            request.bounds,
            request.resolution,
            ticket,
        ))
    }

    /// [`tracked_get_controlled`] followed by JSON parsing. Parsing reads in 4 KiB steps that
    /// re-check cancellation, so a large document stays interruptible.
    #[cfg(test)]
    pub(crate) fn tracked_get_json_controlled<T: serde::de::DeserializeOwned>(
        request: &TransferRequest<'_>,
        interest: &dyn TransferInterest,
    ) -> SurfaceResult<T> {
        request.validate()?;
        let waiting = Waiting::new(interest, request.timeout, request.error_code);
        let body = tracked_get_controlled(request, interest)?;
        struct CheckedReader<'a, 'b> {
            bytes: &'a [u8],
            waiting: &'a Waiting<'b>,
        }
        impl Read for CheckedReader<'_, '_> {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                self.waiting.check().map_err(std::io::Error::other)?;
                let count = output.len().min(self.bytes.len()).min(4096);
                output[..count].copy_from_slice(&self.bytes[..count]);
                self.bytes = &self.bytes[count..];
                Ok(count)
            }
        }
        let parsed = serde_json::from_reader(std::io::BufReader::with_capacity(
            4096,
            CheckedReader {
                bytes: body.as_slice(),
                waiting: &waiting,
            },
        ));
        waiting.check()?;
        parsed.map_err(|error| {
            SurfaceError::new(request.error_code, format!("invalid LiDAR JSON: {error}"))
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use reqwest::dns::Resolve;
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        #[test]
        fn controlled_batch_admission_uses_the_finite_pending_budget() {
            let _guard = super::super::super::cache::TEST_ROOT_GUARD
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let transport = TRANSPORT.as_ref().unwrap();
            let _occupied = transport
                .pending
                .try_acquire_many(MAX_PENDING_REQUESTS as u32)
                .unwrap();
            let interest = crate::engine::lidar::control::SurfaceControl::new(
                crate::engine::lidar::control::JobCancellation::from_flag(Arc::new(
                    AtomicBool::new(false),
                )),
                download_tracker::cancel_all_generation(),
            );
            let request = TransferRequest {
                url: "http://127.0.0.1:1/test",
                download_type: "test",
                bounds: world_bounds(),
                resolution: "test",
                error_code: SurfaceErrorCode::PdalFailed,
                timeout: Duration::from_millis(100),
                max_response_bytes: 1,
            };
            assert!(matches!(
                new_batch_controlled(&request, &interest),
                Err(SurfaceError {
                    code: SurfaceErrorCode::SurfaceTooLarge,
                    ..
                })
            ));
        }

        #[test]
        fn canceled_dns_waiters_cannot_queue_more_os_calls() {
            let _guard = super::super::super::cache::TEST_ROOT_GUARD
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let released = Arc::new(AtomicBool::new(false));
            struct Release(Arc<AtomicBool>);
            impl Drop for Release {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }
            let _release = Release(released.clone());
            let calls = Arc::new(AtomicUsize::new(0));
            let counted = calls.clone();
            let gate = released.clone();
            let resolver = BoundedResolver {
                slots: Arc::new(Semaphore::new(DNS_SLOTS)),
                submitted: Arc::new(AtomicUsize::new(0)),
                resolve_host: Arc::new(move |_| {
                    counted.fetch_add(1, Ordering::Relaxed);
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !gate.load(Ordering::Acquire) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Ok(vec!["127.0.0.1:0".parse().unwrap()])
                }),
            };
            let runtime = runtime().unwrap();
            for _ in 0..12 {
                let future = resolver.resolve("synthetic.invalid".parse().unwrap());
                let result = runtime.block_on(async {
                    tokio::time::timeout(Duration::from_millis(40), future).await
                });
                assert!(
                    result.is_err(),
                    "OS resolver must stay blocked behind test barrier"
                );
            }
            assert_eq!(calls.load(Ordering::Relaxed), DNS_SLOTS);
            assert_eq!(
                resolver.submitted.load(Ordering::Relaxed),
                DNS_SLOTS,
                "canceled DNS calls accumulated in the blocking queue"
            );
            assert_eq!(
                resolver.slots.available_permits(),
                0,
                "a canceled waiter released a still-running OS call's permit"
            );
            released.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(2);
            while resolver.slots.available_permits() != DNS_SLOTS && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(resolver.slots.available_permits(), DNS_SLOTS);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn raster_memory_response_growth_refuses_old_plus_new_above_remaining_budget() {
        use super::super::surface::memory;
        let mut bytes = Vec::new();
        super::reserve_body_bounded(&mut bytes, 300, 512, "fixture").unwrap();
        bytes.resize(300, 7);
        let capacity = bytes.capacity();
        let error = memory::with_available((capacity + 301 + 64 * 1024 - 1) as u64, || {
            super::reserve_body_bounded(&mut bytes, 1, 512, "fixture")
        })
        .unwrap_err();
        assert_eq!(error.code, super::SurfaceErrorCode::SurfaceTooLarge);
        assert_eq!(bytes.capacity(), capacity);
        assert_eq!(bytes, vec![7; 300]);
        // The geometric target (512) does not fit, but exact growth (301)
        // does. A low allowance must not reject this valid increment.
        memory::with_available((capacity + 301 + 64 * 1024) as u64, || {
            super::reserve_body_bounded(&mut bytes, 1, 512, "fixture")
        })
        .unwrap();
        assert_eq!(bytes.capacity(), 301);
    }

    #[test]
    fn raster_memory_response_growth_retains_only_admitted_capacity() {
        let mut bytes = Vec::new();
        super::reserve_body_bounded(&mut bytes, 300, 512, "fixture").unwrap();
        bytes.resize(300, 0);
        super::reserve_body_bounded(&mut bytes, 1, 512, "fixture").unwrap();
        assert!(bytes.capacity() <= 512);
        bytes.resize(512, 0);
        assert_eq!(
            super::reserve_body_bounded(&mut bytes, 1, 512, "fixture")
                .unwrap_err()
                .code,
            super::SurfaceErrorCode::SurfaceTooLarge
        );
    }
    use super::*;

    /// Work Offline has to mean no LiDAR bytes. This used to call `reqwest`
    /// directly, so an offline session still streamed point clouds.
    #[test]
    fn work_offline_refuses_a_lidar_fetch_without_touching_the_network() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous = download_tracker::control_state();
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_millis(1))
            .build()
            .expect("test client");

        download_tracker::set_offline(true);
        let result = tracked_get(
            &client,
            // Unroutable: reaching the network at all would time out rather
            // than return, so a pass here proves the refusal came first.
            "http://127.0.0.1:1/ept.json",
            "LiDAR point cloud",
            world_bounds(),
            "1.0 m DSM",
            SurfaceErrorCode::PdalFailed,
        );
        download_tracker::set_offline(previous == DownloadControlState::Offline);
        if previous == DownloadControlState::Paused {
            download_tracker::pause_all();
        }

        let error = result.expect_err("offline mode allowed a LiDAR fetch");
        assert_eq!(error.code, SurfaceErrorCode::DownloadsOffline);
        assert!(
            is_refusal(error.code),
            "an offline refusal must abort the surface, not leave a hole in it"
        );
    }
}

#[cfg(test)]
mod controlled_tests {
    use super::super::control::{JobCancellation, SurfaceControl, TransferInterest};
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::time::{Duration, Instant};

    #[derive(Clone, Copy)]
    enum Reply {
        Immediate,
        HeadersWait,
        BodyWait,
        Chunked,
        Json,
        TransientThenSuccess,
        Unavailable,
        Missing,
        RateLimited,
        Redirect,
    }

    struct DownloadState(DownloadControlState);
    impl DownloadState {
        fn running() -> Self {
            let previous = Self(download_tracker::control_state());
            download_tracker::resume_all();
            previous
        }
    }
    impl Drop for DownloadState {
        fn drop(&mut self) {
            match self.0 {
                DownloadControlState::Running => download_tracker::resume_all(),
                DownloadControlState::Paused => {
                    download_tracker::resume_all();
                    download_tracker::pause_all();
                }
                DownloadControlState::Offline => download_tracker::set_offline(true),
            }
        }
    }

    struct Server {
        url: String,
        requests: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
        ready: std::sync::mpsc::Receiver<()>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl Server {
        fn new() -> Self {
            Self::with_reply(Reply::Immediate)
        }

        fn with_reply(reply: Reply) -> Self {
            Self::with_destination(reply, None)
        }

        fn with_destination(reply: Reply, destination: Option<String>) -> Self {
            Self::with_read_timeout(reply, destination, Duration::from_millis(200))
        }

        /// `read_timeout` bounds each socket read, so a client that connects and then stalls
        /// longer than this is dropped. Tests that deliberately delay their request raise it.
        fn with_read_timeout(
            reply: Reply,
            destination: Option<String>,
            read_timeout: Duration,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}/test", listener.local_addr().unwrap());
            let requests = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let count = requests.clone();
            let stopped = stop.clone();
            let release = Arc::new(AtomicBool::new(false));
            let released = release.clone();
            let (ready_tx, ready) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                // The owner may pause between requests; only an individual
                // exchange expires. Drop stops and joins this worker.
                while !stopped.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut socket, _)) => {
                            count.fetch_add(1, Ordering::Relaxed);
                            // Winsock accept inherits the listener's mode.
                            // Timeouts must govern reads, not an early WouldBlock.
                            socket.set_nonblocking(false).unwrap();
                            socket.set_read_timeout(Some(read_timeout)).unwrap();
                            socket
                                .set_write_timeout(Some(Duration::from_millis(200)))
                                .unwrap();
                            let deadline = Instant::now() + Duration::from_secs(5);
                            let mut header = [0_u8; 4096];
                            let mut length = 0;
                            let mut complete = false;
                            while length < header.len()
                                && !stopped.load(Ordering::Acquire)
                                && Instant::now() < deadline
                            {
                                match socket.read(&mut header[length..]) {
                                    Ok(0) | Err(_) => break,
                                    Ok(count) => length += count,
                                }
                                if header[..length].windows(4).any(|part| part == b"\r\n\r\n") {
                                    complete = true;
                                    break;
                                }
                            }
                            if !complete || stopped.load(Ordering::Acquire) {
                                continue;
                            }
                            if matches!(reply, Reply::BodyWait) {
                                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n1");
                            }
                            let _ = ready_tx.send(());
                            if matches!(reply, Reply::BodyWait | Reply::HeadersWait) {
                                while !stopped.load(Ordering::Acquire)
                                    && !released.load(Ordering::Acquire)
                                    && Instant::now() < deadline
                                {
                                    std::thread::sleep(Duration::from_millis(2));
                                }
                            }
                            if stopped.load(Ordering::Acquire) {
                                break;
                            }
                            let redirect = destination.as_ref().map(|destination| format!("HTTP/1.1 302 Found\r\nLocation: {destination}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"));
                            let response: &[u8] = match reply {
                                Reply::Redirect => redirect.as_ref().unwrap().as_bytes(),
                                Reply::TransientThenSuccess if count.load(Ordering::Relaxed) == 1 => b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                Reply::Unavailable => b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                Reply::Missing => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                Reply::RateLimited => b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                Reply::BodyWait => b"2345678",
                                Reply::Chunked => b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n8\r\n12345678\r\n0\r\n\r\n",
                                Reply::Json => b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"value\":7}",
                                _ => b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n12345678",
                            };
                            let _ = socket.write_all(response);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("localhost accept: {error}"),
                    }
                }
            });
            Self {
                url,
                requests,
                stop,
                release,
                ready,
                worker: Some(worker),
            }
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(worker) = self.worker.take() {
                worker.join().unwrap();
            }
        }
    }

    fn fetch(
        url: &str,
        cancel: Arc<AtomicBool>,
        limit: usize,
    ) -> SurfaceResult<controlled::ResponseBody> {
        let control = super::super::control::SurfaceControl::new(
            super::super::control::JobCancellation::from_flag(cancel),
            download_tracker::cancel_all_generation(),
        );
        controlled::tracked_get_controlled(&request(url, limit), &control)
    }

    fn request(url: &str, limit: usize) -> controlled::TransferRequest<'_> {
        controlled::TransferRequest {
            url,
            download_type: "test",
            bounds: world_bounds(),
            resolution: "test",
            error_code: SurfaceErrorCode::PdalFailed,
            timeout: Duration::from_secs(3),
            max_response_bytes: limit,
        }
    }

    fn active_control(flag: &Arc<AtomicBool>) -> SurfaceControl {
        SurfaceControl::new(
            JobCancellation::from_flag(flag.clone()),
            download_tracker::cancel_all_generation(),
        )
    }

    #[test]
    fn land_cover_transport_preserves_request_trigger() {
        // Other transport tests pause or cancel every download in the process.
        // Hold the shared guard until DownloadState has restored the prior mode.
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::with_reply(Reply::HeadersWait);
        let url = server.url.clone();
        let worker = std::thread::spawn(move || {
            let cancel = Arc::new(AtomicBool::new(false));
            let control = active_control(&cancel);
            let mut request = request(&url, 64);
            request.download_type = "LandCover";
            download_tracker::with_download_trigger(DownloadTrigger::UserRequestedLandCover, || {
                controlled::tracked_get_controlled(&request, &control)
            })
        });
        server.ready.recv_timeout(Duration::from_secs(2)).unwrap();
        let entry = download_tracker::get_active_downloads()
            .into_iter()
            .find(|entry| entry.uri.as_deref() == Some(server.url.as_str()))
            .unwrap();
        server.release.store(true, Ordering::Release);
        worker.join().unwrap().unwrap();
        assert_eq!(entry.download_type, "LandCover");
        assert_eq!(entry.trigger, DownloadTrigger::UserRequestedLandCover);
    }

    fn assert_cancel_during(reply: Reply, pause: bool, cancel_all: bool, offline: bool) {
        let _state = DownloadState::running();
        let server = Server::with_reply(reply);
        let cancel = Arc::new(AtomicBool::new(false));
        let control = active_control(&cancel);
        let url = server.url.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            sender
                .send(controlled::tracked_get_controlled(
                    &request(&url, 64),
                    &control,
                ))
                .unwrap()
        });
        server
            .ready
            .recv_timeout(Duration::from_secs(2))
            .expect("server did not receive request");
        if pause {
            download_tracker::pause_all();
        }
        if offline {
            download_tracker::set_offline(true);
        }
        if cancel_all {
            download_tracker::cancel_all();
        } else {
            cancel.store(true, Ordering::Release);
        }
        let result = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("cancel waited for a silent server or Resume");
        assert_eq!(result.unwrap_err().code, SurfaceErrorCode::Canceled);
        assert!(!server.release.load(Ordering::Acquire));
        assert_eq!(server.requests.load(Ordering::Relaxed), 1);
        worker.join().unwrap();
        assert!(
            download_tracker::get_active_downloads()
                .iter()
                .all(|d| d.uri.as_deref() != Some(server.url.as_str()))
        );
    }

    #[test]
    fn controlled_silent_headers_and_body_waits_are_interruptible() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_cancel_during(Reply::HeadersWait, false, false, false);
        assert_cancel_during(Reply::BodyWait, false, false, false);
    }

    #[test]
    fn controlled_paused_and_offline_body_waits_cancel_without_resume() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_cancel_during(Reply::BodyWait, true, false, false);
        assert_cancel_during(Reply::BodyWait, false, false, true);
        assert_cancel_during(Reply::HeadersWait, true, true, false);
    }

    #[test]
    fn controlled_cold_pause_offline_and_stale_generation_send_no_request() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let control = active_control(&cancel);
        download_tracker::set_offline(true);
        assert_eq!(
            controlled::tracked_get_controlled(&request(&server.url, 64), &control)
                .unwrap_err()
                .code,
            SurfaceErrorCode::DownloadsOffline
        );
        download_tracker::resume_all();
        download_tracker::pause_all();
        let url = server.url.clone();
        let worker_control = control.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            sender
                .send(controlled::tracked_get_controlled(
                    &request(&url, 64),
                    &worker_control,
                ))
                .unwrap()
        });
        assert!(receiver.recv_timeout(Duration::from_millis(75)).is_err());
        cancel.store(true, Ordering::Release);
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap_err()
                .code,
            SurfaceErrorCode::Canceled
        );
        worker.join().unwrap();
        download_tracker::resume_all();
        let control = active_control(&Arc::new(AtomicBool::new(false)));
        download_tracker::cancel_all();
        assert_eq!(
            controlled::tracked_get_controlled(&request(&server.url, 64), &control)
                .unwrap_err()
                .code,
            SurfaceErrorCode::Canceled
        );
        assert_eq!(server.requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn controlled_streaming_unknown_length_obeys_the_same_byte_limit() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::with_reply(Reply::Chunked);
        assert_eq!(
            fetch(&server.url, Arc::new(AtomicBool::new(false)), 4)
                .unwrap_err()
                .code,
            SurfaceErrorCode::SurfaceTooLarge
        );
    }

    struct SharedInterest {
        first: Arc<AtomicBool>,
        second: Arc<AtomicBool>,
        generation: u64,
    }
    impl TransferInterest for SharedInterest {
        fn is_interested(&self) -> bool {
            !self.first.load(Ordering::Acquire) || !self.second.load(Ordering::Acquire)
        }
        fn download_generation(&self) -> u64 {
            self.generation
        }
    }

    #[test]
    fn controlled_shared_interest_survives_one_consumer_then_stops_at_zero() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        for cancel_both in [false, true] {
            let server = Server::with_reply(Reply::BodyWait);
            let first = Arc::new(AtomicBool::new(false));
            let second = Arc::new(AtomicBool::new(false));
            let interest = SharedInterest {
                first: first.clone(),
                second: second.clone(),
                generation: download_tracker::cancel_all_generation(),
            };
            let url = server.url.clone();
            let (sender, receiver) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                sender
                    .send(controlled::tracked_get_controlled(
                        &request(&url, 64),
                        &interest,
                    ))
                    .unwrap()
            });
            server.ready.recv_timeout(Duration::from_secs(2)).unwrap();
            first.store(true, Ordering::Release);
            assert!(
                receiver.recv_timeout(Duration::from_millis(100)).is_err(),
                "one canceled waiter stopped a useful transfer"
            );
            if cancel_both {
                second.store(true, Ordering::Release);
            } else {
                server.release.store(true, Ordering::Release);
            }
            let result = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
            if cancel_both {
                assert_eq!(result.unwrap_err().code, SurfaceErrorCode::Canceled);
            } else {
                assert_eq!(result.unwrap().as_slice(), b"12345678");
            }
            assert_eq!(server.requests.load(Ordering::Relaxed), 1);
            worker.join().unwrap();
        }
    }

    #[test]
    fn controlled_localhost_fixture_waits_for_request_headers() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // The client deliberately holds its request back; a loaded runner can stall it for
        // longer than the default 200 ms header read, which would drop the connection.
        let server = Server::with_read_timeout(Reply::Immediate, None, Duration::from_secs(2));
        let address = server
            .url
            .strip_prefix("http://")
            .unwrap()
            .strip_suffix("/test")
            .unwrap();
        let mut socket = std::net::TcpStream::connect(address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while server.requests.load(Ordering::Relaxed) == 0 {
            assert!(
                Instant::now() < deadline,
                "fixture did not accept the socket"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            matches!(
                server.ready.recv_timeout(Duration::from_millis(50)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "fixture processed a request before its headers arrived"
        );
        socket
            .write_all(b"GET /test HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = [0_u8; 256];
        let mut length = 0;
        loop {
            assert!(
                length < response.len(),
                "fixture response exceeded its bound"
            );
            let count = socket.read(&mut response[length..]).unwrap();
            if count == 0 {
                break;
            }
            length += count;
        }
        assert!(response[..length].ends_with(b"\r\n\r\n12345678"));
    }

    #[test]
    fn controlled_localhost_fixture_serves_retries_until_its_owner_drops() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let _state = DownloadState::running();
        let server = Server::new();
        let cancel = Arc::new(AtomicBool::new(false));
        assert_eq!(
            fetch(&server.url, cancel.clone(), 64).unwrap().as_slice(),
            b"12345678"
        );
        // A fixture remains owned during the idle/retry phase. This exceeds
        // its former unrelated five-second absolute server lifetime.
        std::thread::sleep(Duration::from_millis(5_250));
        assert_eq!(
            fetch(&server.url, cancel, 64).unwrap().as_slice(),
            b"12345678"
        );
        assert_eq!(server.requests.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn controlled_payload_charge_survives_the_last_shared_reader() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::new();
        let budget = 8 + controlled::RESPONSE_BODY_OVERHEAD_BYTES;
        let transport = Arc::new(controlled::Transport::new(budget).unwrap());
        let control = active_control(&Arc::new(AtomicBool::new(false)));
        let body = Arc::new(
            controlled::run(&request(&server.url, 16), &control, None, &transport).unwrap(),
        );
        assert_eq!(body.as_slice(), b"12345678");
        assert_eq!(body.reserved_bytes(), budget);
        assert!(body.capacity_bytes() <= body.reserved_bytes());
        let retained = body.clone();
        drop(body);
        assert_eq!(transport.bytes.available_permits(), 0);
        let cancel = Arc::new(AtomicBool::new(false));
        let pending_control = active_control(&cancel);
        let url = server.url.clone();
        let worker_transport = transport.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            sender
                .send(controlled::run(
                    &request(&url, 16),
                    &pending_control,
                    None,
                    &worker_transport,
                ))
                .unwrap()
        });
        let early = receiver.recv_timeout(Duration::from_millis(75));
        assert!(
            matches!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
            "body admission did not wait for retained charge: {early:?}; available={}, requests={}, state={:?}",
            transport.bytes.available_permits(),
            server.requests.load(Ordering::Relaxed),
            download_tracker::control_state()
        );
        // Header reception precedes exact body-byte admission; a bounded
        // transport read-ahead is charged separately from the retained body.
        assert!(server.requests.load(Ordering::Relaxed) <= 2);
        cancel.store(true, Ordering::Release);
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap_err()
                .code,
            SurfaceErrorCode::Canceled
        );
        worker.join().unwrap();
        drop(retained);
        assert_eq!(transport.bytes.available_permits(), budget);
        assert_eq!(transport.slots.available_permits(), controlled::HTTP_SLOTS);
        let retried =
            controlled::run(&request(&server.url, 16), &control, None, &transport).unwrap();
        assert_eq!(retried.as_slice(), b"12345678");
        drop(retried);
        assert_eq!(transport.bytes.available_permits(), budget);
    }

    #[test]
    fn controlled_json_and_batch_share_control_without_blocking_progress() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::with_reply(Reply::Json);
        let control = active_control(&Arc::new(AtomicBool::new(false)));
        let value: serde_json::Value =
            controlled::tracked_get_json_controlled(&request(&server.url, 64), &control).unwrap();
        assert_eq!(value["value"], 7);
        let batch = controlled::new_batch_controlled(&request(&server.url, 64), &control).unwrap();
        let body = controlled::batched_get_controlled(&request(&server.url, 64), &batch, &control)
            .unwrap();
        assert_eq!(body.as_slice(), b"{\"value\":7}");
        assert_eq!(batch.total_downloaded.load(Ordering::Relaxed), 11);
        download_tracker::cancel_all();
        let new_control = active_control(&Arc::new(AtomicBool::new(false)));
        assert_eq!(
            controlled::batched_get_controlled(&request(&server.url, 64), &batch, &new_control)
                .unwrap_err()
                .code,
            SurfaceErrorCode::Canceled
        );
        assert_eq!(server.requests.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn controlled_pre_canceled_cold_request_sends_nothing() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::new();
        let result = fetch(&server.url, Arc::new(AtomicBool::new(true)), 64);
        assert_eq!(result.unwrap_err().code, SurfaceErrorCode::Canceled);
        assert_eq!(server.requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn controlled_body_limit_is_a_fatal_resource_refusal() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::new();
        let result = fetch(&server.url, Arc::new(AtomicBool::new(false)), 4);
        let error = result.unwrap_err();
        assert_eq!(error.code, SurfaceErrorCode::SurfaceTooLarge, "{error}");
        assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn controlled_pending_queue_has_finite_admission_before_network() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::new();
        let transport = controlled::Transport::new(64).unwrap();
        let _occupied = transport
            .pending
            .try_acquire_many(controlled::MAX_PENDING_REQUESTS as u32)
            .unwrap();
        let control = active_control(&Arc::new(AtomicBool::new(false)));
        let result = controlled::run(&request(&server.url, 64), &control, None, &transport);
        assert_eq!(result.unwrap_err().code, SurfaceErrorCode::SurfaceTooLarge);
        assert_eq!(server.requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn controlled_small_completed_bodies_release_unused_ceiling() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::new();
        let per_body = 8 + controlled::RESPONSE_BODY_OVERHEAD_BYTES;
        let transport = controlled::Transport::new(3 * per_body).unwrap();
        let control = active_control(&Arc::new(AtomicBool::new(false)));
        let mut held = Vec::new();
        for _ in 0..3 {
            let body = controlled::run(&request(&server.url, 1024), &control, None, &transport)
                .expect("a small declared body must fit beside retained small bodies");
            assert_eq!(body.as_slice(), b"12345678");
            assert_eq!(
                body.reserved_bytes(),
                body.capacity_bytes() + controlled::RESPONSE_BODY_OVERHEAD_BYTES
            );
            held.push(Arc::new(body));
        }
        assert_eq!(transport.bytes.available_permits(), 0);
        assert_eq!(server.requests.load(Ordering::Relaxed), 3);
        drop(held);
        assert_eq!(transport.bytes.available_permits(), 3 * per_body);
    }

    #[test]
    fn controlled_json_rejects_invalid_timeout_before_deadline_arithmetic() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::new();
        let control = active_control(&Arc::new(AtomicBool::new(false)));
        let mut request = request(&server.url, 64);
        request.timeout = Duration::MAX;
        let result =
            controlled::tracked_get_json_controlled::<serde_json::Value>(&request, &control);
        assert_eq!(result.unwrap_err().code, SurfaceErrorCode::PdalFailed);
        assert_eq!(server.requests.load(Ordering::Relaxed), 0);
    }

    fn resilient_fetch(server: &Server, cancel: Option<&AtomicBool>) -> SurfaceResult<Vec<u8>> {
        tile_get(
            &server.url,
            "LiDAR fixture",
            world_bounds(),
            "test",
            None,
            cancel,
        )
        .map(|body| body.as_slice().to_vec())
    }

    #[test]
    fn tile_retries_transient_failure_then_returns_bytes() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::with_reply(Reply::TransientThenSuccess);
        assert_eq!(resilient_fetch(&server, None).unwrap(), b"12345678");
        assert_eq!(server.requests.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn tile_retry_budget_is_finite_and_missing_objects_are_not_retried() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let unavailable = Server::with_reply(Reply::Unavailable);
        assert_eq!(
            resilient_fetch(&unavailable, None).unwrap_err().code,
            SurfaceErrorCode::ProviderUnavailable
        );
        assert_eq!(unavailable.requests.load(Ordering::Relaxed), 2);
        assert_eq!(
            resilient_fetch(&unavailable, None).unwrap_err().code,
            SurfaceErrorCode::ProviderUnavailable
        );
        assert_eq!(unavailable.requests.load(Ordering::Relaxed), 2);
        let missing = Server::with_reply(Reply::Missing);
        assert_eq!(
            resilient_fetch(&missing, None).unwrap_err().code,
            SurfaceErrorCode::AssetMissing
        );
        assert_eq!(missing.requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn mirror_success_confirms_that_a_missing_object_was_expected() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let missing = Server::with_reply(Reply::Missing);
        let healthy = Server::new();
        let mirrors = [missing.url.clone(), healthy.url.clone()];
        let response = super::super::mirrors::fetch_first(&mirrors, |url| {
            tile_get(url, "LiDAR fixture", world_bounds(), "test", None, None)
        })
        .unwrap();
        assert_eq!(response.as_slice(), b"12345678");
        assert_eq!(missing.requests.load(Ordering::Relaxed), 1);
        let origin = reqwest::Url::parse(&missing.url)
            .unwrap()
            .origin()
            .ascii_serialization();
        let rows = crate::engine::source_health::snapshot();
        let row = rows
            .iter()
            .find(|row| row.dataset == "LiDAR" && row.endpoint == origin)
            .unwrap();
        assert_eq!(row.expected_missing, 1);
        assert_eq!(row.missing, 0);
    }

    #[test]
    fn tile_observes_cancellation_while_provider_is_silent() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::with_reply(Reply::HeadersWait);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let url = server.url.clone();
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            send.send(tile_get(
                &url,
                "LiDAR fixture",
                world_bounds(),
                "test",
                None,
                Some(&worker_cancel),
            ))
            .unwrap();
        });
        server.ready.recv_timeout(Duration::from_secs(2)).unwrap();
        cancel.store(true, Ordering::Release);
        assert_eq!(
            receive
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap_err()
                .code,
            SurfaceErrorCode::Canceled
        );
        worker.join().unwrap();
        assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn retry_after_prevents_immediate_retries_and_provider_aliases_share_slots() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::with_reply(Reply::RateLimited);
        assert_eq!(
            resilient_fetch(&server, None).unwrap_err().code,
            SurfaceErrorCode::ProviderUnavailable
        );
        assert_eq!(server.requests.load(Ordering::Relaxed), 1);
        let transport = controlled::Transport::new(1024).unwrap();
        let canonical = transport
            .host_slots("https://s3-us-west-2.amazonaws.com/usgs-lidar-public/project/ept.json");
        let _occupied = canonical.try_acquire_many(2).unwrap();
        let alias = transport
            .host_slots("https://usgs-lidar-public.s3.us-west-2.amazonaws.com/other/ept.json");
        assert!(alias.try_acquire().is_err());
        assert!(
            transport
                .host_slots("https://independent.example/ept.json")
                .try_acquire()
                .is_ok()
        );
    }

    #[test]
    fn redirect_waits_for_the_destination_host_limit() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let destination = Server::new();
        let origin = Server::with_destination(Reply::Redirect, Some(destination.url.clone()));
        let transport = Arc::new(controlled::Transport::new(1024).unwrap());
        let slots = transport.host_slots(&destination.url);
        let occupied = slots.try_acquire_many(2).unwrap();
        let worker_transport = transport.clone();
        let url = origin.url.clone();
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let cancel = Arc::new(AtomicBool::new(false));
            send.send(controlled::run(
                &request(&url, 64),
                &active_control(&cancel),
                None,
                &worker_transport,
            ))
            .unwrap();
        });
        origin.ready.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            receive.recv_timeout(Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        assert_eq!(destination.requests.load(Ordering::Relaxed), 0);
        drop(occupied);
        assert_eq!(
            receive
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap()
                .as_slice(),
            b"12345678"
        );
        worker.join().unwrap();
        assert_eq!(destination.requests.load(Ordering::Relaxed), 1);
        assert_eq!(transport.slots.available_permits(), controlled::HTTP_SLOTS);
    }

    #[test]
    fn retry_after_understands_seconds_and_http_dates() {
        assert_eq!(
            retry_after(&"7".parse().unwrap()),
            Some(Duration::from_secs(7))
        );
        let future =
            httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(62));
        let delay = retry_after(&future.parse().unwrap()).unwrap();
        assert!(delay >= Duration::from_secs(60) && delay <= Duration::from_secs(62));
        assert!(retry_after(&"invalid".parse().unwrap()).is_none());
    }

    #[test]
    fn queued_transfer_observes_a_cooldown_issued_during_admission() {
        let _guard = super::super::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = DownloadState::running();
        let server = Server::new();
        let transport = Arc::new(controlled::Transport::new(1024).unwrap());
        let slots = transport.host_slots(&server.url);
        let occupied = slots.try_acquire_many(2).unwrap();
        let worker_transport = transport.clone();
        let url = server.url.clone();
        let worker = std::thread::spawn(move || {
            let cancel = Arc::new(AtomicBool::new(false));
            controlled::run(
                &request(&url, 64),
                &active_control(&cancel),
                None,
                &worker_transport,
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while transport.pending.available_permits() == controlled::MAX_PENDING_REQUESTS {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        health_source("test", &server.url).defer(Duration::from_secs(60));
        drop(occupied);
        assert_eq!(
            worker.join().unwrap().unwrap_err().code,
            SurfaceErrorCode::ProviderUnavailable
        );
        assert_eq!(server.requests.load(Ordering::Relaxed), 0);
    }
}
