//! Resolution of public EPT LiDAR acquisitions covering a link corridor.
//!
//! The previous implementation demanded a *single* acquisition containing both
//! terminals, which silently refused most long or state-boundary links. This
//! resolver instead finds the newest deterministic set of acquisitions that
//! together cover the buffered corridor, and reports a structured coverage
//! error when none of them cover the requested geometry. ITM/DSM can safely use
//! partial coverage because missing cells retain categorical NLCD clutter; raw
//! LiDAR elevation is never spliced into the terrain profile.

use super::{PairRequest, SurfaceError, SurfaceErrorCode, SurfaceResult, cache, geometry};
use crate::engine::download_tracker;
use crate::engine::propagation::DsmSource;
use geometry::LocalFrame;
use lru::LruCache;
use serde::{Deserialize, Serialize};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[cfg(test)]
const NOAA_STAC_URL: &str =
    "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/stac/catalog.json";

/// Catalog coverage is a bounded probe estimate, not a guarantee of measured
/// cells at DSM resolution. Each requested span gets its own probes, including
/// spans shorter than this spacing.
const COVERAGE_SAMPLE_SPACING_M: f64 = 250.0;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcquisitionPolygon {
    pub exterior: Vec<(f64, f64)>,
    #[serde(default)]
    pub interiors: Vec<Vec<(f64, f64)>>,
}

impl AcquisitionPolygon {
    fn contains(&self, lon: f64, lat: f64) -> bool {
        point_in_ring(&self.exterior, lon, lat)
            && !self
                .interiors
                .iter()
                .any(|ring| point_in_ring(ring, lon, lat))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Acquisition {
    /// Stable provider identifier, used in cache keys and the batch report.
    pub id: String,
    /// Best-known acquisition year, parsed from the identifier when the catalog
    /// does not publish a date.
    pub year: u16,
    pub ept_url: String,
    pub source: DsmSource,
    /// Legacy exterior rings in WGS84 `(lon, lat)`. New entries also carry the
    /// grouped polygons; old caches remain readable without inventing holes.
    #[serde(default)]
    pub rings: Vec<Vec<(f64, f64)>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub polygons: Vec<AcquisitionPolygon>,
    #[serde(default)]
    pub point_count: Option<u64>,
}

impl Acquisition {
    fn contains(&self, lon: f64, lat: f64) -> bool {
        if self.polygons.is_empty() {
            self.rings.iter().any(|ring| point_in_ring(ring, lon, lat))
        } else {
            self.polygons
                .iter()
                .any(|polygon| polygon.contains(lon, lat))
        }
    }
}

/// What the catalog resolver found for one corridor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CorridorCoverage {
    pub acquisitions: Vec<Acquisition>,
    pub covered_fraction: f64,
    /// False when discovery missed an item or reused a legacy/partial entry.
    /// Derived surfaces must retain this flag so online reuse can retry them.
    #[serde(default)]
    pub catalog_complete: bool,
}

impl CorridorCoverage {
    /// Sorted acquisition IDs, so the result is order-independent for identity and display.
    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .acquisitions
            .iter()
            .map(|acquisition| acquisition.id.clone())
            .collect();
        ids.sort();
        ids
    }
}

/// Resolves the acquisitions covering a request's corridor, using the cache when
/// possible.
///
/// Blocking network I/O when the cached answer is missing or marked incomplete: call from a
/// worker. Errs with `NoAcquisitionCoverage` (provider fully queried, nothing usable),
/// `CatalogUnavailable`, `DownloadsOffline` or `Canceled`; a usable cached answer is returned
/// instead of the first two when the provider cannot be reached.
pub fn resolve(request: &PairRequest, cancel: &Arc<AtomicBool>) -> SurfaceResult<CorridorCoverage> {
    request.validate()?;
    super::sources::ensure_loaded_on_worker();
    let root_url = super::sources::native_discovery_url(request.dsm_source);
    let key = cache::catalog_key_for_discovery_url(request, &root_url);
    resolve_with_key(request, cancel, &key, || {
        let client = client()?;
        match request.dsm_source {
            DsmSource::Usgs3dep => usgs_candidates(&client, request, &root_url),
            DsmSource::NoaaDigitalCoast => noaa_candidates(&client, request, cancel, &root_url),
        }
    })
}

/// `resolve` with the provider fetch injected. A complete cached answer short-circuits the
/// fetch; an incomplete one is merged into the fresh selection and rewritten.
#[cfg(test)]
fn resolve_with(
    request: &PairRequest,
    cancel: &Arc<AtomicBool>,
    fetch: impl FnOnce() -> SurfaceResult<cache::CatalogEntry>,
) -> SurfaceResult<CorridorCoverage> {
    let key = cache::catalog_key(request);
    resolve_with_key(request, cancel, &key, fetch)
}

fn resolve_with_key(
    request: &PairRequest,
    cancel: &Arc<AtomicBool>,
    key: &str,
    fetch: impl FnOnce() -> SurfaceResult<cache::CatalogEntry>,
) -> SurfaceResult<CorridorCoverage> {
    request.validate()?;
    let generation = download_tracker::current_download_generation();
    ensure_active(cancel, generation)?;
    let frame = LocalFrame::for_pair(request);
    let cached = cache::load_catalog(key)
        .map(|entry| {
            let mut coverage = evaluate_coverage(request, &frame, entry.acquisitions);
            coverage.catalog_complete = entry.complete;
            coverage
        })
        .filter(has_usable_coverage);
    ensure_active(cancel, generation)?;
    if let Some(coverage) = &cached
        && coverage.catalog_complete
    {
        return Ok(coverage.clone());
    }
    if cached.is_none() && cache::is_uncovered_catalog(key) {
        return Err(SurfaceError::new(
            SurfaceErrorCode::NoAcquisitionCoverage,
            format!(
                "{} has no usable coverage for this corridor",
                request.dsm_source.label()
            ),
        ));
    }

    let result = fetch();
    ensure_active(cancel, generation)?;
    let mut selection = match result {
        Ok(selection) => selection,
        // Cached measurements remain useful offline and during an outage;
        // their incomplete flag ensures the next online attempt tries again.
        Err(error)
            if matches!(
                error.code,
                SurfaceErrorCode::DownloadsOffline
                    | SurfaceErrorCode::CatalogUnavailable
                    | SurfaceErrorCode::ProviderUnavailable
            ) =>
        {
            return cached.ok_or(error);
        }
        Err(error) => return Err(error),
    };
    if !selection.complete
        && let Some(cached) = cached
    {
        for acquisition in cached.acquisitions {
            if !selection
                .acquisitions
                .iter()
                .any(|candidate| candidate.id == acquisition.id)
            {
                selection.acquisitions.push(acquisition);
            }
        }
    }
    let mut coverage = evaluate_coverage(request, &frame, selection.acquisitions);
    coverage.catalog_complete = selection.complete;
    ensure_active(cancel, generation)?;
    if !has_usable_coverage(&coverage) {
        if selection.complete {
            cache::store_uncovered_catalog(key);
        }
        return Err(SurfaceError::new(
            if selection.complete {
                SurfaceErrorCode::NoAcquisitionCoverage
            } else {
                SurfaceErrorCode::CatalogUnavailable
            },
            format!(
                "{} has no usable coverage for this corridor",
                request.dsm_source.label()
            ),
        ));
    }
    cache::remove_uncovered_catalog(key);
    cache::store_catalog(
        key,
        &cache::CatalogEntry {
            acquisitions: coverage.acquisitions.clone(),
            complete: selection.complete,
        },
    );
    Ok(coverage)
}

/// Canceled if this call's flag is set or `cancel_all` ran since `generation` was captured.
fn ensure_active(cancel: &AtomicBool, generation: u64) -> SurfaceResult<()> {
    if cancel.load(Ordering::Relaxed) || !download_tracker::is_cancel_generation_current(generation)
    {
        Err(SurfaceError::canceled())
    } else {
        Ok(())
    }
}

/// ITM keeps categorical clutter wherever the paired DSM/DTM is absent, so any
/// measured coverage is useful. Requiring an acquisition as well as a positive
/// fraction prevents context-only catalog hits from creating an empty surface.
fn has_usable_coverage(coverage: &CorridorCoverage) -> bool {
    coverage.covered_fraction > 0.0 && !coverage.acquisitions.is_empty()
}

/// Chooses the deterministic set of acquisitions that win at least one corridor sample
/// (newest first), and reports the fraction of required samples that some acquisition covers.
///
/// Overlaps resolve deterministically: for each sample the newest acquisition
/// wins, and ties break on the identifier, so two runs of the same corridor
/// always mosaic the same way.
pub(crate) fn evaluate_coverage(
    request: &PairRequest,
    frame: &LocalFrame,
    mut candidates: Vec<Acquisition>,
) -> CorridorCoverage {
    // Cached catalog geometry is also untrusted. Reject an entire polygon if
    // an invalid hole would otherwise silently become surveyed ground.
    candidates.retain(|candidate| {
        if candidate.polygons.is_empty() {
            !candidate.rings.is_empty()
                && candidate
                    .rings
                    .iter()
                    .all(|ring| valid_geographic_ring(ring))
        } else {
            candidate.polygons.iter().all(|polygon| {
                valid_geographic_ring(&polygon.exterior)
                    && polygon
                        .interiors
                        .iter()
                        .all(|ring| valid_geographic_ring(ring))
            })
        }
    });
    candidates.sort_by(|left, right| {
        right
            .year
            .cmp(&left.year)
            .then_with(|| left.id.cmp(&right.id))
    });

    let samples = corridor_samples(request, frame);
    if samples.is_empty() {
        return CorridorCoverage {
            acquisitions: Vec::new(),
            covered_fraction: 0.0,
            catalog_complete: true,
        };
    }

    let mut chosen: Vec<Acquisition> = Vec::new();
    let mut required_total = 0usize;
    let mut required_covered = 0usize;
    for sample in &samples {
        if sample.required {
            required_total += 1;
        }
        let Some(acquisition) = candidates
            .iter()
            .find(|candidate| candidate.contains(sample.lon, sample.lat))
        else {
            continue;
        };
        if sample.required {
            required_covered += 1;
        }
        // Context samples still pull their survey into the set, so the crop
        // gets real data out to its margin wherever one exists.
        if !chosen.iter().any(|entry| entry.id == acquisition.id) {
            chosen.push(acquisition.clone());
        }
    }
    // Raster sampling takes the first measured acquisition at an overlap, so
    // preserve the same newest-first priority used to choose each sample.
    // `ids()` sorts separately where order is only for display/cache metadata.
    chosen.sort_by(|left, right| {
        right
            .year
            .cmp(&left.year)
            .then_with(|| left.id.cmp(&right.id))
    });

    CorridorCoverage {
        acquisitions: chosen,
        catalog_complete: true,
        covered_fraction: if required_total == 0 {
            0.0
        } else {
            required_covered as f64 / required_total as f64
        },
    }
}

