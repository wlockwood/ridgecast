//! Decoded-surface residency, persisted descriptors, and cache-only queries.

use super::coverage_geometry::{
    bounds_for_rings, coverage_contains, geo_bounds_area, ring_to_wgs84,
};
use super::node_cache::plan_uncovered_cleanup;
use super::overlay::{
    GeoBounds, MeasuredSurface, PreparedOverlay, ReusePolicy, frozen_local_surfaces,
    order_display_overlays, order_overlays,
};
use super::publication::{
    CoverageAttribution, PUBLICATION_LOCK, SURFACE_FORMAT, SurfaceManifest, directory_size,
    directory_size_if, load_surface, load_surface_cancellable, read_manifest_bytes,
};
use super::requests::{SurfaceRequestKind, surface_key_for};
use super::{ALGORITHM_VERSION, SupportDiagnostic, SupportSummary, memory};
use crate::engine::lidar::report::PreparationReport;
use crate::engine::lidar::{PairRequest, cache, geometry, surface as surface_extract};
use crate::engine::propagation::{DsmSource, GroundPolicy};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};

pub(super) static DECODED_CACHE_LIMIT_BYTES: AtomicU64 = AtomicU64::new(4096 * 1024 * 1024);
pub(super) static DECODED_CACHE_AUTOMATIC: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_decoded_cache_automatic(automatic: bool) {
    DECODED_CACHE_AUTOMATIC.store(automatic, Ordering::Relaxed);
    static REGISTER: std::sync::Once = std::sync::Once::new();
    REGISTER.call_once(|| {
        crate::engine::decoded_memory::register_cache(&SURFACES, |cache| {
            let (own_bytes, mut candidates) = if let Ok(cache) = cache.try_lock() {
                (cache.bytes, cache.eviction_candidates())
            } else {
                return;
            };
            let limit = if DECODED_CACHE_AUTOMATIC.load(Ordering::Relaxed) {
                crate::engine::decoded_memory::allowance(own_bytes)
            } else {
                decoded_cache_limit()
            };
            if own_bytes <= limit {
                return;
            }
            candidates.sort_unstable_by_key(|(_, stamp)| *stamp);
            candidates.truncate(16);
            let retired = if let Ok(mut cache) = cache.try_lock() {
                cache.trim_candidates(limit, candidates)
            } else {
                Vec::new()
            };
            drop(retired);
        })
    });
}

/// Sets the decoded-surface RAM budget, floored at 512 MiB so a bad setting cannot make every
/// surface evict itself.
pub fn set_decoded_cache_limit(bytes: u64) {
    DECODED_CACHE_LIMIT_BYTES.store(bytes.max(512 * 1024 * 1024), Ordering::Relaxed);
}

pub fn decoded_cache_limit() -> u64 {
    if DECODED_CACHE_AUTOMATIC.load(Ordering::Relaxed) {
        // Preserve the minimum build allowance; retention itself may shrink
        // below it. Job admission still accounts for its pinned working set.
        crate::engine::decoded_memory::target_bytes().max(512 * 1024 * 1024)
    } else {
        DECODED_CACHE_LIMIT_BYTES.load(Ordering::Relaxed)
    }
}

// Map-visible decoded residency changes independently of the persistent index.
// The native data revision remains stable for ordinary known-disk cache hits.
pub(super) static DECODED_DISPLAY_REVISION: AtomicU64 = AtomicU64::new(0);
pub(super) static SURFACES: LazyLock<Arc<Mutex<SurfaceMemoryCache>>> = LazyLock::new(|| {
    Arc::new(Mutex::new(SurfaceMemoryCache {
        display_revision: Some(&DECODED_DISPLAY_REVISION),
        ..Default::default()
    }))
});

pub(super) static INDEX: LazyLock<Mutex<SurfaceIndex>> =
    LazyLock::new(|| Mutex::new(SurfaceIndex::default()));
static MEMORY_HITS: AtomicU64 = AtomicU64::new(0);
pub(super) static DISK_HITS: AtomicU64 = AtomicU64::new(0);
static COVERAGE_REUSES: AtomicU64 = AtomicU64::new(0);
pub(super) static BUILDS: AtomicU64 = AtomicU64::new(0);
pub(super) static FAILURES: AtomicU64 = AtomicU64::new(0);
static DATA_REVISION: AtomicU64 = AtomicU64::new(0);
static LAST_EVENT: LazyLock<RwLock<String>> =
    LazyLock::new(|| RwLock::new("No LiDAR surface activity yet".to_string()));
pub(super) static DECODE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
/// Frozen calculations also obey a finite retained-raster budget.
pub(super) const MAX_CONTEXT_OVERLAYS: usize = 256;

#[derive(Clone, Debug)]
pub(super) struct CachedSurface {
    pub(super) surface: Arc<PreparedOverlay>,
    pub(super) bytes: u64,
    last_used: u64,
}

#[derive(Default)]
pub(super) struct SurfaceMemoryCache {
    pub(super) entries: HashMap<String, CachedSurface>,
    pub(super) bytes: u64,
    pub(super) clock: u64,
    pub(super) display_revision: Option<&'static AtomicU64>,
}

/// Decoded-surface LRU bounded by bytes, not entry count. Always reached through the `SURFACES`
/// mutex.
impl SurfaceMemoryCache {
    /// Returns the surface and marks it most recently used.
    pub(super) fn get(&mut self, key: &str) -> Option<Arc<PreparedOverlay>> {
        let entry = self.entries.get_mut(key)?;
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        MEMORY_HITS.fetch_add(1, Ordering::Relaxed);
        Some(entry.surface.clone())
    }

