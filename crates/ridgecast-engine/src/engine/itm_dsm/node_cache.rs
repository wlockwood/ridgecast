//! Cache preflight and surface identity for node coverage.

use super::coverage_geometry::{bounds_for_rings, geo_bounds_area, ring_to_wgs84};
use super::overlay::{GeoBounds, PreparedOverlay};
use super::plan::SurfacePlan;
use super::publication::PUBLICATION_LOCK;
use super::requests::{
    Site, SurfaceRequestKind, blob_request_for, expanded_for_miss, surface_key_for,
    valid_extraction_settings,
};
use super::surface_cache::{
    INDEX, MAX_CONTEXT_OVERLAYS, SURFACES, SurfaceDescriptor, decoded_cache_limit,
    descriptor_covers, ensure_surface_index, ensure_surface_index_if,
};
use crate::engine::lidar::{PairRequest, cache, geometry};
use crate::engine::propagation::DsmSource;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

/// Stable cache-key input for the prepared surface a coverage node can use.
/// A missing surface is distinct from any prepared surface, but surfaces for
/// unrelated nodes do not affect this value.
pub fn node_surface_revision(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
) -> u64 {
    node_surface_revision_with_settings(site, land_cover, &crate::engine::propagation::settings())
}

/// Returns 0 when no surface is available for the node (nothing cached, or the feature is off).
/// Cache-only: it plans against what is already stored and never acquires data.
pub fn node_surface_revision_with_settings(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
    settings: &crate::engine::propagation::PropagationSettings,
) -> u64 {
    prepared_node_revision(
        site,
        land_cover,
        settings,
        &Arc::new(AtomicBool::new(false)),
    )
}

fn prepared_node_revision(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
    settings: &crate::engine::propagation::PropagationSettings,
    cancel: &Arc<AtomicBool>,
) -> u64 {
    if cancel.load(Ordering::Relaxed) {
        return 0;
    }
    SurfacePlan::cached(
        std::slice::from_ref(site),
        &[],
        land_cover,
        settings,
        cancel,
    )
    .prepare(cancel, false)
    .map(|context| context.node_revision(site))
    .unwrap_or(0)
}

#[derive(Clone)]
struct CachedSurfaceMeta {
    key: String,
    arc_ptr: Option<usize>,
    dsm_source: Option<DsmSource>,
    catalog_source_id: Option<String>,
    catalog_revision: Option<[u8; 32]>,
    resolution_m: f64,
    request_kind: Option<SurfaceRequestKind>,
    frame: geometry::LocalFrame,
    bounds: GeoBounds,
    coverage_ring: Vec<(f64, f64)>,
    coverage_rings: Vec<Vec<(f64, f64)>>,
    ordering_digest: [u8; 32],
    fingerprint: u64,
}

impl CachedSurfaceMeta {
    fn from_descriptor(
        descriptor: &SurfaceDescriptor,
        current: &impl Fn() -> bool,
    ) -> Option<Self> {
        if descriptor.has_supplied_surfaces {
            return None;
        }
        let expected = descriptor.validated_inventory?;
        let _publication = PUBLICATION_LOCK.read().unwrap_or_else(|e| e.into_inner());
        if crate::engine::link_cache::metadata_inventory(&descriptor.directory, current)
            != Some(expected)
        {
            return None;
        }
        Some(Self {
            key: descriptor.key.clone(),
            arc_ptr: None,
            dsm_source: descriptor.dsm_source,
            catalog_source_id: descriptor.catalog_source_id.clone(),
            catalog_revision: descriptor.catalog_revision,
            resolution_m: descriptor.resolution_m,
            request_kind: descriptor.request_kind,
            frame: descriptor.frame,
            bounds: descriptor.bounds,
            coverage_ring: descriptor.coverage_ring.clone(),
            coverage_rings: descriptor.coverage_rings.clone(),
            ordering_digest: descriptor.content_digest?,
            fingerprint: descriptor.fingerprint?,
        })
    }

    fn from_overlay(key: String, surface: &Arc<PreparedOverlay>) -> Option<Self> {
        if !surface.local_surfaces.is_empty() {
            return None;
        }
        Some(Self {
            key,
            arc_ptr: Some(Arc::as_ptr(surface) as usize),
            dsm_source: surface.dsm_source,
            catalog_source_id: surface.catalog_source_id.clone(),
            catalog_revision: surface.catalog_revision,
            resolution_m: surface.resolution_m,
            request_kind: surface.request_kind,
            frame: surface.frame,
            bounds: surface.bounds,
            coverage_ring: surface.coverage_ring.clone(),
            coverage_rings: surface.coverage_rings.clone(),
            ordering_digest: surface.ordering_digest,
            fingerprint: surface.cache_fingerprint(),
        })
    }