/// One coverage probe point.
///
/// `required` separates the corridor/footprint used to report the hybrid
/// percentage from the padding around it. The contextual rectangle is a margin:
/// it still drives acquisition *selection*, so a neighbouring survey gets
/// fetched when one exists, but it does not dilute the percentage shown for the
/// geometry that actually contributes to the answer.
#[derive(Clone, Copy, Debug)]
struct CoverageSample {
    lon: f64,
    lat: f64,
    required: bool,
}

/// Samples the buffered corridor: the center line plus both edges, so a survey
/// that clips one side of the corridor is detected rather than assumed away.
fn corridor_samples(request: &PairRequest, frame: &LocalFrame) -> Vec<CoverageSample> {
    let length = request.distance_m.max(1.0);
    let (ax, ay) = frame.forward(request.a.lat, request.a.lon);
    let (bx, by) = frame.forward(request.b.lat, request.b.lon);
    let (dx, dy) = (bx - ax, by - ay);
    let norm = dx.hypot(dy).max(1e-6);
    let (nx, ny) = (-dy / norm, dx / norm);
    let half = request.corridor_half_width_m;

    let mut samples = Vec::new();
    if !request.surface_footprints_only {
        for (from, to) in requested_spans(request) {
            let steps =
                ((length * (to - from) / COVERAGE_SAMPLE_SPACING_M).ceil() as usize).clamp(2, 512);
            for step in 0..=steps {
                let t = from + (to - from) * step as f64 / steps as f64;
                let (x, y) = (ax + dx * t, ay + dy * t);
                for offset in [-half, 0.0, half] {
                    let (lat, lon) = frame.inverse(x + nx * offset, y + ny * offset);
                    samples.push(CoverageSample {
                        lon,
                        lat,
                        required: true,
                    });
                }
            }
        }
    }
    // Terminal land-cover footprints are part of the PDAL query, not merely a
    // rendering hint. Sampling their edges prevents a survey that covers the
    // center line but only half of a bounded ITM blob from being selected as
    // complete. Long edges receive intermediate samples at the same spacing as
    // the corridor.
    for ring in &request.clutter_footprints {
        for ((lon_a, lat_a), (lon_b, lat_b)) in ring
            .iter()
            .zip(ring.iter().cycle().skip(1))
            .take(ring.len())
        {
            let edge_length =
                crate::engine::terrain::haversine_distance_m(*lat_a, *lon_a, *lat_b, *lon_b);
            let edge_steps =
                ((edge_length / COVERAGE_SAMPLE_SPACING_M).ceil() as usize).clamp(1, 512);
            for step in 0..=edge_steps {
                let t = step as f64 / edge_steps as f64;
                samples.push(CoverageSample {
                    lon: geometry::interpolate_lon(*lon_a, *lon_b, t),
                    lat: lat_a + (lat_b - lat_a) * t,
                    required: true,
                });
            }
        }
        // Edges alone miss a survey entirely inside a footprint, including an
        // older acquisition supplying a newer acquisition's interior hole.
        let local: Vec<_> = ring
            .iter()
            .map(|&(lon, lat)| frame.forward(lat, lon))
            .collect();
        if let Some((min_x, max_x, min_y, max_y)) =
            geometry::crop_envelope(std::slice::from_ref(&local))
        {
            // At most 64 * 64 interior probes per footprint. Sample cell
            // centers and clip them to the actual ring, including concavities.
            let columns =
                (((max_x - min_x) / COVERAGE_SAMPLE_SPACING_M).ceil() as usize).clamp(1, 64);
            let rows = (((max_y - min_y) / COVERAGE_SAMPLE_SPACING_M).ceil() as usize).clamp(1, 64);
            for row in 0..rows {
                for column in 0..columns {
                    let x = min_x + (max_x - min_x) * (column as f64 + 0.5) / columns as f64;
                    let y = min_y + (max_y - min_y) * (row as f64 + 0.5) / rows as f64;
                    let (lat, lon) = frame.inverse(x, y);
                    if point_in_ring(ring, lon, lat) {
                        samples.push(CoverageSample {
                            lon,
                            lat,
                            required: true,
                        });
                    }
                }
            }
        }
    }
    // The DSM/DTM builder prepares a contextual rectangle rather than the
    // narrow source geometry. Its perimeter participates in acquisition
    // selection so a cached catalog result cannot cover the corridor while
    // leaving the newly requested context empty — but it is advisory, because
    // padding that runs off the edge of a survey is not a defect in the link.
    if request.surface_context_m > 0.0 && !request.clutter_footprints.is_empty() {
        for ring in geometry::surface_rings(request, frame) {
            for edge in ring.windows(2) {
                let [(x_a, y_a), (x_b, y_b)] = edge else {
                    continue;
                };
                let edge_length = (x_b - x_a).hypot(y_b - y_a);
                let edge_steps =
                    ((edge_length / COVERAGE_SAMPLE_SPACING_M).ceil() as usize).clamp(1, 512);
                for step in 0..=edge_steps {
                    let t = step as f64 / edge_steps as f64;
                    let (lat, lon) = frame.inverse(x_a + (x_b - x_a) * t, y_a + (y_b - y_a) * t);
                    samples.push(CoverageSample {
                        lon,
                        lat,
                        required: false,
                    });
                }
            }
        }
    }
    samples
}

/// Canonical union of requested corridor intervals (fractions of the corridor, `from < to`).
/// Ordering, duplicate spans, and subdivisions of the same interval do not change the
/// requested ground. Non-finite and empty spans are dropped.
pub(super) fn requested_spans(request: &PairRequest) -> Vec<(f64, f64)> {
    let mut spans: Vec<_> = request
        .corridor_spans
        .iter()
        .copied()
        .filter(|(from, to)| from.is_finite() && to.is_finite() && to > from)
        .collect();
    spans.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (from, to) in spans {
        if let Some(last) = merged.last_mut()
            && from <= last.1
        {
            last.1 = last.1.max(to);
        } else {
            merged.push((from, to));
        }
    }
    merged
}

/// Blocking HTTP client for catalog documents (10 s connect, 45 s total timeout).
fn client() -> SurfaceResult<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(45))
        .user_agent(concat!("RidgeCast/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| {
            SurfaceError::new(
                SurfaceErrorCode::CatalogUnavailable,
                format!("could not initialize the LiDAR catalog client: {error}"),
            )
        })
}

fn get_json(client: &reqwest::blocking::Client, url: &str) -> SurfaceResult<serde_json::Value> {
    // Catalog documents are nationwide, so there are no useful bounds to show
    // beside them in the Downloads window.
    super::net::tracked_get_json(
        client,
        url,
        "LiDAR catalog",
        super::net::world_bounds(),
        SurfaceErrorCode::CatalogUnavailable,
    )
}

/// Caches a whole catalog document in memory for the session.
///
/// Failures are deliberately not cached: a transient network outage must not
/// disable high-detail validation for the rest of the session.
fn cached_catalog(
    cache: &'static OnceLock<Mutex<Option<CatalogDocument>>>,
    client: &reqwest::blocking::Client,
    url: &str,
) -> SurfaceResult<Arc<serde_json::Value>> {
    let cache = cache.get_or_init(|| Mutex::new(None));
    if let Some((cached_url, value)) = cache
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        && cached_url == url
    {
        return Ok(value);
    }
    let value = Arc::new(get_json(client, url)?);
    *cache.lock().unwrap_or_else(|error| error.into_inner()) =
        Some((url.to_string(), value.clone()));
    Ok(value)
}

/// Session cache of parsed per-item provider records, so repeated corridor queries in one
/// area do not refetch STAC items. Bounded by entry count, estimated bytes and a TTL.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ProviderItemKey {
    pub(crate) source: DsmSource,
    pub(crate) root_url: String,
    pub(crate) item_url: String,
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedItemRecord {
    pub(crate) acquisition: Option<Acquisition>,
    pub(crate) fetched_at: std::time::Instant,
    pub(crate) bytes: usize,
}

pub(crate) struct ProviderItemIndex {
    cache: LruCache<ProviderItemKey, ParsedItemRecord>,
    total_bytes: usize,
    max_bytes: usize,
    ttl: Duration,
}

impl ProviderItemIndex {
    pub(crate) fn new(capacity: usize, max_bytes: usize, ttl: Duration) -> Self {
        let non_zero_cap = NonZeroUsize::new(capacity.max(1)).unwrap();
        Self {
            cache: LruCache::new(non_zero_cap),
            total_bytes: 0,
            max_bytes,
            ttl,
        }
    }

    /// `None` is a miss or expired entry; `Some(None)` is a cached "this item has no usable
    /// acquisition" so it is not refetched either.
    pub(crate) fn get(&mut self, key: &ProviderItemKey) -> Option<Option<Acquisition>> {
        if let Some(record) = self.cache.get(key)
            && record.fetched_at.elapsed() < self.ttl
        {
            return Some(record.acquisition.clone());
        }
        if let Some(expired) = self.cache.pop(key) {
            self.total_bytes = self.total_bytes.saturating_sub(expired.bytes);
        }
        None
    }