    pub(super) fn insert(&mut self, key: String, surface: Arc<PreparedOverlay>) {
        memory::track_overlay(&surface);
        let own_bytes = self
            .bytes
            .saturating_sub(self.entries.get(&key).map_or(0, |old| old.bytes))
            .saturating_add(surface.decoded_bytes());
        let limit = if DECODED_CACHE_AUTOMATIC.load(Ordering::Relaxed) {
            crate::engine::decoded_memory::allowance(own_bytes)
        } else {
            decoded_cache_limit()
        };
        self.insert_with_limit(key, surface, limit);
    }

    /// Evicts least-recently-used entries until under `limit_bytes`, but never the last one, so a
    /// single oversized surface stays resident. Bumps the display revision only when the set of
    /// resident surfaces actually changed (re-inserting the same `Arc` does not).
    pub(super) fn insert_with_limit(
        &mut self,
        key: String,
        surface: Arc<PreparedOverlay>,
        limit_bytes: u64,
    ) {
        let mut changed = true;
        if let Some(previous) = self.entries.remove(&key) {
            changed = !Arc::ptr_eq(&previous.surface, &surface);
            self.bytes = self.bytes.saturating_sub(previous.bytes);
        }
        self.clock = self.clock.wrapping_add(1);
        let bytes = surface.decoded_bytes();
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            CachedSurface {
                surface,
                bytes,
                last_used: self.clock,
            },
        );
        let retired = self.evict_to_limit(limit_bytes);
        changed |= !retired.is_empty();
        if changed && let Some(revision) = self.display_revision {
            revision.fetch_add(1, Ordering::Release);
        }
    }

    fn trim_candidates(
        &mut self,
        limit_bytes: u64,
        candidates: Vec<(String, u64)>,
    ) -> Vec<CachedSurface> {
        let retired = self.evict_candidates(limit_bytes, candidates);
        if !retired.is_empty()
            && let Some(revision) = self.display_revision
        {
            revision.fetch_add(1, Ordering::Release);
        }
        retired
    }

    pub(super) fn evict_to_limit(&mut self, limit_bytes: u64) -> Vec<CachedSurface> {
        if self.bytes <= limit_bytes {
            return Vec::new();
        }
        let mut candidates = self.eviction_candidates();
        candidates.sort_unstable_by_key(|(_, stamp)| *stamp);
        self.evict_candidates(limit_bytes, candidates)
    }

    fn eviction_candidates(&self) -> Vec<(String, u64)> {
        self.entries
            .iter()
            .map(|(key, entry)| (key.clone(), entry.last_used))
            .collect()
    }

    fn evict_candidates(
        &mut self,
        limit_bytes: u64,
        candidates: Vec<(String, u64)>,
    ) -> Vec<CachedSurface> {
        let mut retired = Vec::new();
        for (key, stamp) in candidates {
            if self.bytes <= limit_bytes || self.entries.len() <= 1 {
                break;
            }
            if self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.last_used == stamp)
                && let Some(removed) = self.entries.remove(&key)
            {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
                retired.push(removed);
            }
        }
        retired
    }

    pub(super) fn intersecting(&mut self, bounds: GeoBounds) -> Vec<Arc<PreparedOverlay>> {
        let mut surfaces = Vec::new();
        for entry in self.entries.values_mut() {
            if entry.surface.bounds().intersects(bounds) {
                self.clock = self.clock.wrapping_add(1);
                entry.last_used = self.clock;
                MEMORY_HITS.fetch_add(1, Ordering::Relaxed);
                surfaces.push(entry.surface.clone());
            }
        }
        surfaces
    }
}

#[derive(Clone)]
pub(super) struct SurfaceDescriptor {
    pub(super) key: String,
    pub(super) directory: PathBuf,
    pub(super) bounds: GeoBounds,
    pub(super) frame: geometry::LocalFrame,
    pub(super) dsm_source: Option<DsmSource>,
    pub(super) catalog_source_id: Option<String>,
    pub(super) catalog_revision: Option<[u8; 32]>,
    pub(super) resolution_m: f64,
    pub(super) coverage_ring: Vec<(f64, f64)>,
    pub(super) coverage_rings: Vec<Vec<(f64, f64)>>,
    pub(super) request_kind: Option<SurfaceRequestKind>,
    pub(super) attribution: CoverageAttribution,
    pub(super) disk_bytes: u64,
    pub(super) support_summary: SupportSummary,
    pub(super) source_complete: bool,
    pub(super) content_digest: Option<[u8; 32]>,
    pub(super) fingerprint: Option<u64>,
    pub(super) has_supplied_surfaces: bool,
    pub(super) validated_inventory: Option<[u8; 32]>,
}

#[derive(Default)]
pub(super) struct SurfaceIndex {
    pub(super) root: Option<PathBuf>,
    pub(super) entries: Vec<SurfaceDescriptor>,
    pub(super) scanned: bool,
}

#[derive(Clone, Debug)]
pub struct DsmCacheStatus {
    pub support_summary: SupportSummary,
    pub decoded_surfaces: usize,
    pub decoded_bytes: u64,
    pub decoded_limit_bytes: u64,
    pub indexed_surfaces: usize,
    pub link_surfaces: usize,
    pub blob_surfaces: usize,
    pub unclassified_surfaces: usize,
    pub disk_link_bytes: u64,
    pub disk_blob_bytes: u64,
    pub disk_context_bytes: u64,
    pub disk_unclassified_bytes: u64,
    pub memory_hits: u64,
    pub disk_hits: u64,
    pub coverage_reuses: u64,
    pub builds: u64,
    pub failures: u64,
    pub last_event: String,
}
#[derive(Clone, Debug, Default)]
struct CachedIndexSummary {
    data_revision: u64,
    decoded_revision: u64,
    support_summary: SupportSummary,
    decoded_surfaces: usize,
    decoded_bytes: u64,
    decoded_limit_bytes: u64,
    indexed_surfaces: usize,
    link_surfaces: usize,
    blob_surfaces: usize,
    unclassified_surfaces: usize,
    disk_link_bytes: u64,
    disk_blob_bytes: u64,
    disk_context_bytes: u64,
    disk_unclassified_bytes: u64,
}