    fn same_area(&self, other: &Self) -> bool {
        self.dsm_source == other.dsm_source
            && self.catalog_source_id == other.catalog_source_id
            && self.catalog_revision == other.catalog_revision
            && self.resolution_m == other.resolution_m
            && self.request_kind == other.request_kind
            && self.coverage_ring == other.coverage_ring
            && self.coverage_rings == other.coverage_rings
            && self.frame.origin_lat == other.frame.origin_lat
            && self.frame.origin_lon == other.frame.origin_lon
            && self.frame.bearing_rad == other.frame.bearing_rad
    }

    fn cmp_overlay_order(&self, other: &Self) -> std::cmp::Ordering {
        let kind = |meta: &Self| match meta.request_kind {
            Some(SurfaceRequestKind::Link) => 0,
            Some(SurfaceRequestKind::Blob) => 1,
            None => 2,
        };
        self.resolution_m
            .total_cmp(&other.resolution_m)
            .then_with(|| kind(self).cmp(&kind(other)))
            .then_with(|| geo_bounds_area(self.bounds).total_cmp(&geo_bounds_area(other.bounds)))
            .then_with(|| self.frame.origin_lat.total_cmp(&other.frame.origin_lat))
            .then_with(|| self.frame.origin_lon.total_cmp(&other.frame.origin_lon))
            .then_with(|| self.frame.bearing_rad.total_cmp(&other.frame.bearing_rad))
            .then_with(|| self.bounds.west.total_cmp(&other.bounds.west))
            .then_with(|| self.bounds.south.total_cmp(&other.bounds.south))
            .then_with(|| self.bounds.east.total_cmp(&other.bounds.east))
            .then_with(|| self.bounds.north.total_cmp(&other.bounds.north))
            .then_with(|| self.ordering_digest.cmp(&other.ordering_digest))
            .then_with(|| self.key.cmp(&other.key))
    }
}

/// Ensures LiDAR source catalogs and the on-disk surface manifest index are loaded on a worker
/// before parallel cache preflight checks run.
pub(crate) fn warm_cached_surface_index() {
    crate::engine::lidar::sources::ensure_loaded_on_worker();
    ensure_surface_index();
}

/// Outcome of checking whether a node already has a usable measured-surface
/// state for coverage preflight without decoding persisted rasters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachedNodeSurfaceStatus {
    /// Measured node surfaces are off/invalid, or no land-cover footprint can
    /// be formed (outside NLCD with no WorldCover, or empty footprint on a
    /// complete tile). Revision 0 is final and reusable in preflight.
    NoSurfaceNeeded,
    /// Clutter footprints exist, but online discovery already confirmed
    /// `NoAcquisitionCoverage` under the current catalog configuration in
    /// this session. Revision 0 is reusable in preflight until invalidated.
    ConfirmedUncovered,
    /// A prepared measured surface exists with this non-zero revision.
    Measured(u64),
    /// A measured surface may still be obtainable (downloadable NLCD tile not
    /// yet loaded, or clutter footprints exist without a cached surface or
    /// confirmed absence of coverage).
    NeedsPreparation,
}

impl CachedNodeSurfaceStatus {
    pub fn revision(self) -> u64 {
        match self {
            Self::Measured(revision) => revision,
            Self::NoSurfaceNeeded | Self::ConfirmedUncovered | Self::NeedsPreparation => 0,
        }
    }

    pub fn is_fallback_without_surface(self) -> bool {
        matches!(self, Self::ConfirmedUncovered | Self::NeedsPreparation)
    }
}

type UncoveredSurfaceKey = (Option<PathBuf>, String, String);

static UNCOVERED_SURFACES: LazyLock<Mutex<lru::LruCache<UncoveredSurfaceKey, GeoBounds>>> =
    LazyLock::new(|| {
        Mutex::new(lru::LruCache::new(
            std::num::NonZeroUsize::new(2048).expect("non-zero cache capacity"),
        ))
    });

fn uncovered_surface_key(request: &PairRequest) -> UncoveredSurfaceKey {
    let expanded = expanded_for_miss(request);
    (
        cache::Store::Surfaces.path(),
        surface_key_for(request),
        cache::catalog_key(&expanded),
    )
}

fn uncovered_surface_file_key(key: &UncoveredSurfaceKey) -> String {
    cache::uncovered_surface_file_key(&key.1, &key.2)
}