    /// Inserts a record, evicting least-recently-used entries until the estimated size fits.
    pub(crate) fn put(&mut self, key: ProviderItemKey, acquisition: Option<Acquisition>) {
        let mut acq_bytes = std::mem::size_of::<ProviderItemKey>()
            + key.root_url.len()
            + key.item_url.len()
            + std::mem::size_of::<ParsedItemRecord>();
        if let Some(acq) = &acquisition {
            acq_bytes += acq.id.len() + acq.ept_url.len();
            for ring in &acq.rings {
                acq_bytes += ring.len() * std::mem::size_of::<(f64, f64)>();
            }
            for poly in &acq.polygons {
                acq_bytes += poly.exterior.len() * std::mem::size_of::<(f64, f64)>();
                for hole in &poly.interiors {
                    acq_bytes += hole.len() * std::mem::size_of::<(f64, f64)>();
                }
            }
        }

        while self.total_bytes.saturating_add(acq_bytes) > self.max_bytes && !self.cache.is_empty()
        {
            if let Some((_, popped)) = self.cache.pop_lru() {
                self.total_bytes = self.total_bytes.saturating_sub(popped.bytes);
            }
        }

        let record = ParsedItemRecord {
            acquisition,
            fetched_at: std::time::Instant::now(),
            bytes: acq_bytes,
        };

        if let Some(old) = self.cache.put(key, record) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(acq_bytes);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn clear(&mut self) {
        self.cache.clear();
        self.total_bytes = 0;
    }
}

const PROVIDER_ITEM_CAPACITY: usize = 8192;
const PROVIDER_ITEM_MAX_BYTES: usize = 64 * 1024 * 1024;
const PROVIDER_ITEM_TTL: Duration = Duration::from_secs(15 * 60);

static PROVIDER_INDEX: OnceLock<Mutex<ProviderItemIndex>> = OnceLock::new();

fn provider_index() -> &'static Mutex<ProviderItemIndex> {
    PROVIDER_INDEX.get_or_init(|| {
        Mutex::new(ProviderItemIndex::new(
            PROVIDER_ITEM_CAPACITY,
            PROVIDER_ITEM_MAX_BYTES,
            PROVIDER_ITEM_TTL,
        ))
    })
}

pub(crate) fn query_provider_item(
    source: DsmSource,
    root_url: &str,
    item_url: &str,
) -> Option<Option<Acquisition>> {
    let key = ProviderItemKey {
        source,
        root_url: root_url.to_string(),
        item_url: item_url.to_string(),
    };
    provider_index()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
}