static LAST_STATUS_SUMMARY: LazyLock<Mutex<CachedIndexSummary>> =
    LazyLock::new(|| Mutex::new(CachedIndexSummary::default()));

/// How surface requests were answered so far in this process. Cheap enough to
/// read around every task, unlike [`cache_status`].
pub struct ReuseCounters {
    pub memory_hits: u64,
    pub disk_hits: u64,
    /// Answered by a larger cached surface covering the requested area.
    pub area_reuses: u64,
    pub builds: u64,
    pub failures: u64,
}

pub fn reuse_counters() -> ReuseCounters {
    ReuseCounters {
        memory_hits: MEMORY_HITS.load(Ordering::Relaxed),
        disk_hits: DISK_HITS.load(Ordering::Relaxed),
        area_reuses: COVERAGE_REUSES.load(Ordering::Relaxed),
        builds: BUILDS.load(Ordering::Relaxed),
        failures: FAILURES.load(Ordering::Relaxed),
    }
}

/// Snapshot of cache sizes and counters for the status UI. Never blocks on the cache locks: when
/// a build holds them it serves the last summary with live counters, so it is safe on the UI
/// thread. The per-entry totals are only recomputed when a revision counter moved.
pub fn cache_status() -> DsmCacheStatus {
    let current_data_rev = DATA_REVISION.load(Ordering::Acquire);
    let current_decoded_rev = DECODED_DISPLAY_REVISION.load(Ordering::Acquire);

    if let (Ok(cache), Ok(index)) = (SURFACES.try_lock(), INDEX.try_lock()) {
        let mut summary = LAST_STATUS_SUMMARY
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if summary.data_revision != current_data_rev
            || summary.decoded_revision != current_decoded_rev
            || summary.indexed_surfaces != index.entries.len()
        {
            let indexed_surfaces = index.entries.len();
            let link_surfaces = index
                .entries
                .iter()
                .filter(|entry| entry.request_kind == Some(SurfaceRequestKind::Link))
                .count();
            let blob_surfaces = index
                .entries
                .iter()
                .filter(|entry| entry.request_kind == Some(SurfaceRequestKind::Blob))
                .count();
            let unclassified_surfaces = indexed_surfaces - link_surfaces - blob_surfaces;
            let mut disk_link_bytes = 0;
            let mut disk_blob_bytes = 0;
            let mut disk_context_bytes = 0;
            let mut disk_unclassified_bytes = 0;
            let mut support_summary = SupportSummary::default();
            for entry in &index.entries {
                support_summary.add(&entry.support_summary);
                let (link, blob, context, unclassified) =
                    attributed_disk_bytes(entry.disk_bytes, entry.attribution);
                disk_link_bytes += link;
                disk_blob_bytes += blob;
                disk_context_bytes += context;
                disk_unclassified_bytes += unclassified;
            }
            *summary = CachedIndexSummary {
                data_revision: current_data_rev,
                decoded_revision: current_decoded_rev,
                support_summary,
                decoded_surfaces: cache.entries.len(),
                decoded_bytes: cache.bytes,
                decoded_limit_bytes: decoded_cache_limit(),
                indexed_surfaces,
                link_surfaces,
                blob_surfaces,
                unclassified_surfaces,
                disk_link_bytes,
                disk_blob_bytes,
                disk_context_bytes,
                disk_unclassified_bytes,
            };
        } else {
            summary.decoded_surfaces = cache.entries.len();
            summary.decoded_bytes = cache.bytes;
            summary.decoded_limit_bytes = decoded_cache_limit();
        }
    }

    let summary = LAST_STATUS_SUMMARY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    DsmCacheStatus {
        support_summary: summary.support_summary,
        decoded_surfaces: summary.decoded_surfaces,
        decoded_bytes: summary.decoded_bytes,
        decoded_limit_bytes: summary.decoded_limit_bytes,
        indexed_surfaces: summary.indexed_surfaces,
        link_surfaces: summary.link_surfaces,
        blob_surfaces: summary.blob_surfaces,
        unclassified_surfaces: summary.unclassified_surfaces,
        disk_link_bytes: summary.disk_link_bytes,
        disk_blob_bytes: summary.disk_blob_bytes,
        disk_context_bytes: summary.disk_context_bytes,
        disk_unclassified_bytes: summary.disk_unclassified_bytes,
        memory_hits: MEMORY_HITS.load(Ordering::Relaxed),
        disk_hits: DISK_HITS.load(Ordering::Relaxed),
        coverage_reuses: COVERAGE_REUSES.load(Ordering::Relaxed),
        builds: BUILDS.load(Ordering::Relaxed),
        failures: FAILURES.load(Ordering::Relaxed),
        last_event: LAST_EVENT
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone(),
    }
}

/// Splits `bytes` proportionally by area into `(link, blob, context, unclassified)`. Entries
/// without usable attribution land wholly in `unclassified`. Rounding remainder goes to context.
pub(super) fn attributed_disk_bytes(
    bytes: u64,
    attribution: CoverageAttribution,
) -> (u64, u64, u64, u64) {
    let total = attribution.link_area_m2 + attribution.blob_area_m2 + attribution.context_area_m2;
    if !total.is_finite() || total <= 0.0 {
        return (0, 0, 0, bytes);
    }
    let link = ((bytes as f64 * attribution.link_area_m2 / total).round() as u64).min(bytes);
    let blob = ((bytes as f64 * attribution.blob_area_m2 / total).round() as u64)
        .min(bytes.saturating_sub(link));
    let used = link + blob;
    let context = bytes - used;
    (link, blob, context, 0)
}