pub(super) fn is_confirmed_uncovered(request: &PairRequest) -> bool {
    let key = uncovered_surface_key(request);
    if UNCOVERED_SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .peek(&key)
        .is_some()
    {
        return true;
    }
    let file_key = uncovered_surface_file_key(&key);
    let Some(record) = cache::load_uncovered_surface(&file_key) else {
        return false;
    };
    if record.surface_key != key.1 {
        return false;
    }
    let bounds = GeoBounds {
        west: record.bounds[0],
        south: record.bounds[1],
        east: record.bounds[2],
        north: record.bounds[3],
    };
    UNCOVERED_SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(key, bounds);
    true
}

pub(super) fn record_uncovered_surface(request: &PairRequest) {
    let frame = geometry::LocalFrame::for_pair(request);
    let rings = geometry::surface_rings(request, &frame);
    let Some(bounds) = bounds_for_rings(&rings, &frame) else {
        return;
    };
    let key = uncovered_surface_key(request);
    let file_key = uncovered_surface_file_key(&key);
    let recorded_unix_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    cache::store_uncovered_surface(
        &file_key,
        &cache::UncoveredSurfaceRecord {
            format: cache::UNCOVERED_SURFACE_FORMAT_VERSION,
            surface_key: key.1.clone(),
            bounds: [bounds.west, bounds.south, bounds.east, bounds.north],
            recorded_unix_secs,
        },
    );
    UNCOVERED_SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(key, bounds);
}

pub(super) fn clear_uncovered_for_surface_key(exact_key: &str) {
    let current_root = cache::Store::Surfaces.path();
    {
        let mut cache = UNCOVERED_SURFACES.lock().unwrap_or_else(|e| e.into_inner());
        let stale: Vec<_> = cache
            .iter()
            .filter(|(key, _)| key.0 == current_root && key.1 == exact_key)
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            cache.pop(&key);
        }
    }
    cache::remove_uncovered_surfaces_matching(|record| record.surface_key == exact_key);
}