pub(crate) fn insert_provider_item(
    source: DsmSource,
    root_url: &str,
    item_url: &str,
    acquisition: Option<Acquisition>,
) {
    let key = ProviderItemKey {
        source,
        root_url: root_url.to_string(),
        item_url: item_url.to_string(),
    };
    provider_index()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(key, acquisition);
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn clear_provider_index() {
    provider_index()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

type CatalogDocument = (String, Arc<serde_json::Value>);

fn usgs_index() -> &'static OnceLock<Mutex<Option<CatalogDocument>>> {
    static INDEX: OnceLock<Mutex<Option<CatalogDocument>>> = OnceLock::new();
    &INDEX
}

/// Native fixtures hold `cache::TEST_ROOT_GUARD` and restore the parsed catalog
/// independently of the on-disk request cache, including on assertion failure.
#[cfg(any(test, feature = "test-support"))]
pub(crate) struct TestCatalogRestore(Option<CatalogDocument>);

#[cfg(any(test, feature = "test-support"))]
impl TestCatalogRestore {
    pub(crate) fn isolate() -> Self {
        clear_provider_index();
        Self(
            usgs_index()
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take(),
        )
    }

    #[cfg(test)]
    pub(crate) fn fixture_loaded_catalog(&self) -> bool {
        usgs_index()
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for TestCatalogRestore {
    fn drop(&mut self) {
        clear_provider_index();
        *usgs_index()
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = self.0.take();
    }
}

/// Lists USGS 3DEP acquisitions whose boundary intersects the request's bounds. The nationwide
/// boundary file is the full catalog, so the answer is always marked complete. Blocking network
/// I/O on first use per session.
fn usgs_candidates(
    client: &reqwest::blocking::Client,
    request: &PairRequest,
    root_url: &str,
) -> SurfaceResult<cache::CatalogEntry> {
    let index = cached_catalog(usgs_index(), client, root_url)?;
    let features = index
        .get("features")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            SurfaceError::new(
                SurfaceErrorCode::CatalogUnavailable,
                "the USGS 3DEP boundary catalog has no features",
            )
        })?;

    let bounds = corridor_bounds(request);
    let mut acquisitions = Vec::new();
    for feature in features {
        let feature_id = feature
            .get("properties")
            .and_then(|p| p.get("name").or_else(|| p.get("id")))
            .or_else(|| feature.get("id"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");

        let cached_opt = if !feature_id.is_empty() {
            query_provider_item(DsmSource::Usgs3dep, root_url, feature_id)
        } else {
            None
        };

        let acq = match cached_opt {
            Some(acq) => acq,
            None => {
                let parsed = usgs_acquisition(feature);
                if !feature_id.is_empty() {
                    insert_provider_item(DsmSource::Usgs3dep, root_url, feature_id, parsed.clone());
                }
                parsed
            }
        };

        if let Some(acq) = acq
            && acquisition_intersects_bounds(&acq, bounds)
        {
            acquisitions.push(acq);
        }
    }

    Ok(cache::CatalogEntry {
        acquisitions,
        complete: true,
    })
}

fn usgs_acquisition(feature: &serde_json::Value) -> Option<Acquisition> {
    let properties = feature.get("properties")?;
    let ept_url = usgs_feature_ept_url(feature)?;
    let id = properties
        .get("name")
        .or_else(|| properties.get("id"))
        .or_else(|| feature.get("id"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&ept_url)
        .to_string();
    Some(Acquisition {
        year: acquisition_year(&id),
        id,
        ept_url,
        source: DsmSource::Usgs3dep,
        rings: geometry_rings(feature.get("geometry")?),
        polygons: geometry_polygons(feature.get("geometry")?),
        point_count: properties.get("count").and_then(serde_json::Value::as_u64),
    })
}

pub(crate) fn usgs_feature_ept_url(feature: &serde_json::Value) -> Option<String> {
    let properties = feature.get("properties")?;
    if let Some(properties) = properties.as_object() {
        for url in properties.values().filter_map(serde_json::Value::as_str) {
            if url.ends_with("/ept.json") && trusted_ept_url(DsmSource::Usgs3dep, url) {
                return Some(url.to_string());
            }
        }
    }
    for key in ["name", "resource", "id"] {
        if let Some(name) = properties.get(key).and_then(serde_json::Value::as_str)
            && is_safe_catalog_name(name)
        {
            return Some(format!(
                "https://s3-us-west-2.amazonaws.com/usgs-lidar-public/{name}/ept.json"
            ));
        }
    }
    feature
        .get("id")
        .and_then(serde_json::Value::as_str)
        .filter(|name| is_safe_catalog_name(name))
        .map(|name| format!("https://s3-us-west-2.amazonaws.com/usgs-lidar-public/{name}/ept.json"))
}

/// Refuses anything that could escape the provider prefix or inject a path.
fn is_safe_catalog_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains("..")
        && !name.contains('?')
        && !name.contains('#')
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_.".contains(character))
}

fn noaa_candidates(
    client: &reqwest::blocking::Client,
    request: &PairRequest,
    cancel: &Arc<AtomicBool>,
    root_url: &str,
) -> SurfaceResult<cache::CatalogEntry> {
    static CATALOG: OnceLock<Mutex<Option<CatalogDocument>>> = OnceLock::new();
    let catalog = cached_catalog(&CATALOG, client, root_url)?;
    noaa_candidates_from_catalog(client, request, cancel, &catalog, root_url)
}

/// Fetches (or reuses from the provider-item cache) every NOAA STAC item, newest title first,
/// keeping those intersecting the request. A failed item fetch marks the result incomplete so a
/// later online attempt retries; a download refusal (offline/canceled) aborts with that error.
fn noaa_candidates_from_catalog(
    client: &reqwest::blocking::Client,
    request: &PairRequest,
    cancel: &Arc<AtomicBool>,
    catalog: &serde_json::Value,
    catalog_url: &str,
) -> SurfaceResult<cache::CatalogEntry> {
    let generation = download_tracker::current_download_generation();
    ensure_active(cancel, generation)?;
    let base = reqwest::Url::parse(catalog_url).map_err(|error| {
        SurfaceError::new(SurfaceErrorCode::CatalogUnavailable, error.to_string())
    })?;
    let mut item_urls = catalog
        .get("links")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|link| link.get("rel").and_then(serde_json::Value::as_str) == Some("item"))
        .filter_map(|link| {
            let href = link.get("href").and_then(serde_json::Value::as_str)?;
            let title = link
                .get("title")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(href);
            Some((acquisition_year(title), base.join(href).ok()?.to_string()))
        })
        .collect::<Vec<_>>();
    item_urls.sort_unstable_by(|left, right| right.cmp(left));

    // The NOAA root catalog publishes links but no spatial extents, so each
    // item has to be fetched. Keep those blocking requests off the global
    // propagation pool and cap their concurrency independently.
    use rayon::prelude::*;
    static NOAA_CATALOG_POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    if NOAA_CATALOG_POOL.get().is_none() {
        let candidate = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .thread_name(|index| format!("ridgecast-noaa-catalog-{index}"))
            .build()
            .map_err(|error| {
                SurfaceError::new(SurfaceErrorCode::CatalogUnavailable, error.to_string())
            })?;
        let _ = NOAA_CATALOG_POOL.set(candidate);
    }
    let pool = NOAA_CATALOG_POOL
        .get()
        .expect("NOAA catalog pool was initialized above");
    let bounds = corridor_bounds(request);
    let complete = AtomicBool::new(true);
    let refusal = Mutex::new(None);
    let acquisitions: Vec<Acquisition> = pool.install(|| {
        item_urls
            .par_iter()
            .filter(|_| ensure_active(cancel, generation).is_ok())
            .filter_map(|(_, item_url)| {
                if let Some(cached) =
                    query_provider_item(DsmSource::NoaaDigitalCoast, catalog_url, item_url)
                {
                    if let Some(acquisition) = cached
                        && acquisition_intersects_bounds(&acquisition, bounds)
                    {
                        return Some(acquisition);
                    }
                    return None;
                }

                let fetched = get_json(client, item_url)
                    .map(|item| (item, item_url.clone()))
                    .or_else(|error| {
                        if !matches!(
                            error.code,
                            SurfaceErrorCode::CatalogUnavailable
                                | SurfaceErrorCode::ProviderUnavailable
                        ) {
                            return Err(error);
                        }
                        let Some(alternate) = noaa_legacy_item_fallback(&base, item_url) else {
                            return Err(error);
                        };
                        // The shared catalog error no longer carries an HTTP status. A known
                        // obsolete path may try exactly one alternate, including after a
                        // transient failure; refusals and cancellation never start that retry.
                        ensure_active(cancel, generation)?;
                        get_json(client, &alternate).map(|item| (item, alternate))
                    });
                let (item, resolved_item_url) = match fetched {
                    Ok(item) => item,
                    Err(error) => {
                        complete.store(false, Ordering::Relaxed);
                        if super::net::is_refusal(error.code) {
                            *refusal.lock().unwrap_or_else(|error| error.into_inner()) =
                                Some(error);
                        }
                        return None;
                    }
                };

                let ept_url = stac_ept_url(&item, &resolved_item_url);
                let valid_ept = ept_url
                    .as_deref()
                    .is_some_and(|url| trusted_ept_url(DsmSource::NoaaDigitalCoast, url));

                if !valid_ept {
                    insert_provider_item(DsmSource::NoaaDigitalCoast, catalog_url, item_url, None);
                    return None;
                }

                let ept_url = ept_url.unwrap();
                let id = item
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(item_url)
                    .to_string();
                let acquisition = Acquisition {
                    year: acquisition_year(&id),
                    id,
                    ept_url,
                    source: DsmSource::NoaaDigitalCoast,
                    rings: item.get("geometry").map(geometry_rings).unwrap_or_default(),
                    polygons: item
                        .get("geometry")
                        .map(geometry_polygons)
                        .unwrap_or_default(),
                    point_count: None,
                };
                insert_provider_item(
                    DsmSource::NoaaDigitalCoast,
                    catalog_url,
                    item_url,
                    Some(acquisition.clone()),
                );
                if acquisition_intersects_bounds(&acquisition, bounds) {
                    Some(acquisition)
                } else {
                    None
                }
            })
            .collect()
    });
    ensure_active(cancel, generation)?;
    if let Some(error) = refusal
        .into_inner()
        .unwrap_or_else(|error| error.into_inner())
    {
        return Err(error);
    }
    Ok(cache::CatalogEntry {
        acquisitions,
        complete: complete.load(Ordering::Relaxed),
    })
}

/// Repairs only NOAA's known nested DAV item layout, anchored to the catalog's origin.
/// The production caller supplies the fixed NOAA root; arbitrary cross-origin item links,
/// mission-name text, query strings and other path layouts cannot create alternate requests.
fn noaa_legacy_item_fallback(catalog: &reqwest::Url, item_url: &str) -> Option<String> {
    let item = reqwest::Url::parse(item_url).ok()?;
    if catalog.path() != "/entwine/stac/catalog.json"
        || catalog.origin() != item.origin()
        || [catalog, &item].iter().any(|url| {
            !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
        })
    {
        return None;
    }
    let path = item
        .path()
        .strip_prefix("/entwine/stac/DigitalCoast_DAV:id_")?;
    let (mission, filename) = path.split_once('/')?;
    if mission.is_empty()
        || mission.len() > 10
        || !mission.bytes().all(|byte| byte.is_ascii_digit())
        || filename != format!("DigitalCoast_DAV:id_{mission}.json")
    {
        return None;
    }
    catalog
        .join(&format!("DigitalCoast_mission_{mission}.json"))
        .ok()
        .map(|url| url.to_string())
}

fn stac_ept_url(item: &serde_json::Value, item_url: &str) -> Option<String> {
    let base = reqwest::Url::parse(item_url).ok()?;
    if let Some(assets) = item.get("assets").and_then(serde_json::Value::as_object) {
        for asset in assets.values() {
            if let Some(href) = asset.get("href").and_then(serde_json::Value::as_str)
                && href.ends_with("ept.json")
            {
                return base.join(href).ok().map(|url| url.to_string());
            }
        }
    }
    item.get("links")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|link| link.get("href").and_then(serde_json::Value::as_str))
        .find(|href| href.ends_with("ept.json"))
        .and_then(|href| base.join(href).ok())
        .map(|url| url.to_string())
}

/// Accepts EPT assets only from the selected provider's HTTPS buckets.
pub(crate) fn trusted_ept_url(source: DsmSource, url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    if url.scheme() != "https" {
        return false;
    }
    match source {
        DsmSource::Usgs3dep => matches!(
            url.host_str(),
            Some(
                "s3-us-west-2.amazonaws.com"
                    | "usgs-lidar-public.s3.amazonaws.com"
                    | "usgs-lidar-public.s3-us-west-2.amazonaws.com"
                    | "usgs-lidar-public.s3.us-west-2.amazonaws.com"
            )
        ),
        DsmSource::NoaaDigitalCoast => {
            url.host_str() == Some("noaa-nos-coastal-lidar-pds.s3.amazonaws.com")
        }
    }
}

/// Largest plausible year (1990-2100) embedded in a name, or 0 if there is none.
pub(crate) fn acquisition_year(value: &str) -> u16 {
    value
        .split(|character: char| !character.is_ascii_digit())
        .filter_map(|part| part.parse::<u16>().ok())
        .filter(|year| (1990..=2100).contains(year))
        .max()
        .unwrap_or(0)
}

/// `(min_lon, min_lat, max_lon, max_lat)` of the complete contextual surface
/// area. This is a cheap pre-filter before exact point-in-polygon tests.
fn corridor_bounds(request: &PairRequest) -> (f64, f64, f64, f64) {
    let frame = LocalFrame::for_pair(request);
    let rings = geometry::surface_rings(request, &frame);
    let bounds = geometry::geographic_bounds(&frame, rings.iter().flatten().copied());
    (bounds.west, bounds.south, bounds.east, bounds.north)
}

#[cfg(test)]
fn feature_intersects_bounds(feature: &serde_json::Value, bounds: (f64, f64, f64, f64)) -> bool {
    let Some(geometry) = feature.get("geometry") else {
        return false;
    };
    let rings = geometry_rings(geometry);
    rings_intersect_bounds(&rings, bounds)
}

fn acquisition_intersects_bounds(acquisition: &Acquisition, bounds: (f64, f64, f64, f64)) -> bool {
    rings_intersect_bounds(&acquisition.rings, bounds)
}

/// Whether any ring touches the `(min_lon, min_lat, max_lon, max_lat)` box. `min_lon > max_lon`
/// denotes a box crossing the antimeridian.
fn rings_intersect_bounds(rings: &[Vec<(f64, f64)>], bounds: (f64, f64, f64, f64)) -> bool {
    let (min_lon, min_lat, max_lon, max_lat) = bounds;
    if min_lon > max_lon {
        // A compact interval crossing +180 is represented on one continuous
        // longitude branch. Apply the same branch to candidates from either side.
        let east = max_lon + 360.0;
        let origin = (min_lon + east) / 2.0;
        return rings.iter().any(|ring| {
            let Some(&(first, _)) = ring.first() else {
                return false;
            };
            let anchor = geometry::unwrap_lon(first, origin);
            let unwrapped: Vec<_> = ring
                .iter()
                .map(|&(lon, lat)| (geometry::unwrap_lon(lon, anchor), lat))
                .collect();
            geometry::ring_meets_box(&unwrapped, (min_lon, east, min_lat, max_lat))
        });
    }
    rings.iter().any(|ring| {
        // Vertex-only overlap tests miss the common case where a long, narrow
        // acquisition polygon crosses the request box with every polygon
        // vertex outside it and every box corner outside the polygon.  Use the
        // same complete vertex/edge/containment test as crop planning.
        geometry::ring_meets_box(ring, (min_lon, max_lon, min_lat, max_lat))
    })
}

/// Compatibility exteriors for old readers and the conservative bounds filter.
fn geometry_rings(geometry: &serde_json::Value) -> Vec<Vec<(f64, f64)>> {
    geometry_polygons(geometry)
        .into_iter()
        .map(|polygon| polygon.exterior)
        .collect()
}

/// Retains each exterior with its own holes. Flattening all holes would also
/// erase an independent MultiPolygon island lying inside another member's hole.
fn geometry_polygons(geometry: &serde_json::Value) -> Vec<AcquisitionPolygon> {
    let Some(coordinates) = geometry
        .get("coordinates")
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    let ring_of = |value: &serde_json::Value| -> Option<Vec<(f64, f64)>> {
        let points = value.as_array()?;
        let ring: Vec<(f64, f64)> = points
            .iter()
            .map(|point| {
                let point = point.as_array()?;
                let (lon, lat) = (point.first()?.as_f64()?, point.get(1)?.as_f64()?);
                geometry::valid_coordinate(lat, lon).then_some((lon, lat))
            })
            .collect::<Option<_>>()?;
        (ring.len() >= 3).then_some(ring)
    };
    let polygon_of = |rings: &[serde_json::Value]| -> Option<AcquisitionPolygon> {
        Some(AcquisitionPolygon {
            exterior: ring_of(rings.first()?)?,
            // An invalid hole must not silently turn into surveyed ground.
            interiors: rings.iter().skip(1).map(ring_of).collect::<Option<_>>()?,
        })
    };
    match geometry.get("type").and_then(serde_json::Value::as_str) {
        Some("Polygon") => polygon_of(coordinates).into_iter().collect(),
        Some("MultiPolygon") => coordinates
            .iter()
            .filter_map(|polygon| polygon_of(polygon.as_array()?))
            .collect(),
        _ => Vec::new(),
    }
}

fn valid_geographic_ring(ring: &[(f64, f64)]) -> bool {
    (3..=1_000_000).contains(&ring.len())
        && ring
            .iter()
            .all(|&(lon, lat)| geometry::valid_coordinate(lat, lon))
}

/// Even-odd test of a geographic point against a `(lon, lat)` ring; false for invalid input.
fn point_in_ring(ring: &[(f64, f64)], lon: f64, lat: f64) -> bool {
    if !valid_geographic_ring(ring) || !geometry::valid_coordinate(lat, lon) {
        return false;
    }
    // Keep the polygon continuous around one vertex, then move the probe to
    // that branch. Unwrapping vertices around an antipodal probe can create a
    // spurious almost-global polygon instead of this local survey footprint.
    let anchor = ring[0].0;
    let lon = geometry::unwrap_lon(lon, anchor);
    let mut inside = false;
    let mut previous = ring.len() - 1;
    for current in 0..ring.len() {
        let (x1, y1) = ring[current];
        let (x2, y2) = ring[previous];
        let (x1, x2) = (
            geometry::unwrap_lon(x1, anchor),
            geometry::unwrap_lon(x2, anchor),
        );
        if (y1 > lat) != (y2 > lat) && lon < (x2 - x1) * (lat - y1) / (y2 - y1) + x1 {
            inside = !inside;
        }
        previous = current;
    }
    inside
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::lidar::Terminal;

    struct ItemServer {
        catalog: serde_json::Value,
        url: String,
        stop: Arc<AtomicBool>,
        worker: Option<std::thread::JoinHandle<()>>,
        old_requests: Arc<std::sync::atomic::AtomicUsize>,
        new_requests: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ItemServer {
        fn legacy_noaa(
            legacy_status: u16,
            alternate_status: u16,
            ept_url: &str,
            cancel_after_legacy: Option<Arc<AtomicBool>>,
        ) -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!(
                "http://{}/entwine/stac/catalog.json",
                listener.local_addr().unwrap()
            );
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = stop.clone();
            let old_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let new_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let worker_old = old_requests.clone();
            let worker_new = new_requests.clone();
            let body = serde_json::json!({
                "type": "Feature",
                "stac_version": "1.0.0",
                "id": "DigitalCoast_mission_9079",
                "properties": {},
                "links": [],
                "geometry": {"type": "Polygon", "coordinates": [
                    [[-0.01,-0.01],[0.1,-0.01],[0.1,0.01],[-0.01,0.01],[-0.01,-0.01]]
                ]},
                "assets": {"ept": {"href": ept_url}}
            })
            .to_string();
            let worker = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !worker_stop.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let mut buffer = [0; 4096];
                    let mut count = 0;
                    while count < buffer.len() && !buffer[..count].ends_with(b"\r\n\r\n") {
                        match stream.read(&mut buffer[count..]) {
                            Ok(0) | Err(_) => break,
                            Ok(read) => count += read,
                        }
                    }
                    let request = String::from_utf8_lossy(&buffer[..count]);
                    let status = if request.starts_with(
                        "GET /entwine/stac/DigitalCoast_DAV:id_9079/DigitalCoast_DAV:id_9079.json ",
                    ) {
                        worker_old.fetch_add(1, Ordering::Relaxed);
                        if let Some(cancel) = &cancel_after_legacy {
                            cancel.store(true, Ordering::Relaxed);
                        }
                        legacy_status
                    } else if request
                        .starts_with("GET /entwine/stac/DigitalCoast_mission_9079.json ")
                    {
                        worker_new.fetch_add(1, Ordering::Relaxed);
                        alternate_status
                    } else {
                        panic!("unexpected catalog request: {request}");
                    };
                    let response = format!(
                        "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
            });
            Self {
                catalog: serde_json::json!({"links": [{
                    "rel": "item",
                    "href": "./DigitalCoast_DAV:id_9079/DigitalCoast_DAV:id_9079.json",
                    "title": "NOAA_2022"
                }]}),
                url,
                stop,
                worker: Some(worker),
                old_requests,
                new_requests,
            }
        }

        fn with_one_timeout() -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}/catalog.json", listener.local_addr().unwrap());
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = stop.clone();
            let first = Arc::new(AtomicBool::new(true));
            let old_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let new_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let worker_old = old_requests.clone();
            let worker_new = new_requests.clone();
            let worker = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                let mut connections = Vec::new();
                while !worker_stop.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    };
                    let first = first.clone();
                    let worker_old = worker_old.clone();
                    let worker_new = worker_new.clone();
                    connections.push(std::thread::spawn(move || {
                        stream.set_nonblocking(false).unwrap();
                        stream.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
                        let mut buffer = [0; 4096];
                        let mut count = 0;
                        while count < buffer.len() && !buffer[..count].ends_with(b"\r\n\r\n") {
                            match stream.read(&mut buffer[count..]) {
                                Ok(0) | Err(_) => return,
                                Ok(read) => count += read,
                            }
                        }
                        let is_new = String::from_utf8_lossy(&buffer[..count]).contains("/new.json");
                        if is_new {
                            worker_new.fetch_add(1, Ordering::Relaxed);
                        } else if String::from_utf8_lossy(&buffer[..count]).contains("/old.json") {
                            worker_old.fetch_add(1, Ordering::Relaxed);
                        }
                        if is_new && first.swap(false, Ordering::Relaxed) {
                            // Keep the connection open beyond the client's deadline.
                            std::thread::sleep(Duration::from_millis(1_500));
                            return;
                        }
                        let id = if is_new { "NOAA_2024" } else { "NOAA_2018" };
                        let body = serde_json::json!({
                            "id": id,
                            "geometry": {"type": "Polygon", "coordinates": [
                                [[-0.01,-0.01],[0.1,-0.01],[0.1,0.01],[-0.01,0.01],[-0.01,-0.01]]
                            ]},
                            "assets": {"ept": {"href": format!("https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/{id}/ept.json")}}
                        }).to_string();
                        let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        let _ = stream.write_all(response.as_bytes());
                    }));
                }
                for connection in connections {
                    connection.join().unwrap();
                }
            });
            Self {
                catalog: serde_json::json!({"links": [
                    {"rel": "item", "href": "old.json", "title": "NOAA_2018"},
                    {"rel": "item", "href": "new.json", "title": "NOAA_2024"}
                ]}),
                url,
                stop,
                worker: Some(worker),
                old_requests,
                new_requests,
            }
        }
    }

    impl Drop for ItemServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(worker) = self.worker.take() {
                worker.join().unwrap();
            }
        }
    }

    #[test]
    fn legacy_noaa_items_recover_through_flat_mission_metadata_and_reuse_the_item_cache() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = TestCatalogRestore::isolate();
        let ept =
            "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/geoid18/9079/ept.json";
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let request = request((0.0, 0.0), (0.0, 0.09));
        let cancel = Arc::new(AtomicBool::new(false));
        // The network layer exposes catalog errors without their HTTP status. Both a missing
        // legacy path and a transient server failure may try one alternate metadata document.
        for legacy_status in [404, 503] {
            clear_provider_index();
            let server = ItemServer::legacy_noaa(legacy_status, 200, ept, None);
            for _ in 0..2 {
                let result = noaa_candidates_from_catalog(
                    &client,
                    &request,
                    &cancel,
                    &server.catalog,
                    &server.url,
                )
                .unwrap();
                assert!(result.complete);
                assert_eq!(result.acquisitions.len(), 1);
                assert_eq!(result.acquisitions[0].id, "DigitalCoast_mission_9079");
                assert_eq!(result.acquisitions[0].ept_url, ept);
            }
            assert_eq!(server.old_requests.load(Ordering::Relaxed), 1);
            assert_eq!(server.new_requests.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn legacy_noaa_fallback_preserves_failures_validation_and_cancellation() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = TestCatalogRestore::isolate();
        let trusted =
            "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/geoid18/9079/ept.json";
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let request = request((0.0, 0.0), (0.0, 0.09));
        let cancel = Arc::new(AtomicBool::new(false));
        for (legacy, alternate, asset, complete, count, alternate_requests) in [
            (200, 404, trusted, true, 1, 0),
            (404, 404, trusted, false, 0, 2),
            (404, 200, "https://untrusted.example/ept.json", true, 0, 1),
        ] {
            clear_provider_index();
            let server = ItemServer::legacy_noaa(legacy, alternate, asset, None);
            for _ in 0..2 {
                let result = noaa_candidates_from_catalog(
                    &client,
                    &request,
                    &cancel,
                    &server.catalog,
                    &server.url,
                )
                .unwrap();
                assert_eq!(result.complete, complete);
                assert_eq!(result.acquisitions.len(), count);
            }
            assert_eq!(
                server.old_requests.load(Ordering::Relaxed),
                if complete { 1 } else { 2 }
            );
            assert_eq!(
                server.new_requests.load(Ordering::Relaxed),
                alternate_requests
            );
        }
        let server = ItemServer::legacy_noaa(404, 200, trusted, None);
        cancel.store(true, Ordering::Relaxed);
        let error =
            noaa_candidates_from_catalog(&client, &request, &cancel, &server.catalog, &server.url)
                .unwrap_err();
        assert_eq!(error.code, SurfaceErrorCode::Canceled);
        assert_eq!(server.old_requests.load(Ordering::Relaxed), 0);
        assert_eq!(server.new_requests.load(Ordering::Relaxed), 0);

        let server = ItemServer::legacy_noaa(404, 200, trusted, Some(cancel.clone()));
        cancel.store(false, Ordering::Relaxed);
        let error =
            noaa_candidates_from_catalog(&client, &request, &cancel, &server.catalog, &server.url)
                .unwrap_err();
        assert_eq!(error.code, SurfaceErrorCode::Canceled);
        assert_eq!(server.old_requests.load(Ordering::Relaxed), 1);
        assert_eq!(server.new_requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn legacy_noaa_fallback_accepts_only_matching_same_origin_dav_mission_paths() {
        let catalog = reqwest::Url::parse(NOAA_STAC_URL).unwrap();
        assert_eq!(
            noaa_legacy_item_fallback(
                &catalog,
                "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/stac/DigitalCoast_DAV:id_9673/DigitalCoast_DAV:id_9673.json"
            ).as_deref(),
            Some("https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/stac/DigitalCoast_mission_9673.json")
        );
        for href in [
            "./DigitalCoast_DAV:id_9079/DigitalCoast_DAV:id_9673.json",
            "./DigitalCoast_DAV:id_9079/extra/DigitalCoast_DAV:id_9079.json",
            "./DigitalCoast_DAV:id_x9079/DigitalCoast_DAV:id_x9079.json",
            "./DigitalCoast_DAV:id_9079/DigitalCoast_DAV:id_9079.json?next=evil",
            "./DigitalCoast_DAV:id_9079/DigitalCoast_DAV:id_9079.json#fragment",
            "./DigitalCoast_mission_9079.json",
            "https://foreign.example/entwine/stac/DigitalCoast_DAV:id_9079/DigitalCoast_DAV:id_9079.json",
            "http://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/stac/DigitalCoast_DAV:id_9079/DigitalCoast_DAV:id_9079.json",
            "https://user@noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/stac/DigitalCoast_DAV:id_9079/DigitalCoast_DAV:id_9079.json",
            "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com:444/entwine/stac/DigitalCoast_DAV:id_9079/DigitalCoast_DAV:id_9079.json",
        ] {
            let url = catalog.join(href).unwrap();
            assert!(
                noaa_legacy_item_fallback(&catalog, url.as_str()).is_none(),
                "{href}"
            );
        }
    }

    #[test]
    fn metric_plan_dateline_footprint_probes_and_polygon_holes_use_short_arc() {
        let mut request = request((0.0, 179.995), (0.0, -179.995));
        request.surface_footprints_only = true;
        request.clutter_footprints =
            acquisition("footprint", (-0.01, 179.99), (0.01, -179.99)).rings;
        request.validate().unwrap();
        let frame = LocalFrame::for_pair(&request);
        let probes = corridor_samples(&request, &frame);
        assert!(
            probes.iter().all(|probe| probe.lon.abs() >= 179.98),
            "required footprint edges must not run through Greenwich"
        );
        let survey = acquisition("Crossing_2024", (-0.02, 179.98), (0.02, -179.98));
        assert!(survey.contains(179.995, 0.0));
        assert!(survey.contains(-179.995, 0.0));
        assert!(!survey.contains(0.0, 0.0));
        let greenwich = acquisition("Greenwich_2026", (-0.1, -0.1), (0.1, 0.1));
        let coverage = evaluate_coverage(&request, &frame, vec![survey.clone(), greenwich]);
        assert_eq!(coverage.ids(), vec!["Crossing_2024"]);
        assert_eq!(coverage.covered_fraction, 1.0);
        let polygon = AcquisitionPolygon {
            exterior: survey.rings[0].clone(),
            interiors: acquisition("hole", (-0.001, 179.999), (0.001, -179.999)).rings,
        };
        assert!(polygon.contains(179.995, 0.0));
        assert!(!polygon.contains(180.0, 0.0));
    }

    #[test]
    fn metric_plan_dateline_discovery_filters_compact_east_and_west_candidates() {
        let bounds = (179.99, -0.01, -179.99, 0.01);
        for lon in [179.995_f64, -179.995, 0.0, 90.0] {
            let feature = serde_json::json!({"geometry":{"type":"Polygon","coordinates":[[[lon-0.001,-0.001],[lon+0.001,-0.001],[lon+0.001,0.001],[lon-0.001,0.001],[lon-0.001,-0.001]]]}});
            assert_eq!(
                feature_intersects_bounds(&feature, bounds),
                lon.abs() > 179.0
            );
        }
    }

    #[test]
    fn a_partial_item_timeout_is_retried_and_the_newer_survey_recovers() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        cache::configure(directory.path());
        let server = ItemServer::with_one_timeout();
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(500))
            .build()
            .unwrap();
        let mut request = request((0.0, 0.0), (0.0, 0.09));
        request.dsm_source = DsmSource::NoaaDigitalCoast;
        let cancel = Arc::new(AtomicBool::new(false));
        let fetch = || {
            noaa_candidates_from_catalog(&client, &request, &cancel, &server.catalog, &server.url)
        };
        let partial = resolve_with(&request, &cancel, fetch).unwrap();
        assert_eq!(partial.ids(), vec!["NOAA_2018"]);
        assert!(!partial.catalog_complete);
        assert!(
            !cache::load_catalog(&cache::catalog_key(&request))
                .unwrap()
                .complete
        );
        let offline = resolve_with(&request, &cancel, || {
            Err(SurfaceError::new(
                SurfaceErrorCode::DownloadsOffline,
                "offline",
            ))
        })
        .unwrap();
        assert_eq!(offline.ids(), vec!["NOAA_2018"]);
        assert!(!offline.catalog_complete);
        let canceled =
            resolve_with(&request, &cancel, || Err(SurfaceError::canceled())).unwrap_err();
        assert_eq!(canceled.code, SurfaceErrorCode::Canceled);
        let recovered = resolve_with(&request, &cancel, fetch).unwrap();
        assert_eq!(recovered.ids(), vec!["NOAA_2024"]);
        assert!(recovered.catalog_complete);
        assert!(
            cache::load_catalog(&cache::catalog_key(&request))
                .unwrap()
                .complete
        );
        let cached = resolve_with(&request, &cancel, || {
            panic!("complete catalog must be reused")
        })
        .unwrap();
        assert_eq!(cached.ids(), vec!["NOAA_2024"]);
    }

    #[test]
    fn neighboring_noaa_requests_reuse_parsed_provider_items() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = TestCatalogRestore::isolate();
        let directory = tempfile::tempdir().unwrap();
        cache::configure(directory.path());
        let server = ItemServer::with_one_timeout();
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(500))
            .build()
            .unwrap();

        // First pass: request covers only old survey
        let mut request1 = request((0.0, 0.0), (0.0, 0.01));
        request1.dsm_source = DsmSource::NoaaDigitalCoast;
        let cancel = Arc::new(AtomicBool::new(false));
        let fetch1 = || {
            noaa_candidates_from_catalog(&client, &request1, &cancel, &server.catalog, &server.url)
        };
        let selection1 = resolve_with(&request1, &cancel, fetch1).unwrap();
        assert_eq!(selection1.ids(), vec!["NOAA_2018"]);
        let old_count_after_first = server.old_requests.load(Ordering::Relaxed);
        assert!(old_count_after_first >= 1);

        // Second pass: neighboring request with a different corridor key covering the same old survey.
        // It must NOT fetch old.json over HTTP again!
        let mut request2 = request((0.0, 0.005), (0.0, 0.015));
        request2.dsm_source = DsmSource::NoaaDigitalCoast;
        let fetch2 = || {
            noaa_candidates_from_catalog(&client, &request2, &cancel, &server.catalog, &server.url)
        };
        let selection2 = resolve_with(&request2, &cancel, fetch2).unwrap();
        assert_eq!(selection2.ids(), vec!["NOAA_2024"]);
        let old_count_after_second = server.old_requests.load(Ordering::Relaxed);
        assert_eq!(
            old_count_after_first, old_count_after_second,
            "neighboring request must reuse already parsed items from provider index without re-fetching"
        );
        let new_count_after_second = server.new_requests.load(Ordering::Relaxed);
        assert_eq!(
            new_count_after_second, 2,
            "transient timeout on new.json must be retried"
        );

        // Third pass: another neighboring request. Now BOTH items are cached in the provider index.
        let mut request3 = request((0.0, 0.008), (0.0, 0.018));
        request3.dsm_source = DsmSource::NoaaDigitalCoast;
        let fetch3 = || {
            noaa_candidates_from_catalog(&client, &request3, &cancel, &server.catalog, &server.url)
        };
        let selection3 = resolve_with(&request3, &cancel, fetch3).unwrap();
        assert_eq!(selection3.ids(), vec!["NOAA_2024"]);
        assert_eq!(
            server.old_requests.load(Ordering::Relaxed),
            old_count_after_first
        );
        assert_eq!(
            server.new_requests.load(Ordering::Relaxed),
            new_count_after_second
        );
    }

    #[test]
    fn a_legacy_selection_is_refreshed_online() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        cache::configure(directory.path());
        let request = request((0.0, 0.0), (0.0, 0.09));
        let old = acquisition("Legacy_2018", (-0.01, -0.01), (0.01, 0.1));
        let path = cache::Store::Catalog
            .path()
            .unwrap()
            .join(format!("{}.json", cache::catalog_key(&request)));
        std::fs::write(path, serde_json::to_vec(&vec![old]).unwrap()).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let offline = resolve_with(&request, &cancel, || {
            Err(SurfaceError::new(
                SurfaceErrorCode::DownloadsOffline,
                "offline",
            ))
        })
        .unwrap();
        assert_eq!(offline.ids(), vec!["Legacy_2018"]);
        assert!(!offline.catalog_complete);
        let recovered = resolve_with(&request, &cancel, || {
            Ok(cache::CatalogEntry {
                acquisitions: vec![acquisition("Current_2024", (-0.01, -0.01), (0.01, 0.1))],
                complete: true,
            })
        })
        .unwrap();
        assert_eq!(recovered.ids(), vec!["Current_2024"]);
    }

    #[test]
    fn footprint_cache_matches_fresh_selection_after_the_local_frame_moves() {
        assert_footprint_cache_matches_fresh_selection(0.0);
    }

    #[test]
    fn contextual_footprint_cache_matches_fresh_selection_after_the_local_frame_moves() {
        assert_footprint_cache_matches_fresh_selection(250.0);
    }

    fn assert_footprint_cache_matches_fresh_selection(context_m: f64) {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let shared_cache = tempfile::tempdir().unwrap();
        let fresh_cache = tempfile::tempdir().unwrap();
        cache::configure(shared_cache.path());
        let mut first = request((47.0, -122.0), (47.0, -122.0));
        first.surface_footprints_only = true;
        first.surface_context_m = context_m;
        first.clutter_footprints = vec![vec![
            (-122.006, 46.99437929268103),
            (-121.994, 46.99437929268103),
            (-121.994, 47.00562070731897),
            (-122.006, 47.00562070731897),
            (-122.006, 46.99437929268103),
        ]];
        let mut moved = first.clone();
        for terminal in [&mut moved.a, &mut moved.b] {
            terminal.lat = 47.004;
            terminal.lon = -121.996;
        }

        // The same footprint produces 4x5 and 4x6 interior grids in these
        // different metric frames. This roughly 10 m hole contains one probe
        // from the second grid and none from the first or either perimeter.
        let newer = usgs_acquisition(&serde_json::json!({
            "properties": {"name": "Newer_2024"},
            "geometry": {"type": "Polygon", "coordinates": [
                [[-122.04,46.97],[-121.96,46.97],[-121.96,47.03],[-122.04,47.03],[-122.04,46.97]],
                [
                    [-122.00156509640032,46.99527099777975],
                    [-122.00143509640032,46.99527099777975],
                    [-122.00143509640032,46.99536099777975],
                    [-122.00156509640032,46.99536099777975],
                    [-122.00156509640032,46.99527099777975]
                ]
            ]}
        }))
        .unwrap();
        let older = acquisition("Older_2018", (46.97, -122.04), (47.03, -121.96));
        let fetch = || {
            Ok(cache::CatalogEntry {
                acquisitions: vec![newer.clone(), older.clone()],
                complete: true,
            })
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let initial = resolve_with(&first, &cancel, fetch).unwrap();
        assert_eq!(initial.ids(), vec!["Newer_2024"]);
        assert!(initial.catalog_complete);
        assert_eq!(initial.covered_fraction, 1.0);
        let from_shared_cache = resolve_with(&moved, &cancel, fetch).unwrap();

        // Reversing and rotating the closed ring must still hit the newly
        // stored selection, rather than needlessly rerunning discovery.
        let mut equivalent = moved.clone();
        let mut ring = equivalent.clutter_footprints[0][..4].to_vec();
        ring.reverse();
        ring.rotate_left(1);
        ring.push(ring[0]);
        equivalent.clutter_footprints[0] = ring;
        let reused = resolve_with(&equivalent, &cancel, || {
            panic!("equivalent footprint winding/rotation must reuse the catalog")
        })
        .unwrap();
        assert_eq!(reused.ids(), from_shared_cache.ids());

        cache::configure(fresh_cache.path());
        let fresh = resolve_with(&moved, &cancel, fetch).unwrap();
        assert_eq!(fresh.ids(), vec!["Newer_2024", "Older_2018"]);
        assert!(fresh.catalog_complete);
        assert_eq!(fresh.covered_fraction, 1.0);
        assert_eq!(from_shared_cache.ids(), fresh.ids());
        assert_eq!(from_shared_cache.covered_fraction, fresh.covered_fraction);
    }

    #[test]
    fn complete_discovery_with_partial_geographic_coverage_is_reusable() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        cache::configure(directory.path());
        let request = request((0.0, 0.0), (0.0, 0.09));
        let cancel = Arc::new(AtomicBool::new(false));
        let coverage = resolve_with(&request, &cancel, || {
            Ok(cache::CatalogEntry {
                acquisitions: vec![acquisition("Only_2024", (-0.01, -0.01), (0.01, 0.04))],
                complete: true,
            })
        })
        .unwrap();
        assert!(coverage.catalog_complete);
        assert!(coverage.covered_fraction > 0.0 && coverage.covered_fraction < 1.0);
        let reused = resolve_with(&request, &cancel, || {
            panic!("complete discovery should not refetch")
        })
        .unwrap();
        assert_eq!(reused, coverage);
    }

    #[test]
    fn cancellation_is_honored_before_reusing_a_catalog_entry() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        cache::configure(directory.path());
        let request = request((0.0, 0.0), (0.0, 0.09));
        cache::store_catalog(
            &cache::catalog_key(&request),
            &cache::CatalogEntry {
                acquisitions: vec![acquisition("Cached_2024", (-0.01, -0.01), (0.01, 0.1))],
                complete: true,
            },
        );
        let cancel = Arc::new(AtomicBool::new(true));
        let error =
            resolve_with(&request, &cancel, || panic!("canceled work must not fetch")).unwrap_err();
        assert_eq!(error.code, SurfaceErrorCode::Canceled);
    }

    #[test]
    fn footprint_interior_selects_the_survey_inside_a_newer_surveys_hole() {
        let mut request = request((0.0, 0.0), (0.0, 0.01));
        request.surface_footprints_only = true;
        request.clutter_footprints = acquisition("Outline", (-0.01, -0.01), (0.01, 0.01)).rings;
        let newer = usgs_acquisition(&serde_json::json!({
            "properties": {"name": "Donut_2024"},
            "geometry": {"type": "Polygon", "coordinates": [
                [[-0.02,-0.02],[0.02,-0.02],[0.02,0.02],[-0.02,0.02],[-0.02,-0.02]],
                [[-0.005,-0.005],[0.005,-0.005],[0.005,0.005],[-0.005,0.005],[-0.005,-0.005]]
            ]}
        }))
        .unwrap();
        let older = acquisition("Interior_2018", (-0.006, -0.006), (0.006, 0.006));
        let coverage = evaluate_coverage(
            &request,
            &LocalFrame::for_pair(&request),
            vec![newer, older],
        );
        assert_eq!(coverage.ids(), vec!["Donut_2024", "Interior_2018"]);
        assert_eq!(coverage.covered_fraction, 1.0);
    }

    fn request(a: (f64, f64), b: (f64, f64)) -> PairRequest {
        PairRequest {
            label: "A <-> B".into(),
            corridor_spans: vec![(0.0, 1.0)],
            a: Terminal {
                node_id: "a".into(),
                name: "A".into(),
                lat: a.0,
                lon: a.1,
                height_agl_m: 20.0,
            },
            b: Terminal {
                node_id: "b".into(),
                name: "B".into(),
                lat: b.0,
                lon: b.1,
                height_agl_m: 20.0,
            },
            distance_m: crate::engine::terrain::haversine_distance_m(a.0, a.1, b.0, b.1),
            dsm_source: DsmSource::Usgs3dep,
            catalog_source_id: None,
            catalog_revision: None,
            corridor_half_width_m: 100.0,
            surface_context_m: 0.0,
            dsm_resolution_m: 1.0,
            surface_footprints_only: false,
            clutter_footprints: Vec::new(),
        }
    }

    fn acquisition(id: &str, min: (f64, f64), max: (f64, f64)) -> Acquisition {
        Acquisition {
            id: id.to_string(),
            year: acquisition_year(id),
            ept_url: format!("https://s3-us-west-2.amazonaws.com/usgs-lidar-public/{id}/ept.json"),
            source: DsmSource::Usgs3dep,
            polygons: Vec::new(),
            rings: vec![vec![
                (min.1, min.0),
                (max.1, min.0),
                (max.1, max.0),
                (min.1, max.0),
                (min.1, min.0),
            ]],
            point_count: None,
        }
    }

    #[test]
    fn requested_interior_span_is_sampled_even_when_shorter_than_probe_spacing() {
        let mut request = request((0.0, 0.0), (0.0, 0.09));
        request.corridor_half_width_m = 5.0;
        request.corridor_spans = vec![(0.101, 0.111)]; // About 100 m, between old probes.
        let survey = acquisition("Interior_2024", (-0.001, 0.009), (0.001, 0.0101));
        let coverage = evaluate_coverage(&request, &LocalFrame::for_pair(&request), vec![survey]);
        assert_eq!(coverage.covered_fraction, 1.0);
        assert_eq!(coverage.ids(), vec!["Interior_2024"]);
    }

    #[test]
    fn end_only_request_does_not_require_the_unsurveyed_middle() {
        let mut request = request((0.0, 0.0), (0.0, 0.09));
        request.corridor_spans = vec![(0.0, 0.1), (0.9, 1.0)];
        let west = acquisition("West_2023", (-0.01, -0.01), (0.01, 0.011));
        let east = acquisition("East_2023", (-0.01, 0.079), (0.01, 0.10));
        let coverage =
            evaluate_coverage(&request, &LocalFrame::for_pair(&request), vec![west, east]);
        assert_eq!(coverage.covered_fraction, 1.0);
        assert_eq!(coverage.ids(), vec!["East_2023", "West_2023"]);
    }

    #[test]
    fn footprint_only_request_does_not_select_a_survey_along_the_synthetic_link() {
        let mut request = request((0.0, 0.0), (0.0, 0.09));
        request.surface_footprints_only = true;
        request.clutter_footprints = acquisition("outline", (-0.001, -0.001), (0.001, 0.001)).rings;
        let west = acquisition("West_2023", (-0.01, -0.01), (0.01, 0.01));
        let east = acquisition("East_2024", (-0.01, 0.04), (0.01, 0.1));
        let coverage =
            evaluate_coverage(&request, &LocalFrame::for_pair(&request), vec![west, east]);
        assert_eq!(coverage.covered_fraction, 1.0);
        assert_eq!(coverage.ids(), vec!["West_2023"]);
    }

    #[test]
    fn a_newer_donut_keeps_the_older_survey_in_its_hole() {
        let request = request((0.0, 0.0), (0.0, 0.09));
        let donut = usgs_acquisition(&serde_json::json!({
            "properties": {"name": "Donut_2024"},
            "geometry": {"type": "Polygon", "coordinates": [
                [[-0.01,-0.01],[0.1,-0.01],[0.1,0.01],[-0.01,0.01],[-0.01,-0.01]],
                [[0.03,-0.005],[0.06,-0.005],[0.06,0.005],[0.03,0.005],[0.03,-0.005]]
            ]}
        }))
        .expect("valid survey");
        let older = acquisition("Older_2018", (-0.01, -0.01), (0.01, 0.1));
        let coverage = evaluate_coverage(
            &request,
            &LocalFrame::for_pair(&request),
            vec![older, donut],
        );
        assert_eq!(coverage.covered_fraction, 1.0);
        assert_eq!(coverage.ids(), vec!["Donut_2024", "Older_2018"]);
        assert_eq!(coverage.acquisitions[0].id, "Donut_2024");
    }

    #[test]
    fn multipolygon_island_inside_another_members_hole_remains_covered() {
        let survey = usgs_acquisition(&serde_json::json!({
            "properties": {"name": "Islands_2024"},
            "geometry": {"type": "MultiPolygon", "coordinates": [
                [
                    [[0,0],[10,0],[10,10],[0,10],[0,0]],
                    [[2,2],[8,2],[8,8],[2,8],[2,2]]
                ],
                [[[4,4],[6,4],[6,6],[4,6],[4,4]]]
            ]}
        }))
        .expect("valid survey");
        assert!(survey.contains(1.0, 1.0));
        assert!(!survey.contains(3.0, 3.0));
        assert!(survey.contains(5.0, 5.0));
        let roundtrip: Acquisition =
            serde_json::from_slice(&serde_json::to_vec(&survey).unwrap()).unwrap();
        assert!(!roundtrip.contains(3.0, 3.0));
        assert!(roundtrip.contains(5.0, 5.0));
    }

    #[test]
    fn a_corridor_can_be_covered_by_several_acquisitions() {
        let request = request((47.0, -122.0), (47.0, -121.8));
        let frame = LocalFrame::for_pair(&request);
        let west = acquisition("WA_West_2021", (46.9, -122.1), (47.1, -121.9));
        let east = acquisition("WA_East_2022", (46.9, -121.95), (47.1, -121.7));

        let coverage = evaluate_coverage(&request, &frame, vec![west, east]);
        assert_eq!(coverage.covered_fraction, 1.0);
        assert_eq!(coverage.ids(), vec!["WA_East_2022", "WA_West_2021"]);
    }

    #[test]
    fn partial_corridor_coverage_is_usable_by_itm() {
        let request = request((47.0, -122.0), (47.0, -121.5));
        let frame = LocalFrame::for_pair(&request);
        // Covers only the western third.
        let partial = acquisition("WA_Partial_2021", (46.9, -122.1), (47.1, -121.85));
        let coverage = evaluate_coverage(&request, &frame, vec![partial]);
        assert!(coverage.covered_fraction < 1.0);
        assert!(coverage.covered_fraction > 0.0);
        assert!(has_usable_coverage(&coverage));
    }

    #[test]
    fn a_terminal_footprint_contributes_to_the_coverage_fraction() {
        let mut request = request((47.0, -122.0), (47.0, -121.999));
        request.clutter_footprints = vec![vec![
            (-122.001, 46.999),
            (-121.990, 46.999),
            (-121.990, 47.010),
            (-122.001, 47.010),
            (-122.001, 46.999),
        ]];
        let frame = LocalFrame::for_pair(&request);
        let center_only = acquisition("WA_Center_2024", (46.995, -122.005), (47.005, -121.995));

        let coverage = evaluate_coverage(&request, &frame, vec![center_only]);
        assert!(coverage.covered_fraction < 1.0);
    }

    #[test]
    fn overlapping_acquisitions_resolve_to_the_newest_deterministically() {
        let request = request((47.0, -122.0), (47.0, -121.9));
        let frame = LocalFrame::for_pair(&request);
        let old = acquisition("WA_Survey_2015", (46.9, -122.1), (47.1, -121.8));
        let new = acquisition("WA_Survey_2023", (46.9, -122.1), (47.1, -121.8));

        let forward = evaluate_coverage(&request, &frame, vec![old.clone(), new.clone()]);
        let reverse = evaluate_coverage(&request, &frame, vec![new, old]);
        assert_eq!(forward.ids(), vec!["WA_Survey_2023"]);
        assert_eq!(forward.ids(), reverse.ids());
    }

    #[test]
    fn mosaics_keep_newest_acquisitions_first_for_raster_sampling() {
        let request = request((47.0, -122.0), (47.0, -121.9));
        let frame = LocalFrame::for_pair(&request);
        let older_east = acquisition("WA_East_2018", (46.9, -121.96), (47.1, -121.8));
        let newer_west = acquisition("WA_West_2024", (46.9, -122.1), (47.1, -121.94));

        let coverage = evaluate_coverage(&request, &frame, vec![older_east, newer_west]);
        assert_eq!(coverage.acquisitions.len(), 2);
        assert_eq!(coverage.acquisitions[0].id, "WA_West_2024");
        assert_eq!(coverage.acquisitions[1].id, "WA_East_2018");
    }

    #[test]
    fn coverage_samples_include_both_corridor_edges() {
        let request = request((47.0, -122.0), (47.0, -121.99));
        let frame = LocalFrame::for_pair(&request);
        let samples = corridor_samples(&request, &frame);
        assert!(samples.len() >= 6);
        let latitudes: Vec<f64> = samples
            .iter()
            .filter(|sample| sample.required)
            .map(|sample| sample.lat)
            .collect();
        let spread = latitudes.iter().cloned().fold(f64::MIN, f64::max)
            - latitudes.iter().cloned().fold(f64::MAX, f64::min);
        // Two 100 m offsets either side of an east-west link.
        assert!((spread - 200.0 / 111_320.0).abs() < 1e-4, "spread {spread}");
    }

    #[test]
    fn a_survey_edge_in_the_context_margin_does_not_refuse_the_link() {
        // The corridor is fully surveyed; the survey simply stops partway into
        // the contextual padding around it. That padding is a nice-to-have, and
        // refusing the link over it is what made a fully covered corridor
        // report "covers only 94%".
        let mut request = request((47.0, -122.0), (47.0, -121.99));
        request.corridor_half_width_m = 50.0;
        request.surface_context_m = 400.0;
        let frame = LocalFrame::for_pair(&request);

        let corridor_only = acquisition("WA_Tight_2023", (46.997, -122.004), (47.003, -121.986));
        let coverage = evaluate_coverage(&request, &frame, vec![corridor_only]);
        assert_eq!(
            coverage.covered_fraction, 1.0,
            "the corridor itself is entirely inside the survey"
        );
        assert_eq!(coverage.ids(), vec!["WA_Tight_2023"]);

        // A genuine hole is reported, but the measured portion remains useful
        // because ITM fills the rest from categorical clutter.
        let short = acquisition("WA_Short_2023", (46.997, -122.004), (47.003, -121.996));
        let holed = evaluate_coverage(&request, &frame, vec![short]);
        assert!(
            holed.covered_fraction < 1.0,
            "a hole in the corridor must be reported, got {}",
            holed.covered_fraction
        );
        assert!(has_usable_coverage(&holed));
    }

    #[test]
    fn zero_corridor_coverage_is_not_usable() {
        let request = request((47.0, -122.0), (47.0, -121.99));
        let frame = LocalFrame::for_pair(&request);
        let elsewhere = acquisition("WA_Elsewhere_2023", (46.0, -123.0), (46.1, -122.9));

        let coverage = evaluate_coverage(&request, &frame, vec![elsewhere]);
        assert_eq!(coverage.covered_fraction, 0.0);
        assert!(!has_usable_coverage(&coverage));
    }

    #[test]
    fn catalog_polygon_edge_crossing_the_request_is_an_intersection() {
        let feature = serde_json::json!({
            "geometry": {
                "type": "Polygon",
                "coordinates": [[
                    [-3.0, -0.25],
                    [3.0, -0.25],
                    [3.0, 0.25],
                    [-3.0, 0.25],
                    [-3.0, -0.25]
                ]]
            }
        });
        assert!(feature_intersects_bounds(&feature, (-1.0, -1.0, 1.0, 1.0)));
    }

    #[test]
    fn unused_node_context_does_not_change_a_link_catalog_selection() {
        let mut request = request((0.0, 0.0), (0.0, 0.01));
        request.corridor_half_width_m = 20.0;
        let core = acquisition("Core_2024", (-0.001, -0.00001), (0.001, 0.01001));
        let past_end = acquisition("PastEnd_2023", (-0.001, -0.001), (0.001, -0.00001));
        let frame = LocalFrame::for_pair(&request);
        let ordinary = evaluate_coverage(&request, &frame, vec![core.clone(), past_end.clone()]);
        request.surface_context_m = 400.0;
        let contextual = evaluate_coverage(&request, &frame, vec![core, past_end]);
        assert_eq!(ordinary.ids(), vec!["Core_2024"]);
        assert_eq!(contextual.ids(), ordinary.ids());
    }

    #[test]
    fn node_context_does_not_expand_link_catalog_selection() {
        // The node-blob context setting must not make a link select an
        // acquisition which only touches the old padding area.
        let mut request = request((47.0, -122.0), (47.0, -121.99));
        request.corridor_half_width_m = 20.0;
        request.surface_context_m = 400.0;
        let frame = LocalFrame::for_pair(&request);

        let core = acquisition("WA_Core_2023", (46.998, -122.002), (47.002, -121.988));
        let margin = acquisition("WA_Margin_2022", (47.002, -122.010), (47.010, -121.980));
        let coverage = evaluate_coverage(&request, &frame, vec![core, margin]);
        assert_eq!(coverage.covered_fraction, 1.0);
        assert_eq!(coverage.ids(), vec!["WA_Core_2023"]);
    }

    #[test]
    fn catalog_names_that_could_escape_the_bucket_are_refused() {
        assert!(is_safe_catalog_name("WA_KingCounty_2023"));
        assert!(!is_safe_catalog_name("../../etc/passwd"));
        assert!(!is_safe_catalog_name("a/b"));
        assert!(!is_safe_catalog_name(""));
        assert!(!is_safe_catalog_name("x?y=1"));
    }

    #[test]
    fn ept_urls_are_restricted_to_the_selected_provider() {
        assert!(trusted_ept_url(
            DsmSource::Usgs3dep,
            "https://s3-us-west-2.amazonaws.com/usgs-lidar-public/WA_Test/ept.json"
        ));
        assert!(!trusted_ept_url(
            DsmSource::Usgs3dep,
            "https://example.com/ept.json"
        ));
        assert!(!trusted_ept_url(
            DsmSource::Usgs3dep,
            "http://s3-us-west-2.amazonaws.com/usgs-lidar-public/WA_Test/ept.json"
        ));
        assert!(!trusted_ept_url(
            DsmSource::NoaaDigitalCoast,
            "https://s3-us-west-2.amazonaws.com/usgs-lidar-public/WA_Test/ept.json"
        ));
    }

    #[test]
    fn usgs_catalog_name_builds_a_trusted_ept_url() {
        let feature = serde_json::json!({
            "id": "WA_KingCounty_2023",
            "properties": {"name": "WA_KingCounty_2023"}
        });
        assert_eq!(
            usgs_feature_ept_url(&feature).as_deref(),
            Some(
                "https://s3-us-west-2.amazonaws.com/usgs-lidar-public/WA_KingCounty_2023/ept.json"
            )
        );
    }

    #[test]
    fn multipolygon_extents_are_flattened_for_containment_tests() {
        let geometry = serde_json::json!({
            "type": "MultiPolygon",
            "coordinates": [
                [[[-123.0, 46.0], [-122.0, 46.0], [-122.0, 47.0], [-123.0, 47.0], [-123.0, 46.0]]],
                [[[-121.0, 46.0], [-120.0, 46.0], [-120.0, 47.0], [-121.0, 47.0], [-121.0, 46.0]]]
            ]
        });
        let rings = geometry_rings(&geometry);
        assert_eq!(rings.len(), 2);
        assert!(point_in_ring(&rings[0], -122.5, 46.5));
        assert!(!point_in_ring(&rings[0], -120.5, 46.5));
        assert!(point_in_ring(&rings[1], -120.5, 46.5));
    }

    #[test]
    fn complete_empty_catalog_is_cached_until_cleared() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(directory.path());
        let request = request((0.0, 0.0), (0.0, 0.09));
        let cancel = Arc::new(AtomicBool::new(false));

        let mut calls = 0usize;
        let first = resolve_with(&request, &cancel, || {
            calls += 1;
            Ok(cache::CatalogEntry {
                acquisitions: Vec::new(),
                complete: true,
            })
        })
        .expect_err("complete empty catalog must report NoAcquisitionCoverage");
        assert_eq!(first.code, SurfaceErrorCode::NoAcquisitionCoverage);
        assert_eq!(calls, 1);

        let second = resolve_with(&request, &cancel, || {
            panic!("cached complete empty catalog must not invoke fetch again");
        })
        .expect_err("cached empty catalog must still report NoAcquisitionCoverage");
        assert_eq!(second.code, SurfaceErrorCode::NoAcquisitionCoverage);

        cache::clear_uncovered_surfaces();
        let recovered = resolve_with(&request, &cancel, || {
            calls += 1;
            Ok(cache::CatalogEntry {
                acquisitions: vec![acquisition("Recovered_2024", (-0.01, -0.01), (0.01, 0.1))],
                complete: true,
            })
        })
        .expect("clearing uncovered records retries discovery");
        assert_eq!(recovered.ids(), vec!["Recovered_2024"]);
        assert_eq!(calls, 2);
    }
}