/// Counts changes to the persistent surface index (a new surface, or changed content). Re-indexing
/// a surface already known does not move it, so downstream caches keyed on it stay valid.
pub fn data_revision() -> u64 {
    DATA_REVISION.load(Ordering::Relaxed)
}

/// Decoded insertion/replacement/eviction revision for cache-only map renderers.
/// Reading this counter never locks, decodes or acquires a native surface.
pub fn decoded_display_revision() -> u64 {
    DECODED_DISPLAY_REVISION.load(Ordering::Acquire)
}

/// Indexes lightweight manifests so cache status and map visibility are ready
/// before the first propagation request. Raster pixels remain lazily decoded.
pub fn initialize_cache_index() {
    ensure_surface_index();
}

/// Spawns background indexing for persistent manifests so cache status and map
/// visibility are ready off the UI thread. Calls `on_complete` upon finish.
pub fn initialize_cache_index_async(on_complete: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .name("dsm-cache-index".to_string())
        .spawn(move || {
            ensure_surface_index();
            on_complete();
        })
        .expect("could not spawn LiDAR cache index thread");
}
/// Reconstructed surface and support at one point, from decoded memory only.
///
/// Cache-only by design: this backs a hover readout, so it must never trigger a
/// catalog query or a point-cloud download. A `None` means "nothing prepared
/// here with a numeric height", not "no obstruction".
pub fn cached_surface_at(lat: f64, lon: f64) -> Option<MeasuredSurface> {
    cached_surface_at_with_settings(lat, lon, &crate::engine::propagation::settings())
}

pub fn cached_surface_at_with_policy(
    lat: f64,
    lon: f64,
    policy: GroundPolicy,
) -> Option<MeasuredSurface> {
    let mut settings = crate::engine::propagation::settings();
    settings.itm_dsm.ground_policy = policy;
    cached_surface_at_with_settings(lat, lon, &settings)
}

/// Memory-only diagnostic selection using one caller's policy and registered
/// pair priority. Native public cache inspection remains shared.
pub fn cached_surface_at_with_settings(
    lat: f64,
    lon: f64,
    settings: &crate::engine::propagation::PropagationSettings,
) -> Option<MeasuredSurface> {
    let policy = settings.itm_dsm.ground_policy;
    // A degenerate box is enough; surfaces are indexed by their own extent and
    // the intersection test is inclusive.
    let overlays = cached_overlays_for_bounds_with_settings(
        GeoBounds {
            west: lon,
            south: lat,
            east: lon,
            north: lat,
        },
        settings,
    );
    // A rejected preferred acquisition must not hide usable older evidence.
    overlays
        .iter()
        .find_map(|overlay| overlay.diagnostic_at(lat, lon, policy, true))
        .or_else(|| {
            overlays
                .iter()
                .find_map(|overlay| overlay.diagnostic_at(lat, lon, policy, false))
        })
}

/// Includes evidence for cells lacking a numeric obstruction (for example a
/// roof with missing classified ground). Memory-only, like the hover sampler.
pub fn cached_support_at_with_policy(
    lat: f64,
    lon: f64,
    policy: GroundPolicy,
) -> Option<SupportDiagnostic> {
    let mut settings = crate::engine::propagation::settings();
    settings.itm_dsm.ground_policy = policy;
    cached_support_at_with_settings(lat, lon, &settings)
}

/// Native evidence only; valid supplied raster products have no native counts.
pub fn cached_support_at_with_settings(
    lat: f64,
    lon: f64,
    settings: &crate::engine::propagation::PropagationSettings,
) -> Option<SupportDiagnostic> {
    let policy = settings.itm_dsm.ground_policy;
    let overlays = cached_overlays_for_bounds_with_settings(
        GeoBounds {
            west: lon,
            east: lon,
            south: lat,
            north: lat,
        },
        settings,
    );
    if let Some(sample) = overlays
        .iter()
        .find_map(|overlay| overlay.diagnostic_at(lat, lon, policy, true))
        .or_else(|| {
            overlays
                .iter()
                .find_map(|overlay| overlay.diagnostic_at(lat, lon, policy, false))
        })
    {
        return sample.support;
    }
    overlays
        .iter()
        .find_map(|overlay| overlay.support_at(lat, lon, policy))
}

/// Returns only decoded in-memory surfaces that intersect a map tile.
///
/// Map rendering and hover diagnostics call this path, so a miss must stay a
/// miss: it may not acquire the decode lock or read a raster from disk.
pub fn cached_overlays_for_bounds(bounds: GeoBounds) -> Vec<Arc<PreparedOverlay>> {
    cached_overlays_for_bounds_with_settings(bounds, &crate::engine::propagation::settings())
}