pub(super) fn plan_uncovered_cleanup(
    surface_key: &str,
    bounds: GeoBounds,
    current: &impl Fn() -> bool,
) -> Option<impl FnOnce()> {
    let current_root = cache::Store::Surfaces.path();
    let remove_files = cache::plan_uncovered_removals(
        move |record| {
            let entry_bounds = GeoBounds {
                west: record.bounds[0],
                south: record.bounds[1],
                east: record.bounds[2],
                north: record.bounds[3],
            };
            record.surface_key == surface_key || entry_bounds.intersects(bounds)
        },
        current,
    )?;
    Some(move || {
        let mut cache = UNCOVERED_SURFACES.lock().unwrap_or_else(|e| e.into_inner());
        let stale: Vec<_> = cache
            .iter()
            .filter(|(key, entry_bounds)| {
                key.0 == current_root && (key.1 == surface_key || entry_bounds.intersects(bounds))
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            cache.pop(&key);
        }
        drop(cache);
        remove_files();
    })
}

/// Clears session-level and persisted confirmed-uncovered LiDAR records so explicit
/// recalculation retries LiDAR discovery.
pub fn clear_uncovered_surfaces() {
    UNCOVERED_SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    cache::clear_uncovered_surfaces();
}

#[cfg(test)]
pub(crate) fn clear_uncovered_surfaces_memory_only() {
    UNCOVERED_SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// Computes `node_revision` for cached coverage validation without decoding or hashing LiDAR
/// rasters when persisted manifests already record `ordering_digest` and `fingerprint`.
///
/// Falls back to cache-only preparation for legacy manifests, supplied rasters, or
/// crowded intersections approaching `MAX_CONTEXT_OVERLAYS` / `decoded_cache_limit()`.
pub fn cached_node_surface_revision(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
    settings: &crate::engine::propagation::PropagationSettings,
    cancel: &Arc<AtomicBool>,
) -> u64 {
    cached_node_surface_status(site, land_cover, settings, cancel).revision()
}

/// Classifies a node's cached measured-surface status for coverage preflight
/// without decoding persisted rasters.
pub fn cached_node_surface_status(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
    settings: &crate::engine::propagation::PropagationSettings,
    cancel: &Arc<AtomicBool>,
) -> CachedNodeSurfaceStatus {
    if cancel.load(Ordering::Relaxed) {
        return CachedNodeSurfaceStatus::NeedsPreparation;
    }
    if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice
        || !settings.itm_dsm.land_cover_blobs
        || !valid_extraction_settings(&settings.itm_dsm)
        || !geometry::valid_coordinate(site.lat, site.lon)
    {
        return CachedNodeSurfaceStatus::NoSurfaceNeeded;
    }
    crate::engine::lidar::sources::ensure_loaded_on_worker();
    ensure_surface_index_if(&|| !cancel.load(Ordering::Relaxed));
    if cancel.load(Ordering::Relaxed) {
        return CachedNodeSurfaceStatus::NeedsPreparation;
    }
    let _settings = crate::engine::propagation::enter_settings_snapshot(settings.clone());
    land_cover.load_cached_tile_for_point(site.lat, site.lon);
    let footprint_complete = land_cover
        .loaded_tile_for_point(site.lat, site.lon)
        .is_some_and(|tile| tile.get_pixel(site.lat, site.lon) != 0);
    let footprints = geometry::terminal_clutter_footprints_radial(
        land_cover,
        &[(site.lat, site.lon)],
        settings.itm_dsm.blob_max_range_m,
    );
    if cancel.load(Ordering::Relaxed) {
        return CachedNodeSurfaceStatus::NeedsPreparation;
    }
    if footprints.is_empty() {
        return if footprint_complete || !land_cover.can_fetch_tile_for_point(site.lat, site.lon) {
            CachedNodeSurfaceStatus::NoSurfaceNeeded
        } else {
            CachedNodeSurfaceStatus::NeedsPreparation
        };
    }
    let request = blob_request_for(site, footprints, &settings.itm_dsm);
    if request.validate().is_err() {
        return CachedNodeSurfaceStatus::NoSurfaceNeeded;
    }
    let revision = if !settings.itm_dsm.local_surfaces.is_empty() {
        prepared_node_revision(site, land_cover, settings, cancel)
    } else {
        cached_blob_surface_revision(site, land_cover, settings, &request, cancel)
    };
    if cancel.load(Ordering::Relaxed) {
        CachedNodeSurfaceStatus::NeedsPreparation
    } else if revision != 0 {
        CachedNodeSurfaceStatus::Measured(revision)
    } else if is_confirmed_uncovered(&request) {
        CachedNodeSurfaceStatus::ConfirmedUncovered
    } else {
        CachedNodeSurfaceStatus::NeedsPreparation
    }
}

fn cached_blob_surface_revision(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
    settings: &crate::engine::propagation::PropagationSettings,
    request: &PairRequest,
    cancel: &Arc<AtomicBool>,
) -> u64 {
    let current = || !cancel.load(Ordering::Relaxed);
    let fallback = || prepared_node_revision(site, land_cover, settings, cancel);
    let exact_key = surface_key_for(request);
    let frame = geometry::LocalFrame::for_pair(request);
    let rings = geometry::surface_rings(request, &frame);
    let Some(bounds) = bounds_for_rings(&rings, &frame) else {
        return 0;
    };
    let requested_rings: Vec<_> = rings
        .iter()
        .map(|ring| ring_to_wgs84(ring, &frame))
        .collect();

    let memory_entries: Vec<(String, Arc<PreparedOverlay>)> = {
        let cache = SURFACES.lock().unwrap_or_else(|error| error.into_inner());
        cache
            .entries
            .iter()
            .take_while(|_| current())
            .filter(|(key, entry)| {
                *key == &exact_key
                    || (entry.surface.bounds.intersects(bounds)
                        && entry.surface.dsm_source == Some(request.dsm_source)
                        && entry.surface.catalog_source_id == request.catalog_source_id
                        && entry.surface.catalog_revision == request.catalog_revision
                        && (entry.surface.resolution_m - request.dsm_resolution_m).abs() < 1e-6)
            })
            .map(|(key, entry)| (key.clone(), entry.surface.clone()))
            .collect()
    };

    let descriptors: Vec<SurfaceDescriptor> = {
        let index = INDEX.lock().unwrap_or_else(|error| error.into_inner());
        index
            .entries
            .iter()
            .take_while(|_| current())
            .filter(|entry| {
                entry.key == exact_key
                    || (entry.bounds.intersects(bounds)
                        && entry.dsm_source == Some(request.dsm_source)
                        && entry.catalog_source_id == request.catalog_source_id
                        && entry.catalog_revision == request.catalog_revision
                        && (entry.resolution_m - request.dsm_resolution_m).abs() < 1e-6)
            })
            .cloned()
            .collect()
    };

    if !current() {
        return 0;
    }
    if descriptors.len() > MAX_CONTEXT_OVERLAYS
        || descriptors
            .iter()
            .map(|descriptor| descriptor.disk_bytes)
            .sum::<u64>()
            > decoded_cache_limit() / 6
    {
        return fallback();
    }

    let mut memory_by_key: HashMap<String, CachedSurfaceMeta> = HashMap::new();
    for (key, surface) in &memory_entries {
        if !current() {
            return 0;
        }
        let Some(meta) = CachedSurfaceMeta::from_overlay(key.clone(), surface) else {
            return fallback();
        };
        memory_by_key.insert(key.clone(), meta);
    }

    let mut descriptor_by_key: HashMap<String, CachedSurfaceMeta> = HashMap::new();
    for descriptor in &descriptors {
        if !current() {
            return 0;
        }
        if let Some(meta) = CachedSurfaceMeta::from_descriptor(descriptor, &current) {
            descriptor_by_key.insert(descriptor.key.clone(), meta);
        } else if !memory_by_key.contains_key(&descriptor.key) {
            // Legacy manifest or supplied surface without persisted digest/fingerprint.
            return fallback();
        }
    }

    if !current() {
        return 0;
    }
    let has_exact_indexed_or_memory =
        memory_by_key.contains_key(&exact_key) || descriptor_by_key.contains_key(&exact_key);
    if !has_exact_indexed_or_memory
        && cache::Store::Surfaces
            .path()
            .is_some_and(|root| root.join(&exact_key).join("surface.json").is_file())
    {
        return fallback();
    }

    let covering_meta =
        if !memory_by_key.contains_key(&exact_key) && !descriptor_by_key.contains_key(&exact_key) {
            let mut covering: Vec<&SurfaceDescriptor> = descriptors
                .iter()
                .take_while(|_| current())
                .filter(|entry| {
                    entry.key != exact_key
                        && descriptor_covers(entry, request, &requested_rings, bounds)
                })
                .collect();
            covering.sort_by(|left, right| {
                geo_bounds_area(left.bounds)
                    .total_cmp(&geo_bounds_area(right.bounds))
                    .then_with(|| left.key.cmp(&right.key))
            });
            covering.first().and_then(|entry| {
                memory_by_key
                    .get(&entry.key)
                    .or_else(|| descriptor_by_key.get(&entry.key))
                    .cloned()
            })
        } else {
            None
        };

    let found_meta = memory_by_key
        .get(&exact_key)
        .or_else(|| descriptor_by_key.get(&exact_key))
        .cloned()
        .or(covering_meta);

    let mut merged: Vec<CachedSurfaceMeta> = Vec::new();
    for meta in memory_by_key.values().chain(
        descriptor_by_key
            .values()
            .filter(|meta| !memory_by_key.contains_key(&meta.key)),
    ) {
        if !current() {
            return 0;
        }
        if found_meta
            .as_ref()
            .is_some_and(|found| found.same_area(meta))
        {
            continue;
        }
        merged.push(meta.clone());
    }
    if let Some(found) = found_meta {
        merged.push(found);
    }

    merged.sort_by(CachedSurfaceMeta::cmp_overlay_order);
    let mut deduplicated: Vec<CachedSurfaceMeta> = Vec::with_capacity(merged.len());
    for meta in merged {
        let duplicate = deduplicated.last().is_some_and(|prev| {
            prev.key == meta.key || (prev.arc_ptr.is_some() && prev.arc_ptr == meta.arc_ptr)
        });
        if !duplicate {
            deduplicated.push(meta);
        }
    }

    deduplicated
        .iter()
        .filter(|meta| meta.bounds.intersects(bounds))
        .fold(0_u64, |revision, meta| {
            revision.rotate_left(7) ^ meta.fingerprint
        })
}

#[test]
fn cached_node_surface_stops_inside_descriptor_inventory() {
    use super::test_fixtures::{TestSurfaceResidencyRestore, native_profile_fixture};
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let _residency = TestSurfaceResidencyRestore::isolate();
    let fixture = native_profile_fixture();
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(!prepared.overlays().is_empty());
    let key = surface_key_for(&fixture.plan.requests[0]);
    let descriptor = INDEX
        .lock()
        .unwrap()
        .entries
        .iter()
        .find(|entry| entry.key == key)
        .unwrap()
        .clone();
    assert!(CachedSurfaceMeta::from_descriptor(&descriptor, &|| true).is_some());
    let polls = std::cell::Cell::new(0);
    let stopped = CachedSurfaceMeta::from_descriptor(&descriptor, &|| {
        polls.set(polls.get() + 1);
        polls.get() < 2
    });
    assert!(stopped.is_none());
    assert_eq!(polls.get(), 2);
}
