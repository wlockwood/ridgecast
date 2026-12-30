//! Session-local download health and mirror selection.

mod availability;
use super::terrain::RasterBounds;
pub use availability::Observations;
pub use availability::{AreaDataRequest, LayerAvailability, availability_for_area};
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
use std::collections::{HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

const MAX_SOURCES: usize = 256;
const MAX_RECENT: usize = 8;
const FAILURE_WINDOW: Duration = Duration::from_secs(120);
const PROBE_BUSY: Duration = Duration::from_secs(1);
static HEALTH: LazyLock<Mutex<Health>> = LazyLock::new(Mutex::default);

fn health() -> MutexGuard<'static, Health> {
    HEALTH.lock().unwrap_or_else(|error| error.into_inner())
}

#[derive(Clone)]
pub struct Source {
    key: SourceKey,
    backend: String,
    bounds: Option<RasterBounds>,
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct SourceKey {
    dataset: &'static str,
    endpoint: String,
}

impl Source {
    pub fn new(dataset: &'static str, url: &str) -> Self {
        let endpoint = reqwest::Url::parse(url)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .map_or_else(
                || "Invalid endpoint".into(),
                |url| url.origin().ascii_serialization(),
            );
        let backend = if endpoint == "Invalid endpoint" {
            endpoint.clone()
        } else {
            super::lidar::mirrors::resilience::host_group(url)
        };
        // Path-style storage URLs can address several independent buckets on
        // the same origin. Keep their telemetry distinct as well as admission.
        let endpoint = if backend != endpoint
            && (endpoint.starts_with("https://s3.") || endpoint.starts_with("https://s3-"))
        {
            format!("{endpoint} ({backend})")
        } else {
            endpoint
        };
        Self {
            key: SourceKey { dataset, endpoint },
            backend,
            bounds: None,
        }
    }

    pub fn with_bounds(mut self, bounds: RasterBounds) -> Self {
        if bounds.east - bounds.west < 360.0 || bounds.north - bounds.south < 180.0 {
            self.bounds = Some(bounds);
        }
        self
    }

    pub(crate) fn note(&self, description: &'static str) {
        let now = Instant::now();
        health()
            .row(self, now)
            .event(now, description.into(), self.bounds);
    }

    pub fn remaining(&self) -> Duration {
        health()
            .backends
            .get(&self.backend)
            .map_or(Duration::ZERO, |backend| backend.deferral(Instant::now()))
    }

    /// Fast rejection before joining a transport queue. Admission still checks
    /// again after taking a transport permit.
    pub(crate) fn check_deferral(&self) -> Result<(), Duration> {
        health().check_deferral(self, Instant::now())
    }

    pub(crate) fn routing_rank(&self) -> (u8, u32) {
        let health = health();
        let now = Instant::now();
        (
            health.admission_priority(&self.backend, now),
            health.rows.get(&self.key).map_or(0, |row| row.strikes(now)),
        )
    }

    pub(crate) fn defer(&self, delay: Duration) {
        let now = Instant::now();
        let mut health = health();
        health.evict_backends(&self.backend, now);
        if health.backends.len() < MAX_SOURCES || health.backends.contains_key(&self.backend) {
            let backend = health.backends.entry(self.backend.clone()).or_default();
            backend.cool_down(now + delay.max(PROBE_BUSY));
            health.row(self, now);
        }
    }

    /// Acquire only after cache, cancellation, and transport admission checks.
    pub fn admit(&self) -> Result<Attempt, Duration> {
        #[cfg(test)]
        TEST_REQUESTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let now = Instant::now();
        health().admit(self, now).map(|lease| Attempt {
            source: Some(self.clone()),
            lease,
        })
    }

    /// An equivalent endpoint validated the very object this endpoint reported missing.
    pub(crate) fn confirm_expected_miss(&self) {
        let now = Instant::now();
        if let Some(row) = health().rows.get_mut(&self.key)
            && row.missing > 0
        {
            row.missing -= 1;
            row.count(Outcome::ExpectedMissing, now, self.bounds);
        }
    }