/// Clones decoded handles and eager identities without I/O or payload hashing.
pub fn cached_overlays_for_bounds_with_settings(
    bounds: GeoBounds,
    settings: &crate::engine::propagation::PropagationSettings,
) -> Vec<Arc<PreparedOverlay>> {
    let mut overlays: Vec<_> = frozen_local_surfaces(settings)
        .into_iter()
        .filter_map(|local| {
            let b = local.height.source.bounds;
            let extent = GeoBounds {
                west: b.west,
                south: b.south,
                east: b.east,
                north: b.north,
            };
            if !extent.intersects(bounds) {
                return None;
            }
            // Content was hashed at import/restore, before the raster entered the store.
            let ordering_digest = local.height.digest;
            // Approximate east-west cell size, only used to rank this raster against LiDAR crops.
            let resolution_m = (extent.east - extent.west)
                * 111320.
                * ((extent.north + extent.south) * 0.5)
                    .to_radians()
                    .cos()
                    .abs()
                / local.height.source.width as f64;
            Some(Arc::new(
                PreparedOverlay {
                    local_surfaces: vec![local],
                    source_order: Vec::new(),
                    public_fallback: None,
                    source_details: Vec::new(),
                    ordering_digest,
                    fingerprint: 0,
                    remote_selection: None,
                    disk_identity: None,
                    frame: geometry::LocalFrame::centered(
                        (extent.north + extent.south) * 0.5,
                        (extent.east + extent.west) * 0.5,
                    ),
                    bounds: extent,
                    dsm_source: None,
                    catalog_source_id: None,
                    catalog_revision: None,
                    resolution_m,
                    coverage_ring: Vec::new(),
                    coverage_rings: Vec::new(),
                    request_kind: None,
                    attribution: CoverageAttribution::default(),
                    obstruction: Vec::new(),
                    ground: Vec::new(),
                    density: Vec::new(),
                    support: Vec::new(),
                    support_summary: SupportSummary::default(),
                    acquisition_ids: Vec::new(),
                    catalog_complete: true,
                    catalog_footprint_fraction: None,
                    preparation_report: PreparationReport::default(),
                }
                .with_fingerprint(),
            ))
        })
        .collect();
    overlays.extend(
        SURFACES
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .intersecting(bounds),
    );
    order_overlays(&mut overlays);
    overlays
}

/// Cache-only map composition, with native link corridors below blob surfaces.
///
/// Stable partitioning preserves supplied raster priority and the existing
/// resolution/geometry order within each group. Renderers fill uncovered cells
/// from later overlays, so links still supply gaps and extend beyond blobs.
pub fn cached_display_overlays_for_bounds_with_settings(
    bounds: GeoBounds,
    settings: &crate::engine::propagation::PropagationSettings,
) -> Vec<Arc<PreparedOverlay>> {
    let mut overlays = cached_overlays_for_bounds_with_settings(bounds, settings);
    order_display_overlays(&mut overlays);
    overlays
}

/// Restores intersecting persisted surfaces for map rendering, without acquiring
/// source data. Worker-only: manifest indexing and surface decoding perform I/O.
/// Retained surfaces obey the existing decoded-byte and overlay-count ceilings.
pub fn load_cached_display_overlays_for_bounds_with_settings(
    bounds: GeoBounds,
    settings: &crate::engine::propagation::PropagationSettings,
    keep_running: impl Fn() -> bool,
) -> Option<Vec<Arc<PreparedOverlay>>> {
    if !keep_running() {
        return None;
    }
    ensure_surface_index();
    let mut descriptors: Vec<_> = INDEX
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entries
        .iter()
        .filter(|entry| entry.bounds.intersects(bounds))
        .cloned()
        .collect();
    descriptors.sort_by(|a, b| {
        (a.request_kind == Some(SurfaceRequestKind::Link))
            .cmp(&(b.request_kind == Some(SurfaceRequestKind::Link)))
            .then_with(|| a.resolution_m.total_cmp(&b.resolution_m))
            .then_with(|| geo_bounds_area(a.bounds).total_cmp(&geo_bounds_area(b.bounds)))
            .then_with(|| a.key.cmp(&b.key))
    });
    enum Candidate {
        Resident(Arc<PreparedOverlay>),
        Stored(Box<SurfaceDescriptor>),
    }
    let mut candidates: Vec<_> = cached_overlays_for_bounds_with_settings(bounds, settings)
        .into_iter()
        .map(Candidate::Resident)
        .collect();
    candidates.extend(descriptors.into_iter().map(Box::new).map(Candidate::Stored));
    // A resident link must not spend the allowance before a disk-only blob.
    candidates.sort_by_key(|candidate| match candidate {
        Candidate::Resident(surface)
            if surface
                .local_surfaces
                .iter()
                .any(|local| local.pair.is_some()) =>
        {
            0
        }
        Candidate::Resident(surface) => {
            1 + u8::from(surface.request_kind == Some(SurfaceRequestKind::Link))
        }
        Candidate::Stored(descriptor) => {
            1 + u8::from(descriptor.request_kind == Some(SurfaceRequestKind::Link))
        }
    });
    let limit = decoded_cache_limit().min(surface_extract::memory::available());
    let mut overlays = Vec::new();
    let mut bytes = 0_u64;
    for candidate in candidates {
        if !keep_running() {
            return None;
        }
        if bytes >= limit || overlays.len() >= MAX_CONTEXT_OVERLAYS {
            break;
        }
        let surface = match candidate {
            Candidate::Resident(surface) => Some(surface),
            Candidate::Stored(descriptor) => {
                surface_extract::memory::with_available(limit.saturating_sub(bytes), || {
                    load_descriptor_if(&descriptor, &keep_running)
                })
            }
        };
        if let Some(surface) = surface {
            if overlays
                .iter()
                .any(|existing| Arc::ptr_eq(existing, &surface))
            {
                continue;
            }
            let next_bytes = bytes.saturating_add(surface.decoded_bytes());
            if next_bytes > limit {
                continue;
            }
            bytes = next_bytes;
            overlays.push(surface);
        }
    }
    if !keep_running() {
        return None;
    }
    order_overlays(&mut overlays);
    order_display_overlays(&mut overlays);
    Some(overlays)
}
/// Scans the surface store's manifests once per cache root and then returns immediately. Does
/// directory I/O on the first call, so keep it off the UI thread (see
/// [`initialize_cache_index_async`]). Skips directories from other algorithm versions and
/// manifests that fail validation; they are treated as cache misses.
pub(super) fn ensure_surface_index() {
    ensure_surface_index_if(&|| true);
}

pub(super) fn ensure_surface_index_if(current: &impl Fn() -> bool) {
    if !current() {
        return;
    }
    let Some(root) = cache::Store::Surfaces.path() else {
        return;
    };
    {
        let index = INDEX.lock().unwrap_or_else(|error| error.into_inner());
        if index.root.as_ref() == Some(&root) && index.scanned {
            return;
        }
    }
    let mut scanned_entries = Vec::new();
    if let Ok(directories) = std::fs::read_dir(&root) {
        for directory in directories.flatten() {
            if !current() {
                return;
            }
            let key = directory.file_name().to_string_lossy().into_owned();
            if !key.starts_with(&format!("itm-v{ALGORITHM_VERSION}-")) {
                continue;
            }
            let path = directory.path();
            let _publication = PUBLICATION_LOCK.read().unwrap_or_else(|e| e.into_inner());
            let manifest: Option<SurfaceManifest> = read_manifest_bytes(&path.join("surface.json"))
                .and_then(|bytes| serde_json::from_slice(&bytes).ok());
            if let Some(manifest) = manifest
                && manifest.format == SURFACE_FORMAT
                && manifest.valid_selection()
                && (!manifest.support_files.is_empty() || !manifest.supplied_surfaces.is_empty())
                && manifest.support_files.len() == manifest.obstruction_files.len()
                && manifest.ground_files.len() == manifest.obstruction_files.len()
                && let Some(bounds) = manifest.bounds
            {
                let Some(disk_bytes) = directory_size_if(&path, current) else {
                    return;
                };
                let frame = geometry::LocalFrame::aligned(
                    manifest.origin_lat,
                    manifest.origin_lon,
                    manifest.bearing_rad,
                );
                let has_supplied_surfaces = !manifest.supplied_surfaces.is_empty();
                let validated_inventory = manifest.payload_identity.and_then(|expected| {
                    let inventory = crate::engine::link_cache::metadata_inventory(&path, current)?;
                    (manifest.payload_file_identity_if(&path, current) == Some(expected))
                        .then_some(inventory)
                });
                scanned_entries.push(SurfaceDescriptor {
                    key,
                    directory: path,
                    bounds,
                    frame,
                    dsm_source: manifest.dsm_source,
                    catalog_source_id: manifest.catalog_source_id.clone(),
                    catalog_revision: manifest.catalog_revision,
                    resolution_m: manifest.resolution_m,
                    coverage_ring: manifest.coverage_ring,
                    coverage_rings: manifest.coverage_rings,
                    request_kind: manifest.request_kind,
                    attribution: manifest.attribution,
                    disk_bytes,
                    content_digest: manifest.ordering_digest,
                    fingerprint: manifest.fingerprint,
                    has_supplied_surfaces,
                    validated_inventory,
                    source_complete: manifest.catalog_complete
                        && manifest.preparation_report.complete(),
                    support_summary: manifest.support_summary,
                });
            }
        }
    }
    let mut index = INDEX.lock().unwrap_or_else(|error| error.into_inner());
    // A cancelled scan must never replace the shared index with a partial one.
    if !current() || (index.root.as_ref() == Some(&root) && index.scanned) {
        return;
    }
    index.root = Some(root);
    index.entries = scanned_entries;
    index.scanned = true;
    DATA_REVISION.fetch_add(1, Ordering::Release);
}

pub(super) fn index_surface(key: &str, directory: &Path, surface: &PreparedOverlay) {
    let _ = index_surface_if(key, directory, surface, &|| true);
}

pub(super) fn index_surface_if(
    key: &str,
    directory: &Path,
    surface: &PreparedOverlay,
    current: &impl Fn() -> bool,
) -> Option<()> {
    // Finish both directory walks before replacing even the root of the accepted index.
    current().then_some(())?;
    let root = cache::Store::Surfaces.path();
    let disk_bytes = if root.is_some() {
        directory_size_if(directory, current)?
    } else {
        0
    };
    let cleanup = plan_uncovered_cleanup(key, surface.bounds(), current)?;
    current().then_some(())?;
    if let Some(root) = root {
        let mut index = INDEX.lock().unwrap_or_else(|error| error.into_inner());
        current().then_some(())?;
        if index.root.as_ref() != Some(&root) {
            index.root = Some(root);
            index.entries.clear();
            index.scanned = false;
        }
        if index_sized_surface_into(&mut index, key, directory, surface, disk_bytes) {
            DATA_REVISION.fetch_add(1, Ordering::Relaxed);
        }
    }
    cleanup();
    current().then_some(())
}

/// Adds or refreshes the descriptor for `key`. Returns true when the index changed in a way that
/// should move [`data_revision`]: a new surface, or known content replaced by different content.
pub(super) fn index_surface_into(
    index: &mut SurfaceIndex,
    key: &str,
    directory: &Path,
    surface: &PreparedOverlay,
) -> bool {
    index_sized_surface_into(index, key, directory, surface, directory_size(directory))
}