    /// A transport delivered a body but the adapter rejected its contents.
    pub(crate) fn reject_delivered_data(&self) {
        let now = Instant::now();
        if let Some(row) = health().rows.get_mut(&self.key)
            && row.success > 0
        {
            row.success -= 1;
            row.count(Outcome::InvalidData, now, self.bounds);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Missing,
    ExpectedMissing,
    Transport,
    Http(u16),
    HttpRetry(u16, Duration),
    RateLimited(Option<Duration>),
    InvalidData,
    LocalError,
    Canceled,
    Redirect,
}

impl Outcome {
    pub(crate) fn is_transient(self) -> bool {
        matches!(
            self,
            Self::Transport | Self::Http(500..=599) | Self::HttpRetry(..) | Self::RateLimited(_)
        )
    }

    pub(crate) fn retry_after(self) -> Option<Duration> {
        match self {
            Self::HttpRetry(_, delay) => Some(delay),
            Self::RateLimited(delay) => Some(delay.unwrap_or(Duration::from_secs(30))),
            _ => None,
        }
    }

    fn detail(self) -> Option<String> {
        Some(match self {
            Self::Success => "Data received".into(),
            Self::Missing => "No data returned".into(),
            Self::ExpectedMissing => "Expected data missing".into(),
            Self::Transport => "Connection, timeout, or interrupted transfer".into(),
            Self::Http(code) | Self::HttpRetry(code, _) => format!("HTTP {code}"),
            Self::RateLimited(_) => "Rate limited (HTTP 429)".into(),
            Self::InvalidData => "Invalid or unexpected response".into(),
            Self::LocalError => "Local storage or resource error".into(),
            Self::Canceled | Self::Redirect => return None,
        })
    }
}

pub(crate) fn retry_after(value: &HeaderValue) -> Option<Duration> {
    let value = value.to_str().ok()?.trim();
    let delay = if let Ok(seconds) = value.parse::<u64>() {
        Duration::from_secs(seconds)
    } else {
        httpdate::parse_http_date(value)
            .ok()?
            .duration_since(SystemTime::now())
            .unwrap_or_default()
    };
    // Keep even unreasonable upstream deadlines representable on platform clocks.
    Some(delay.min(Duration::from_secs(366 * 24 * 60 * 60)))
}

pub fn http_outcome(status: reqwest::StatusCode, headers: &HeaderMap) -> Outcome {
    let code = status.as_u16();
    let delay = headers.get(RETRY_AFTER).and_then(retry_after);
    match code {
        404 | 410 => Outcome::Missing,
        429 => Outcome::RateLimited(delay),
        500..=599 if delay.is_some() => Outcome::HttpRetry(code, delay.unwrap_or_default()),
        200..=299 => Outcome::InvalidData,
        _ => Outcome::Http(code),
    }
}

pub struct Attempt {
    source: Option<Source>,
    lease: Lease,
}

#[cfg(test)]
pub(crate) static TEST_REQUESTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

impl Attempt {
    pub fn finish(mut self, outcome: Outcome) {
        self.resolve(outcome);
    }

    fn resolve(&mut self, outcome: Outcome) {
        if let Some(source) = self.source.take() {
            health().finish(&source, self.lease, outcome, Instant::now());
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.resolve(Outcome::Canceled);
    }
}

#[derive(Clone, Copy, Default)]
struct Lease {
    epoch: u64,
    probe: bool,
    tracked: bool,
}

#[derive(Default)]
struct Backend {
    active: usize,
    epoch: u64,
    failures: u32,
    last_failure: Option<Instant>,
    until: Option<Instant>,
    probing: bool,
}

impl Backend {
    fn remaining(&self, now: Instant) -> Duration {
        self.until
            .map_or(Duration::ZERO, |until| until.saturating_duration_since(now))
    }

    fn deferral(&self, now: Instant) -> Duration {
        self.remaining(now).max(if self.probing {
            PROBE_BUSY
        } else {
            Duration::ZERO
        })
    }

    fn cool_down(&mut self, until: Instant) {
        self.until = Some(self.until.map_or(until, |previous| previous.max(until)));
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn finish(&mut self, lease: Lease, outcome: Outcome, now: Instant) {
        self.active = self.active.saturating_sub(1);
        if lease.probe {
            self.probing = false;
        }
        if matches!(outcome, Outcome::Canceled | Outcome::LocalError) {
            return;
        }
        if outcome.is_transient() {
            let explicit_delay = outcome.retry_after();
            // A late request admitted before this outage can extend a server deadline.
            // Ordinary late results leave the current cooldown and probe alone.
            if self.epoch != lease.epoch && explicit_delay.is_none() {
                return;
            }
            if self.until.is_none()
                && self
                    .last_failure
                    .is_some_and(|last| now.duration_since(last) > FAILURE_WINDOW)
            {
                self.failures = 0;
            }
            self.failures = self.failures.saturating_add(1);
            self.last_failure = Some(now);
            if lease.probe || self.failures >= 2 || explicit_delay.is_some() {
                let backoff = Duration::from_secs(15 << self.failures.saturating_sub(2).min(4));
                let delay = explicit_delay
                    .unwrap_or(backoff)
                    .max(Duration::from_secs(1));
                self.cool_down(now + delay);
            }
        } else if self.epoch == lease.epoch {
            // Any ordinary HTTP response confirms transport recovery. Object
            // coverage and content quality have independent counters and weights.
            self.until = None;
            self.failures = 0;
            self.last_failure = None;
        }
    }
}

#[derive(Default)]
struct Row {
    backend: String,
    selected: u64,
    success: u64,
    missing: u64,
    expected_missing: u64,
    failed: u64,
    local_error: u64,
    deferred: u64,
    strikes: u32,
    last_strike: Option<Instant>,
    touched: Option<Instant>,
    recent: VecDeque<RecordedEvent>,
}

struct RecordedEvent {
    time: Instant,
    description: String,
    bounds: Option<RasterBounds>,
}

impl Row {
    fn strikes(&self, now: Instant) -> u32 {
        self.last_strike
            .filter(|last| now.duration_since(*last) <= FAILURE_WINDOW)
            .map_or(0, |_| self.strikes)
    }

    fn strike(&mut self, now: Instant) {
        self.strikes = (self.strikes(now) + 1).min(4);
        self.last_strike = Some(now);
    }

    fn event(&mut self, now: Instant, description: String, bounds: Option<RasterBounds>) {
        if self.recent.len() == MAX_RECENT {
            self.recent.pop_front();
        }
        self.recent.push_back(RecordedEvent {
            time: now,
            description,
            bounds,
        });
    }

    fn count(&mut self, outcome: Outcome, now: Instant, bounds: Option<RasterBounds>) {
        self.touched = Some(now);
        let counter = match outcome {
            Outcome::Success => {
                self.strikes = self.strikes(now).saturating_sub(1);
                &mut self.success
            }
            Outcome::Missing => &mut self.missing,
            Outcome::ExpectedMissing => {
                self.strike(now);
                &mut self.expected_missing
            }
            Outcome::LocalError => &mut self.local_error,
            Outcome::Canceled | Outcome::Redirect => return,
            _ => {
                self.strike(now);
                &mut self.failed
            }
        };
        *counter = counter.saturating_add(1);
        if let Some(detail) = outcome.detail() {
            self.event(now, detail, bounds);
        }
    }
}

#[derive(Default)]
struct Health {
    downloads: VecDeque<availability::Download>,
    rows: HashMap<SourceKey, Row>,
    backends: HashMap<String, Backend>,
}

impl Health {
    fn row(&mut self, source: &Source, now: Instant) -> &mut Row {
        if self.rows.len() >= MAX_SOURCES
            && !self.rows.contains_key(&source.key)
            && let Some(key) = self
                .rows
                .iter()
                .min_by_key(|(_, row)| row.touched)
                .map(|(key, _)| key.clone())
        {
            self.rows.remove(&key);
        }
        let row = self.rows.entry(source.key.clone()).or_insert_with(|| Row {
            backend: source.backend.clone(),
            ..Row::default()
        });
        row.touched = Some(now);
        row
    }

    fn evict_backends(&mut self, backend: &str, now: Instant) {
        if !self.backends.contains_key(backend) && self.backends.len() >= MAX_SOURCES {
            self.backends.retain(|_, backend| {
                backend.active > 0
                    || backend.probing
                    || !backend.remaining(now).is_zero()
                    || backend
                        .last_failure
                        .is_some_and(|last| now.duration_since(last) < FAILURE_WINDOW)
            });
        }
    }

    fn check_deferral(&mut self, source: &Source, now: Instant) -> Result<(), Duration> {
        let remaining = self
            .backends
            .get(&source.backend)
            .map_or(Duration::ZERO, |backend| backend.deferral(now));
        if remaining.is_zero() {
            Ok(())
        } else {
            let row = self.row(source, now);
            row.deferred = row.deferred.saturating_add(1);
            if source.bounds.is_some()
                && !row.recent.back().is_some_and(|event| {
                    event.bounds == source.bounds
                        && event.description == "Deferred during source cooldown"
                })
            {
                row.event(now, "Deferred during source cooldown".into(), source.bounds);
            }
            Err(remaining)
        }
    }

    fn admit(&mut self, source: &Source, now: Instant) -> Result<Lease, Duration> {
        self.check_deferral(source, now)?;
        self.evict_backends(&source.backend, now);
        let lease =
            if self.backends.len() < MAX_SOURCES || self.backends.contains_key(&source.backend) {
                let backend = self.backends.entry(source.backend.clone()).or_default();
                let probe = backend.until.is_some();
                backend.probing = probe;
                backend.active += 1;
                Lease {
                    epoch: backend.epoch,
                    probe,
                    tracked: true,
                }
            } else {
                Lease::default()
            };
        let row = self.row(source, now);
        row.selected = row.selected.saturating_add(1);
        Ok(lease)
    }

    fn finish(&mut self, source: &Source, lease: Lease, outcome: Outcome, now: Instant) {
        if lease.tracked
            && let Some(backend) = self.backends.get_mut(&source.backend)
        {
            backend.finish(lease, outcome, now);
        }
        self.row(source, now).count(outcome, now, source.bounds);
    }

    fn weight(&self, source: &Source, priority: usize, now: Instant) -> f64 {
        let base = match priority {
            0 => 4.0,
            1 => 3.0,
            _ => 2.0,
        };
        let strikes = self.rows.get(&source.key).map_or(0, |row| row.strikes(now));
        base / f64::from(1u32 << (strikes * 2))
    }

    fn admission_priority(&self, backend: &str, now: Instant) -> u8 {
        match self.backends.get(backend) {
            Some(state) if state.probing || !state.remaining(now).is_zero() => 2,
            Some(state) if state.until.is_some() => 0,
            _ => 1,
        }
    }
}

/// Weighted rendezvous selection spreads distinct objects while preserving the
/// same first choice for concurrent callers using the same inputs. Aliases get
/// one share and are retried after independent backends.
pub(crate) fn weighted_order(object: &str, choices: &[Source]) -> Vec<usize> {
    let health = health();
    let now = Instant::now();
    let mut groups = Vec::<(&str, Vec<usize>)>::new();
    for (index, source) in choices.iter().enumerate() {
        if let Some((_, members)) = groups
            .iter_mut()
            .find(|(backend, _)| *backend == source.backend)
        {
            members.push(index);
        } else {
            groups.push((&source.backend, vec![index]));
        }
    }
    let mut ranks: Vec<_> = groups
        .into_iter()
        .enumerate()
        .map(|(priority, (backend, mut members))| {
            members.sort_by_key(|index| {
                health
                    .rows
                    .get(&choices[*index].key)
                    .map_or(0, |row| row.strikes(now))
            });
            let mut hash = DefaultHasher::new();
            (object, backend).hash(&mut hash);
            let uniform = ((hash.finish() >> 12) as f64 + 1.0) / ((1u64 << 52) as f64 + 1.0);
            let score = -uniform.ln() / health.weight(&choices[members[0]], priority, now);
            (health.admission_priority(backend, now), score, members)
        })
        .collect();
    ranks.sort_by(
        |(left_deferred, left_score, _), (right_deferred, right_score, _)| {
            left_deferred
                .cmp(right_deferred)
                .then_with(|| left_score.total_cmp(right_score))
        },
    );
    let mut order: Vec<_> = ranks.iter().map(|(_, _, members)| members[0]).collect();
    order.extend(
        ranks
            .into_iter()
            .flat_map(|(_, _, members)| members.into_iter().skip(1)),
    );
    order
}

pub struct SourceSnapshot {
    pub dataset: &'static str,
    pub endpoint: String,
    pub success: u64,
    pub missing: u64,
    pub expected_missing: u64,
    pub failed: u64,
    pub local_error: u64,
    pub deferred: u64,
    pub selected: u64,
    pub retry_in: Duration,
    pub probing: bool,
    pub recent: Vec<SourceEvent>,
}

pub struct SourceEvent {
    pub age: Duration,
    pub description: String,
}

impl RecordedEvent {
    fn summary(&self, now: Instant) -> SourceEvent {
        SourceEvent {
            age: now.duration_since(self.time),
            description: self.description.clone(),
        }
    }
}

pub fn recent_at_point(lat: f64, lon: f64) -> Vec<(&'static str, String, SourceEvent)> {
    let health = health();
    let now = Instant::now();
    let mut matching: Vec<_> = health
        .rows
        .iter()
        .flat_map(|(key, row)| {
            row.recent
                .iter()
                .filter(move |event| {
                    event.bounds.is_some_and(|bounds| {
                        if bounds.west > bounds.east {
                            lat >= bounds.south
                                && lat <= bounds.north
                                && (lon >= bounds.west || lon <= bounds.east)
                        } else {
                            bounds.contains(lat, lon)
                        }
                    })
                })
                .map(move |event| (key, event))
        })
        .collect();
    matching.sort_unstable_by_key(|(_, event)| std::cmp::Reverse(event.time));
    matching
        .into_iter()
        .take(12)
        .map(|(key, event)| (key.dataset, key.endpoint.clone(), event.summary(now)))
        .collect()
}

pub fn snapshot() -> Vec<SourceSnapshot> {
    let health = health();
    let now = Instant::now();
    let mut rows: Vec<_> = health
        .rows
        .iter()
        .map(|(key, row)| {
            let backend = health.backends.get(&row.backend);
            SourceSnapshot {
                dataset: key.dataset,
                endpoint: key.endpoint.clone(),
                success: row.success,
                missing: row.missing,
                expected_missing: row.expected_missing,
                failed: row.failed,
                local_error: row.local_error,
                deferred: row.deferred,
                selected: row.selected,
                retry_in: backend.map_or(Duration::ZERO, |state| state.remaining(now)),
                probing: backend.is_some_and(|state| state.probing),
                recent: row
                    .recent
                    .iter()
                    .rev()
                    .map(|event| event.summary(now))
                    .collect(),
            }
        })
        .collect();
    rows.sort_by(|left, right| {
        (left.dataset, &left.endpoint).cmp(&(right.dataset, &right.endpoint))
    });
    rows
}

pub fn cooldown_count() -> usize {
    let now = Instant::now();
    health()
        .backends
        .values()
        .filter(|backend| backend.probing || !backend.remaining(now).is_zero())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cooldown_is_shared_by_aliases_and_admits_only_one_recovery_probe() {
        let first = Source::new("test-alias", "https://adaptive-test.s3.amazonaws.com/a");
        let alias = Source::new(
            "test-alias",
            "https://s3.us-east-1.amazonaws.com/adaptive-test/b",
        );
        let other = Source::new("test-alias", "https://independent.example/c");
        let now = Instant::now();
        let mut health = Health::default();
        let stale = health.admit(&first, now).unwrap();
        let limited = health.admit(&first, now).unwrap();
        health.finish(
            &first,
            limited,
            Outcome::RateLimited(Some(Duration::from_secs(60))),
            now,
        );
        health.finish(&first, stale, Outcome::Success, now);
        assert_eq!(
            health.admit(&alias, now).err(),
            Some(Duration::from_secs(60))
        );
        assert!(health.admit(&other, now).is_ok());
        let recovered = now + Duration::from_secs(60);
        let probe = health.admit(&alias, recovered).unwrap();
        assert!(probe.probe);
        assert!(health.admit(&first, recovered).is_err());
        health.finish(&alias, probe, Outcome::Canceled, recovered);
        let probe = health.admit(&first, recovered).unwrap();
        assert!(probe.probe);
        health.finish(&first, probe, Outcome::Missing, recovered);
        assert!(!health.admit(&alias, recovered).unwrap().probe);
        assert_eq!(health.rows[&first.key].missing, 1);
        assert_eq!(health.rows[&first.key].failed, 1);
    }

    #[test]
    fn failure_penalty_decays_and_misses_need_expectation_evidence() {
        let source = Source::new("test-quality", "https://quality.example/tiles");
        let now = Instant::now();
        let mut health = Health::default();
        let mut complete = |outcome| {
            let lease = health.admit(&source, now).unwrap();
            health.finish(&source, lease, outcome, now);
            health.weight(&source, 0, now)
        };
        assert_eq!(complete(Outcome::Missing), 4.0);
        assert_eq!(complete(Outcome::ExpectedMissing), 1.0);
        assert_eq!(complete(Outcome::Http(403)), 0.25);
        assert_eq!(
            health.weight(&source, 0, now + FAILURE_WINDOW + PROBE_BUSY),
            4.0
        );
        assert_eq!(health.admission_priority(&source.backend, now), 1);
    }

    #[test]
    fn weights_spread_distinct_objects_and_preserve_affinity() {
        let mirrors = [
            Source::new("test-weight", "https://primary.example/assets/a"),
            Source::new("test-weight", "https://sibling.example/assets/a"),
            Source::new("test-weight", "https://third.example/assets/a"),
        ];
        let mut picks = [0; 3];
        for tile in 0..3000 {
            let tile = format!("terrain/{tile}");
            let first = weighted_order(&tile, &mirrors);
            assert_eq!(first, weighted_order(&tile, &mirrors));
            picks[first[0]] += 1;
        }
        assert!(
            picks[0] > picks[1] && picks[1] > picks[2] && picks[2] > 400,
            "{picks:?}"
        );
        assert!(picks[0] < 1800, "{picks:?}");

        mirrors[0].admit().unwrap().finish(Outcome::Http(403));
        let after_failure = (0..3000)
            .filter(|tile| weighted_order(&format!("terrain/{tile}"), &mirrors)[0] == 0)
            .count();
        assert!(after_failure * 2 < picks[0], "{after_failure} vs {picks:?}");
    }

    #[test]
    fn point_events_include_wrapped_bounds_without_sharing_query_parameters() {
        let source = Source::new("test-wrap", "https://wrap.example/asset?token=secret")
            .with_bounds(RasterBounds {
                west: 178.0,
                east: -178.0,
                south: 51.0,
                north: 52.0,
            });
        source.admit().unwrap().finish(Outcome::Missing);
        for longitude in [179.0, -179.0] {
            let matches = recent_at_point(51.5, longitude);
            assert!(
                matches
                    .iter()
                    .any(|(dataset, endpoint, _)| *dataset == "test-wrap"
                        && endpoint == "https://wrap.example")
            );
        }
        assert!(
            !recent_at_point(51.5, 0.0)
                .iter()
                .any(|(dataset, _, _)| *dataset == "test-wrap")
        );
    }
}