fn index_sized_surface_into(
    index: &mut SurfaceIndex,
    key: &str,
    directory: &Path,
    surface: &PreparedOverlay,
    disk_bytes: u64,
) -> bool {
    let mut changed = false;
    if let Some(entry) = index.entries.iter_mut().find(|entry| entry.key == key) {
        if entry
            .content_digest
            .is_some_and(|digest| digest != surface.ordering_digest)
        {
            changed = true;
        }
        entry.content_digest = Some(surface.ordering_digest);
        entry.fingerprint = Some(surface.cache_fingerprint());
        entry.has_supplied_surfaces = !surface.local_surfaces.is_empty();
        entry.validated_inventory = surface
            .disk_identity
            .as_ref()
            .map(|(_, identity)| *identity);
        entry.directory = directory.to_path_buf();
        entry.bounds = surface.bounds();
        entry.frame = surface.frame;
        entry.dsm_source = surface.dsm_source;
        entry.catalog_source_id = surface.catalog_source_id.clone();
        entry.catalog_revision = surface.catalog_revision;
        entry.resolution_m = surface.resolution_m;
        entry.coverage_ring = surface.coverage_ring.clone();
        entry.coverage_rings = surface.coverage_rings.clone();
        entry.request_kind = surface.request_kind;
        entry.attribution = surface.attribution;
        entry.disk_bytes = disk_bytes;
        entry.source_complete = surface.catalog_complete && surface.preparation_report.complete();
        entry.support_summary = surface.support_summary.clone();
    } else {
        index.entries.push(SurfaceDescriptor {
            key: key.to_string(),
            directory: directory.to_path_buf(),
            bounds: surface.bounds(),
            frame: surface.frame,
            dsm_source: surface.dsm_source,
            catalog_source_id: surface.catalog_source_id.clone(),
            catalog_revision: surface.catalog_revision,
            resolution_m: surface.resolution_m,
            coverage_ring: surface.coverage_ring.clone(),
            coverage_rings: surface.coverage_rings.clone(),
            request_kind: surface.request_kind,
            attribution: surface.attribution,
            disk_bytes,
            support_summary: surface.support_summary.clone(),
            content_digest: Some(surface.ordering_digest),
            fingerprint: Some(surface.cache_fingerprint()),
            has_supplied_surfaces: !surface.local_surfaces.is_empty(),
            validated_inventory: surface
                .disk_identity
                .as_ref()
                .map(|(_, identity)| *identity),
            source_complete: surface.catalog_complete && surface.preparation_report.complete(),
        });
        // Only a surface the index had never seen changes what the model will
        // answer, and so only that may invalidate anything downstream.
        //
        // This runs on cache hits too -- `lookup` and `load_or_build` both
        // re-index a surface they just read back from disk. Re-indexing a
        // known surface must therefore not move the revision: the revision is
        // still useful to map layers and diagnostics, but coverage caching is
        // intentionally independent of unrelated surface preparation.
        changed = true;
    }
    changed
}

/// Returns a compatible cached surface only when it contains the complete
/// requested preparation polygon. Partial intersections are still composed at
/// profile evaluation time, but are not treated as complete: doing so would
/// silently turn an uncovered part of a link back into categorical clutter.
pub(super) fn covering_surface(
    request: &PairRequest,
    policy: ReusePolicy,
) -> Option<Arc<PreparedOverlay>> {
    covering_surface_cancellable(request, policy, &Arc::new(AtomicBool::new(false)))
}

pub(super) fn covering_surface_cancellable(
    request: &PairRequest,
    policy: ReusePolicy,
    cancel: &Arc<AtomicBool>,
) -> Option<Arc<PreparedOverlay>> {
    request.validate().ok()?;
    let current = || !cancel.load(Ordering::Relaxed);
    ensure_surface_index_if(&current);
    if !current() {
        return None;
    }
    let exact_key = surface_key_for(request);
    let frame = geometry::LocalFrame::for_pair(request);
    let rings = geometry::surface_rings(request, &frame);
    let requested_rings: Vec<_> = rings
        .iter()
        .map(|ring| ring_to_wgs84(ring, &frame))
        .collect();
    let requested_bounds = bounds_for_rings(&rings, &frame)?;
    let mut candidates: Vec<_> = INDEX
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entries
        .iter()
        .take_while(|_| current())
        .filter(|entry| {
            entry.key != exact_key
                && (matches!(policy, ReusePolicy::Partial) || entry.source_complete)
                && entry.bounds.contains(requested_bounds)
        })
        .cloned()
        .collect();
    // Polygon proofs can be more expensive than metadata checks. Do not hold
    // the shared index lock while proving coverage.
    candidates.retain(|entry| {
        current() && descriptor_covers(entry, request, &requested_rings, requested_bounds)
    });
    // Prefer the smallest containing area, keeping broad node surfaces hot for
    // requests that genuinely need their full extent.
    candidates.sort_by(|left, right| {
        geo_bounds_area(left.bounds)
            .total_cmp(&geo_bounds_area(right.bounds))
            .then_with(|| left.key.cmp(&right.key))
    });
    let surface = candidates
        .iter()
        .take_while(|_| current())
        .find_map(|candidate| {
            if crate::offline_verification::inspecting() {
                let surface = load_surface_cancellable(&candidate.directory, cancel)?;
                return (policy.accepts(&surface)
                    && surface.dsm_source == Some(request.dsm_source)
                    && surface.catalog_source_id == request.catalog_source_id
                    && surface.catalog_revision == request.catalog_revision
                    && (surface.resolution_m - request.dsm_resolution_m).abs() < 1e-6
                    && surface.bounds.contains(requested_bounds)
                    && coverage_contains(
                        &surface.coverage_ring,
                        &surface.coverage_rings,
                        &requested_rings,
                    ))
                .then(|| Arc::new(surface));
            }
            load_descriptor_cancellable(candidate, cancel).filter(|surface| policy.accepts(surface))
        })?;
    COVERAGE_REUSES.fetch_add(1, Ordering::Relaxed);
    set_last_event(format!(
        "Reused a compatible cached LiDAR area covering {}",
        request.label
    ));
    Some(surface)
}

pub(super) fn descriptor_covers(
    entry: &SurfaceDescriptor,
    request: &PairRequest,
    requested_rings: &[Vec<(f64, f64)>],
    requested_bounds: GeoBounds,
) -> bool {
    entry.dsm_source == Some(request.dsm_source)
        && entry.catalog_source_id == request.catalog_source_id
        && entry.catalog_revision == request.catalog_revision
        && (entry.resolution_m - request.dsm_resolution_m).abs() < 1e-6
        && entry.bounds.contains(requested_bounds)
        && coverage_contains(&entry.coverage_ring, &entry.coverage_rings, requested_rings)
}

/// Returns the decoded surface for an indexed descriptor, reading it from disk if needed. Decodes
/// are serialized by `DECODE_LOCK` and the memory cache is re-checked after taking it, so
/// concurrent callers decode a given surface once.
#[cfg(test)]
pub(super) fn load_descriptor(descriptor: &SurfaceDescriptor) -> Option<Arc<PreparedOverlay>> {
    load_descriptor_if(descriptor, &|| true)
}

pub(super) fn load_descriptor_if(
    descriptor: &SurfaceDescriptor,
    keep_running: &impl Fn() -> bool,
) -> Option<Arc<PreparedOverlay>> {
    load_descriptor_using(descriptor, keep_running, load_surface)
}

fn load_descriptor_cancellable(
    descriptor: &SurfaceDescriptor,
    cancel: &Arc<AtomicBool>,
) -> Option<Arc<PreparedOverlay>> {
    load_descriptor_using(
        descriptor,
        &|| !cancel.load(Ordering::Relaxed),
        |directory| load_surface_cancellable(directory, cancel),
    )
}

fn load_descriptor_using(
    descriptor: &SurfaceDescriptor,
    keep_running: &impl Fn() -> bool,
    load: impl FnOnce(&Path) -> Option<PreparedOverlay>,
) -> Option<Arc<PreparedOverlay>> {
    if !keep_running() {
        return None;
    }
    if let Some(surface) = SURFACES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&descriptor.key)
    {
        return Some(surface);
    }
    let _decode = DECODE_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if !keep_running() {
        return None;
    }
    if let Some(surface) = SURFACES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&descriptor.key)
    {
        return Some(surface);
    }
    let surface = Arc::new(load(&descriptor.directory)?);
    index_surface_if(
        &descriptor.key,
        &descriptor.directory,
        &surface,
        keep_running,
    )?;
    DISK_HITS.fetch_add(1, Ordering::Relaxed);
    SURFACES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(descriptor.key.clone(), surface.clone());
    Some(surface)
}
pub(crate) fn set_last_event(message: impl Into<String>) {
    *LAST_EVENT
        .write()
        .unwrap_or_else(|error| error.into_inner()) = message.into();
}
/// Every stored or decoded surface of the same source and resolution that touches the request's
/// footprint, loading disk-indexed ones into memory. The flag is true when the overlay-count or
/// decoded-memory ceiling truncated the list. Used while freezing a plan, on a worker.
#[cfg(test)]
pub(super) fn cached_request_overlays(request: &PairRequest) -> (Vec<Arc<PreparedOverlay>>, bool) {
    cached_request_overlays_cancellable(request, &Arc::new(AtomicBool::new(false)))
}

pub(super) fn cached_request_overlays_cancellable(
    request: &PairRequest,
    cancel: &Arc<AtomicBool>,
) -> (Vec<Arc<PreparedOverlay>>, bool) {
    let current = || !cancel.load(Ordering::Relaxed);
    if !current() || request.validate().is_err() {
        return (Vec::new(), false);
    }
    let frame = geometry::LocalFrame::for_pair(request);
    let rings = geometry::surface_rings(request, &frame);
    let Some(bounds) = bounds_for_rings(&rings, &frame) else {
        return (Vec::new(), false);
    };
    ensure_surface_index_if(&current);
    let mut descriptors: Vec<_> = INDEX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .iter()
        .take_while(|_| current())
        .filter(|entry| {
            entry.bounds.intersects(bounds)
                && entry.dsm_source == Some(request.dsm_source)
                && entry.catalog_source_id == request.catalog_source_id
                && entry.catalog_revision == request.catalog_revision
                && (entry.resolution_m - request.dsm_resolution_m).abs() < 1e-6
        })
        .cloned()
        .collect();
    descriptors.sort_by(|a, b| {
        geo_bounds_area(a.bounds)
            .total_cmp(&geo_bounds_area(b.bounds))
            .then_with(|| a.key.cmp(&b.key))
    });
    let mut limited = descriptors.len() > MAX_CONTEXT_OVERLAYS;
    let mut overlays = Vec::new();
    let mut bytes = 0_u64;
    for descriptor in descriptors.iter().take(MAX_CONTEXT_OVERLAYS) {
        if !current() {
            return (Vec::new(), false);
        }
        if let Some(surface) = surface_extract::memory::with_available(
            surface_extract::memory::available().saturating_sub(bytes),
            || load_descriptor_cancellable(descriptor, cancel),
        ) {
            bytes = bytes.saturating_add(surface.decoded_bytes());
            if bytes > decoded_cache_limit() {
                limited = true;
                break;
            }
            overlays.push(surface);
        }
    }
    overlays.extend(
        SURFACES
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .intersecting(bounds)
            .into_iter()
            .filter(|surface| {
                surface.dsm_source == Some(request.dsm_source)
                    && surface.catalog_source_id == request.catalog_source_id
                    && surface.catalog_revision == request.catalog_revision
                    && (surface.resolution_m - request.dsm_resolution_m).abs() < 1e-6
            }),
    );
    order_overlays(&mut overlays);
    (overlays, limited)
}
