//! Surface lookup, acquisition, and staged builds.

use super::context::ResultSourceReport;
use super::coverage_geometry::{
    bounds_for_rings, coverage_contains, multipart_coverage, ring_to_wgs84,
};
use super::overlay::{
    FrozenLocalSurface, PreparedOverlay, ReusePolicy, SurfaceProduct, local_overlay, overlay_order,
};
use super::publication::{
    NEXT_TEMP_ID, PlaneGeneration, SURFACE_FORMAT, SurfaceManifest, TemporaryDirectory,
    WrittenSurfacePlanes, load_surface, load_surface_cancellable, publish_surface,
    publish_surface_with_recovery, surface_attribution, write_surface_manifest,
};
use super::requests::{
    Site, SurfaceRequestKind, blob_request, blob_request_for, expanded_for_miss, link_request,
    surface_key_for, valid_extraction_settings,
};
use super::surface_cache::{
    BUILDS, DISK_HITS, FAILURES, SURFACES, covering_surface, covering_surface_cancellable,
    index_surface, index_surface_if, set_last_event,
};
use super::{build_coordinator, memory, remote, support};
use crate::engine::lidar::report::{AcquisitionReport, PreparationReport};
use crate::engine::lidar::{
    PairRequest, SurfaceError, SurfaceErrorCode, cache, geometry, surface as surface_extract,
};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

// Same-key work has one owner. Shared byte reservations separately bound
// independent native readers, encoding and staged reloads.
static PREPARE_GATES: LazyLock<build_coordinator::BuildCoordinator> =
    LazyLock::new(build_coordinator::BuildCoordinator::default);

/// Prepares the bounded four-connected land-cover component containing a node.
/// Returns `None` when the option is disabled or public LiDAR is unavailable;
/// callers then retain their categorical clutter profile unchanged.
pub fn prepare_node_blob(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
) -> Option<Arc<PreparedOverlay>> {
    // Polygonization is memory-only, but `blob_request` makes sure the
    // containing NLCD tile is decoded before asking for the component.
    prepare(&blob_request(site, land_cover)?)
}

/// Prepares a narrow DSM/DTM strip for one link. The caller must invoke this
/// only after the existing FSPL reachability gate accepts the unordered pair.
pub fn prepare_link(a: &Site, b: &Site) -> Option<Arc<PreparedOverlay>> {
    prepare(&link_request(a, b)?)
}

/// Worker-only disk reuse; a cache miss never resolves a public catalog.
pub fn restore_cached_link(a: &Site, b: &Site) -> Option<Arc<PreparedOverlay>> {
    lookup_with_settings(
        &link_request(a, b)?,
        &crate::engine::propagation::settings(),
        ReusePolicy::Partial,
        &Arc::new(AtomicBool::new(false)),
    )
}

/// Worker-only disk reuse for the selected bounded clutter component.
pub fn restore_cached_node_blob(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
) -> Option<Arc<PreparedOverlay>> {
    if !geometry::valid_coordinate(site.lat, site.lon) {
        return None;
    }
    let settings = crate::engine::propagation::settings();
    if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice
        || !settings.itm_dsm.land_cover_blobs
        || !valid_extraction_settings(&settings.itm_dsm)
    {
        return None;
    }
    land_cover.load_cached_tile_for_point(site.lat, site.lon);
    let footprints = geometry::terminal_clutter_footprints_radial(
        land_cover,
        &[(site.lat, site.lon)],
        settings.itm_dsm.blob_max_range_m,
    );
    if footprints.is_empty() {
        return None;
    }
    lookup_with_settings(
        &blob_request_for(site, footprints, &settings.itm_dsm),
        &settings,
        ReusePolicy::Partial,
        &Arc::new(AtomicBool::new(false)),
    )
}

/// Memory-only compatibility lookup for a whole corridor, including configured
/// supplied rasters and already-decoded native fallback. It performs no disk I/O,
/// catalog resolution, or acquisition. Workers that need disk restoration use
/// [`restore_cached_link`]; calculation consumers retain a [`SurfaceContext`](super::SurfaceContext)
/// so narrowed corridors, supplied handles, and settings stay frozen.
pub fn cached_link(a: &Site, b: &Site) -> Option<Arc<PreparedOverlay>> {
    lookup(&link_request(a, b)?)
}

/// Memory-only lookup for a node's clutter component. Like [`cached_link`], it never downloads,
/// and returns `None` when blobs are off or the land-cover footprint is not already loaded.
pub fn cached_node_blob(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
) -> Option<Arc<PreparedOverlay>> {
    if !geometry::valid_coordinate(site.lat, site.lon) {
        return None;
    }
    let settings = crate::engine::propagation::settings();
    if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice
        || !settings.itm_dsm.land_cover_blobs
        || !valid_extraction_settings(&settings.itm_dsm)
    {
        return None;
    }
    // Deliberately without `fetch_tile_for_point`: a lookup must not download.
    let footprints = geometry::terminal_clutter_footprints_radial(
        land_cover,
        &[(site.lat, site.lon)],
        settings.itm_dsm.blob_max_range_m,
    );
    if footprints.is_empty() {
        return None;
    }
    lookup(&blob_request_for(site, footprints, &settings.itm_dsm))
}
/// Memory-only lookup: supplied rasters with any already-decoded native surface as fallback.
fn lookup(request: &PairRequest) -> Option<Arc<PreparedOverlay>> {
    let settings = crate::engine::propagation::settings();
    let public = lookup_public_memory(request);
    if let Some(mut local) = local_overlay(request, &settings) {
        local.public_fallback = public;
        Some(Arc::new(local.with_fingerprint()))
    } else {
        public
    }
}

/// No disk access or payload hashing on UI compatibility paths.
pub(super) fn lookup_public_memory(request: &PairRequest) -> Option<Arc<PreparedOverlay>> {
    request.validate().ok()?;
    let key = surface_key_for(request);
    if let Some(surface) = SURFACES.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Some(surface);
    }
    let frame = geometry::LocalFrame::for_pair(request);
    let rings = geometry::surface_rings(request, &frame);
    let requested_rings: Vec<_> = rings
        .iter()
        .map(|ring| ring_to_wgs84(ring, &frame))
        .collect();
    let bounds = bounds_for_rings(&rings, &frame)?;
    let candidates = SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .intersecting(bounds);
    candidates
        .into_iter()
        .filter(|surface| {
            surface.dsm_source == Some(request.dsm_source)
                && surface.catalog_source_id == request.catalog_source_id
                && surface.catalog_revision == request.catalog_revision
                && (surface.resolution_m - request.dsm_resolution_m).abs() < 1e-6
                && surface.bounds.contains(bounds)
                && coverage_contains(
                    &surface.coverage_ring,
                    &surface.coverage_rings,
                    &requested_rings,
                )
        })
        .min_by(|a, b| overlay_order(a, b))
}

/// Like [`lookup`] but may read the surface from disk (worker threads only) and hashes the
/// wrapper's ordering digest. Never builds or downloads.
pub(super) fn lookup_with_settings(
    request: &PairRequest,
    settings: &crate::engine::propagation::PropagationSettings,
    policy: ReusePolicy,
    cancel: &Arc<AtomicBool>,
) -> Option<Arc<PreparedOverlay>> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    request.validate().ok()?;
    if let Some(mut local) = local_overlay(request, settings) {
        local.public_fallback =
            lookup_with_policy_cancellable(request, ReusePolicy::Partial, cancel);
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let surface = Arc::new(local.with_ordering_digest_if(&|| !cancel.load(Ordering::Relaxed))?);
        memory::track_overlay(&surface);
        Some(surface)
    } else {
        lookup_with_policy_cancellable(request, policy, cancel)
    }
}

/// Blocking prepare with the global settings and no cancellation; may download and build.
/// Worker threads only.
fn prepare(request: &PairRequest) -> Option<Arc<PreparedOverlay>> {
    prepare_cancellable(
        request,
        &crate::engine::propagation::settings(),
        &Arc::new(AtomicBool::new(false)),
        crate::engine::download_tracker::current_download_generation(),
    )
}

/// A surface error plus, when some data was read before it failed, the partial source report.
#[derive(Clone, Debug)]
pub(super) struct PreparationFailure {
    pub(super) error: SurfaceError,
    pub(super) source: Option<ResultSourceReport>,
}
impl From<SurfaceError> for PreparationFailure {
    fn from(error: SurfaceError) -> Self {
        Self {
            error,
            source: None,
        }
    }
}
impl std::ops::Deref for PreparationFailure {
    type Target = SurfaceError;
    fn deref(&self) -> &SurfaceError {
        &self.error
    }
}
impl std::fmt::Display for PreparationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

fn prepare_cancellable(
    request: &PairRequest,
    settings: &crate::engine::propagation::PropagationSettings,
    cancel: &Arc<AtomicBool>,
    generation: u64,
) -> Option<Arc<PreparedOverlay>> {
    prepare_cancellable_result(request, settings, cancel, generation).ok()
}

/// Returns a surface for the request from memory, a covering cached surface, disk, or a fresh
/// build, in that order. Same-key callers queue on `PREPARE_GATES`, so after waiting the memory
/// and covering lookups are repeated before building. Builds block for downloads and decoding:
/// worker threads only. Canceled (flag, task, or download generation) maps to a canceled error.
pub(super) fn prepare_cancellable_result(
    request: &PairRequest,
    settings: &crate::engine::propagation::PropagationSettings,
    cancel: &Arc<AtomicBool>,
    generation: u64,
) -> Result<Arc<PreparedOverlay>, PreparationFailure> {
    request.validate()?;
    let policy = ReusePolicy::online();
    if cancel.load(Ordering::Relaxed)
        || !crate::engine::download_tracker::current_task_active()
        || !crate::engine::download_tracker::is_cancel_generation_current(generation)
    {
        return Err(SurfaceError::canceled().into());
    }
    if let Some(mut local) = local_overlay(request, settings) {
        local.public_fallback = lookup_public(request);
        let surface = Arc::new(local.with_ordering_digest());
        memory::track_overlay(&surface);
        return Ok(surface);
    }
    // Acquisition IDs are intentionally absent here: this is the stable query
    // identity used to locate a manifest which records the resolved IDs.
    let key = surface_key_for(request);
    if let Some(surface) = SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .filter(|surface| policy.accepts(surface))
    {
        return Ok(surface);
    }
    if let Some(surface) = covering_surface(request, policy) {
        return Ok(surface);
    }
    let _preparation = PREPARE_GATES
        .acquire(&key, &|| {
            cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
                || !crate::engine::download_tracker::is_cancel_generation_current(generation)
        })
        .ok_or_else(SurfaceError::canceled)?;
    if let Some(surface) = SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .filter(|surface| policy.accepts(surface))
    {
        return Ok(surface);
    }
    if let Some(surface) = covering_surface(request, policy) {
        return Ok(surface);
    }

    let result = load_or_build(request, &key, cancel, generation);
    match result {
        Ok(surface) => {
            if cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
                || !crate::engine::download_tracker::is_cancel_generation_current(generation)
            {
                return Err(SurfaceError::canceled().into());
            }
            let surface = Arc::new(surface);
            SURFACES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, surface.clone());
            Ok(surface)
        }
        Err(error) => {
            eprintln!("[ITM/LiDAR] {}: {error}", request.label);
            set_last_event(format!(
                "LiDAR preparation failed for {}: {error}",
                request.label
            ));
            // Offline mode and explicit cancellation are user choices, not a
            // bad surface.  Memoizing either one made an immediate retry after
            // Resume/Go Online silently retain categorical clutter for a full
            // minute.
            if !crate::engine::lidar::net::is_refusal(error.code) {
                FAILURES.fetch_add(1, Ordering::Relaxed);
            }
            Err(error)
        }
    }
}

/// Native-surface lookup that accepts partial surfaces; reads disk but never builds.
pub(super) fn lookup_public(request: &PairRequest) -> Option<Arc<PreparedOverlay>> {
    lookup_with_policy(request, ReusePolicy::Partial)
}

pub(super) fn lookup_with_policy(
    request: &PairRequest,
    policy: ReusePolicy,
) -> Option<Arc<PreparedOverlay>> {
    lookup_with_policy_cancellable(request, policy, &Arc::new(AtomicBool::new(false)))
}

fn lookup_with_policy_cancellable(
    request: &PairRequest,
    policy: ReusePolicy,
    cancel: &Arc<AtomicBool>,
) -> Option<Arc<PreparedOverlay>> {
    request.validate().ok()?;
    let key = surface_key_for(request);
    if crate::offline_verification::inspecting() {
        let directory = cache::Store::Surfaces.path()?.join(&key);
        return load_surface_cancellable(&directory, cancel)
            .filter(|surface| policy.accepts(surface))
            .map(Arc::new)
            .or_else(|| covering_surface_cancellable(request, policy, cancel));
    }
    if let Some(surface) = SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .filter(|surface| policy.accepts(surface))
    {
        return Some(surface);
    }
    if let Some(surface) = covering_surface_cancellable(request, policy, cancel) {
        return Some(surface);
    }
    let directory = cache::Store::Surfaces.path()?.join(&key);
    let surface = Arc::new(load_surface_cancellable(&directory, cancel)?);
    if !policy.accepts(&surface) {
        return None;
    }
    index_surface_if(&key, &directory, &surface, &|| {
        !cancel.load(Ordering::Relaxed)
    })?;
    DISK_HITS.fetch_add(1, Ordering::Relaxed);
    set_last_event(format!("Reused cached LiDAR surface for {}", request.label));
    SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, surface.clone());
    Some(surface)
}

/// Builds (or reuses) the surface for a request whose catalog selection was already frozen in
/// `build`. A memory-cached surface is reused only if it was made from that same selection, so a
/// context never silently mixes in a surface built from different acquisitions.
pub(super) fn prepare_planned_result(
    request: &PairRequest,
    build: &crate::engine::lidar::plan::RequestPlan,
    cancel: &Arc<AtomicBool>,
    generation: u64,
) -> Result<Arc<PreparedOverlay>, PreparationFailure> {
    request.validate()?;
    build.request.validate()?;
    let key = surface_key_for(request);
    let _preparation = PREPARE_GATES
        .acquire(&key, &|| {
            cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
                || !crate::engine::download_tracker::is_cancel_generation_current(generation)
        })
        .ok_or_else(SurfaceError::canceled)?;
    let cached = {
        SURFACES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .filter(|surface| {
                ReusePolicy::online().accepts(surface) && matches_selected_plan(surface, build)
            })
    };
    if let Some(surface) = cached {
        remember_plan_class(build, &surface, generation);
        return Ok(surface);
    }
    let execution = surface_extract::runtime::execution::for_current_plan(build, generation);
    let surface = Arc::new(
        execution.run(|| load_or_build_planned(request, &key, cancel, generation, Some(build)))?,
    );
    if cancel.load(Ordering::Relaxed)
        || !crate::engine::download_tracker::current_task_active()
        || !crate::engine::download_tracker::is_cancel_generation_current(generation)
    {
        return Err(SurfaceError::canceled().into());
    }
    remember_plan_class(build, &surface, generation);
    SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, surface.clone());
    Ok(surface)
}

/// Records a fully decoded single-acquisition build with the runtime execution planner, so
/// later estimates and backend choices for similar plans are calibrated. Incomplete or
/// multi-acquisition surfaces teach it nothing.
fn remember_plan_class(
    plan: &crate::engine::lidar::plan::RequestPlan,
    surface: &PreparedOverlay,
    generation: u64,
) {
    if plan.remote.is_none()
        && surface.catalog_complete
        && surface.preparation_report.complete()
        && matches_selected_plan(surface, plan)
        && let [acquisition] = surface.preparation_report.acquisitions.as_slice()
        && let [planned] = plan.coverage.acquisitions.as_slice()
        && acquisition.acquisition_id == planned.id
        && acquisition.nodes.decoded_nodes == acquisition.nodes.selected_nodes
    {
        surface_extract::runtime::execution::remember_complete(
            plan,
            generation,
            acquisition.nodes.accepted_points,
        );
    }
}

pub(super) fn load_or_build(
    request: &PairRequest,
    key: &str,
    cancel: &Arc<AtomicBool>,
    generation: u64,
) -> Result<PreparedOverlay, PreparationFailure> {
    load_or_build_planned(request, key, cancel, generation, None)
}

/// True when `surface` was built from exactly the plan's acquisitions, frame, footprint and
/// resolution, i.e. it is interchangeable with a fresh build of that plan.
fn matches_selected_plan(
    surface: &PreparedOverlay,
    plan: &crate::engine::lidar::plan::RequestPlan,
) -> bool {
    surface.remote_selection == plan.remote_selection_identity()
        && surface.source_details == plan.source_details()
        && surface.acquisition_ids == plan.coverage.ids()
        && surface.frame == plan.geometry.frame
        && plan
            .geometry
            .rings
            .first()
            .is_some_and(|ring| surface.coverage_ring == ring_to_wgs84(ring, &plan.geometry.frame))
        // Legacy exact products bind the full geometry through their frozen
        // source selection, but only recorded the first ring explicitly.
        && (surface.coverage_rings.is_empty()
            || surface.coverage_rings == multipart_coverage(&plan.geometry.rings, &plan.geometry.frame))
        && surface.resolution_m == plan.request.dsm_resolution_m
}

/// Wraps [`load_or_build_planned_inner`] in a build reservation and records the job's timing
/// and outcome for the ETA model. Cancellation is not counted as a failure.
pub(super) fn load_or_build_planned(
    request: &PairRequest,
    key: &str,
    cancel: &Arc<AtomicBool>,
    generation: u64,
    selected: Option<&crate::engine::lidar::plan::RequestPlan>,
) -> Result<PreparedOverlay, PreparationFailure> {
    surface_extract::runtime::reset_compiled();
    let started = std::time::Instant::now();
    let result = surface_extract::runtime::with_build_reservation(cancel, || {
        load_or_build_planned_inner(request, key, cancel, generation, selected)
    });
    surface_extract::runtime::observe_job(
        started,
        result.is_ok(),
        result
            .as_ref()
            .is_err_and(|failure: &PreparationFailure| failure.code == SurfaceErrorCode::Canceled),
    );
    result
}

/// Reuses the on-disk surface when it is acceptable (and matches `selected`, if given),
/// otherwise extracts DSM/DTM planes from each acquisition into a temporary directory and
/// publishes it atomically. Checks cancellation between every acquisition and tile. An
/// acquisition that fails non-fatally is recorded in the report and skipped, leaving a partial
/// surface. Blocks on I/O and CPU/GPU work: worker threads only.
fn load_or_build_planned_inner(
    request: &PairRequest,
    key: &str,
    cancel: &Arc<AtomicBool>,
    generation: u64,
    selected: Option<&crate::engine::lidar::plan::RequestPlan>,
) -> Result<PreparedOverlay, PreparationFailure> {
    load_or_build_planned_once(request, key, cancel, generation, selected, true)
}

pub(super) fn load_or_build_planned_once(
    request: &PairRequest,
    key: &str,
    cancel: &Arc<AtomicBool>,
    generation: u64,
    selected: Option<&crate::engine::lidar::plan::RequestPlan>,
    allow_fallback: bool,
) -> Result<PreparedOverlay, PreparationFailure> {
    request.validate()?;
    let check_cancel = || {
        if cancel.load(Ordering::Relaxed)
            || !crate::engine::download_tracker::current_task_active()
            || !crate::engine::download_tracker::is_cancel_generation_current(generation)
        {
            Err(SurfaceError::canceled())
        } else {
            Ok(())
        }
    };
    check_cancel()?;
    let root = cache::Store::Surfaces.path().ok_or_else(|| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            "the LiDAR surface cache is not configured",
        )
    })?;
    let directory = root.join(key);
    if let Some(surface) = load_surface(&directory).filter(|surface| {
        ReusePolicy::online().accepts(surface)
            && selected.is_none_or(|plan| matches_selected_plan(surface, plan))
    }) {
        DISK_HITS.fetch_add(1, Ordering::Relaxed);
        index_surface(key, &directory, &surface);
        set_last_event(format!("Reused cached LiDAR surface for {}", request.label));
        return Ok(surface);
    }

    let resolved;
    let selected = if let Some(selected) = selected {
        selected
    } else {
        resolved =
            crate::engine::lidar::plan::RequestPlan::resolve(&expanded_for_miss(request), cancel)?;
        &resolved
    };
    check_cancel()?;
    surface_extract::memory::admit_bytes(selected.working_peak()?)?;
    surface_extract::runtime::mark_compiled();
    let build = &selected.request;
    let coverage = &selected.coverage;
    let frame = selected.geometry.frame;
    let rings = &selected.geometry.rings;
    let crops = &selected.geometry.crops;
    let bounds = bounds_for_rings(rings, &frame)
        .ok_or_else(|| geometry::invalid_geometry("empty LiDAR crop"))?;
    let (request_kind, attribution) = surface_attribution(build, rings, &frame);
    let _kind_trigger = crate::engine::download_tracker::set_download_trigger(match request_kind {
        SurfaceRequestKind::Link => {
            crate::engine::download_tracker::DownloadTrigger::LidarLinkCorridor
        }
        SurfaceRequestKind::Blob => {
            crate::engine::download_tracker::DownloadTrigger::LidarProximityBlob
        }
    });
    let temporary = root.join(format!(
        ".{key}.tmp-{}-{}",
        std::process::id(),
        NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&temporary).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            format!("could not create the ITM surface workspace: {error}"),
        )
    })?;
    let cleanup = TemporaryDirectory(temporary.clone());
    let prefix = format!(
        "g{}-{}",
        std::process::id(),
        NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
    );
    let mut planes = WrittenSurfacePlanes::default();
    let mut preparation_report = PreparationReport::default();
    let mut accepted_points = 0u64;
    let mut supplied_surfaces = Vec::new();
    let mut supplied_manifests = Vec::new();
    let mut source_order = Vec::new();
    let mut compile_config = surface_extract::runtime::current_config();
    if compile_config.backend == surface_extract::runtime::SurfaceBackend::Auto
        && (!coverage.catalog_complete || coverage.acquisitions.len() != 1 || crops.len() != 1)
    {
        compile_config.backend = surface_extract::runtime::SurfaceBackend::Cpu;
    }
    let mut executed_acquisitions = 0;
    for (index, acquisition) in coverage.acquisitions.iter().enumerate() {
        check_cancel()?;
        if !allow_fallback
            && index > 0
            && coverage.acquisitions[index - 1]
                .id
                .split_once("::")
                .map(|id| id.0)
                != acquisition.id.split_once("::").map(|id| id.0)
            && (accepted_points != 0 || !supplied_surfaces.is_empty())
            && (StagedCoverage {
                directory: &temporary,
                planes: &planes,
                supplied: &supplied_surfaces,
                order: &source_order,
                selected,
                generation,
            })
            .covers_request(cancel)?
        {
            // Remaining frozen alternatives stay untouched once an earlier
            // provider's actual products cover every requested output cell.
            break;
        }
        executed_acquisitions = index + 1;
        // One decode pass yields both surfaces. Fetching the acquisition once
        // per surface would download and decompress every tile twice.
        let supplied_held_before = memory::local_surfaces_bytes(&supplied_surfaces);
        let extraction_available = surface_extract::memory::available()
            .saturating_sub(selected.working_metadata_bytes()?)
            .saturating_sub(supplied_held_before);
        let extraction = surface_extract::runtime::with_config(compile_config, || {
            surface_extract::memory::with_available(extraction_available, || {
                if let Ok(Some(plan)) = &selected.acquisitions[index] {
                    return surface_extract::build_surfaces_from_plan(plan, cancel, generation);
                }
                if let Some(remote) = selected.remote.as_ref().filter(|remote| {
                    remote
                        .assets
                        .iter()
                        .any(|asset| asset.acquisition_id == acquisition.id)
                }) {
                    let assets: Vec<_> = remote
                        .assets
                        .iter()
                        .filter(|asset| asset.acquisition_id == acquisition.id)
                        .cloned()
                        .collect();
                    let ctx = crate::engine::lidar::remote::ReadContext {
                        resolution_m: Some(build.dsm_resolution_m),
                        cancel: cancel.clone(),
                        generation,
                        bounds: crate::engine::lidar::remote::area_bounds(&selected.geometry),
                    };
                    let point_assets: Vec<_> = assets
                        .iter()
                        .filter(|asset| {
                            matches!(
                                asset.kind,
                                crate::engine::lidar::remote::AssetKind::Ept
                                    | crate::engine::lidar::remote::AssetKind::Copc
                                    | crate::engine::lidar::remote::AssetKind::Las
                                    | crate::engine::lidar::remote::AssetKind::CsvPair
                            )
                        })
                        .cloned()
                        .collect();
                    if let Err(error) = &selected.acquisitions[index] {
                        return Err(error.clone());
                    }
                    if !point_assets.is_empty() {
                        let plan = selected.remote_points[index].as_ref().ok_or_else(|| {
                            SurfaceError::new(
                                SurfaceErrorCode::SurfaceIncomplete,
                                "Remote point dependencies were not frozen during planning",
                            )
                        })?;
                        return surface_extract::remote_points::build_planned(
                            plan,
                            &selected.geometry,
                            build.dsm_resolution_m,
                            &ctx,
                        );
                    }
                    let supplied_count_before = supplied_surfaces.len();
                    let raster_plan = selected.remote_rasters[index].as_ref().ok_or_else(|| {
                        SurfaceError::new(
                            SurfaceErrorCode::SurfaceIncomplete,
                            "Numeric raster dependencies were not frozen during planning",
                        )
                    })?;
                    let mut asset_error = None;
                    for asset in &assets {
                        let additional_held = memory::local_surfaces_bytes(&supplied_surfaces)
                            .saturating_sub(supplied_held_before);
                        let available =
                            surface_extract::memory::available().saturating_sub(additional_held);
                        let supplied = surface_extract::memory::with_available(available, || {
                            remote::build_supplied_planned(
                                raster_plan,
                                asset,
                                &selected.geometry,
                                build.dsm_resolution_m,
                                &ctx,
                            )
                        });
                        let supplied = match supplied {
                            Ok(supplied) => supplied,
                            Err(error) if error.code == SurfaceErrorCode::NoAcquisitionCoverage => {
                                continue;
                            }
                            Err(error) if crate::engine::lidar::report::fatal(&error) => {
                                return Err(error);
                            }
                            Err(error) => {
                                asset_error.get_or_insert(error);
                                continue;
                            }
                        };
                        let start = supplied_surfaces.len();
                        supplied_surfaces.extend(supplied.surfaces);
                        source_order
                            .extend((start..supplied_surfaces.len()).map(SurfaceProduct::Supplied));
                        supplied_manifests.extend(supplied.manifests);
                    }
                    if let Some(error) = asset_error {
                        return Err(error);
                    }
                    if supplied_surfaces.len() == supplied_count_before {
                        return Err(SurfaceError::new(
                            SurfaceErrorCode::NoAcquisitionCoverage,
                            "Acquisition rasters contain no valid height samples in the requested area",
                        ));
                    }
                    return Ok(surface_extract::SurfaceBuild {
                        pairs: Vec::new(),
                        report: Default::default(),
                    });
                }
                match &selected.acquisitions[index] {
                    Ok(Some(plan)) => {
                        surface_extract::build_surfaces_from_plan(plan, cancel, generation)
                    }
                    Ok(None) => surface_extract::build_surfaces_from_laz(
                        Path::new(&acquisition.ept_url),
                        &frame,
                        None,
                        build.dsm_resolution_m,
                        rings,
                        crops,
                        cancel,
                    ),
                    Err(error) => Err(error.clone()),
                }
            })
        });
        check_cancel()?;
        let requested_bounds = crops.iter().fold(
            [
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
            ],
            |b, c| [b[0].min(c.0), b[1].max(c.1), b[2].min(c.2), b[3].max(c.3)],
        );
        let pairs = match extraction {
            Ok(extraction) => {
                if !extraction.report.failed_nodes.is_empty() {
                    if extraction.report.failed_nodes.iter().any(|node| {
                        node.cached_candidate
                            || node.error.code != SurfaceErrorCode::ProviderUnavailable
                    }) {
                        crate::engine::lidar::plan::automatic::record_failure(
                            build,
                            &acquisition.id,
                        );
                    }
                    set_last_event(format!(
                        "LiDAR source {} has failed tiles; trying available fallback sources",
                        crate::engine::lidar::plan::automatic::source_label(&acquisition.id)
                    ));
                }
                accepted_points = accepted_points.saturating_add(extraction.report.accepted_points);
                preparation_report.push(AcquisitionReport {
                    acquisition_id: acquisition.id.clone(),
                    nodes: extraction.report,
                    failure: None,
                    requested_bounds,
                })?;
                extraction.pairs
            }
            Err(error) if crate::engine::lidar::report::fatal(&error) => return Err(error.into()),
            Err(error) => {
                if !matches!(
                    error.code,
                    SurfaceErrorCode::NoAcquisitionCoverage | SurfaceErrorCode::ProviderUnavailable
                ) {
                    crate::engine::lidar::plan::automatic::record_failure(build, &acquisition.id);
                }
                set_last_event(format!(
                    "LiDAR source {}: {}; trying available fallback sources",
                    crate::engine::lidar::plan::automatic::source_label(&acquisition.id),
                    error.reason()
                ));
                preparation_report.push(AcquisitionReport {
                    acquisition_id: acquisition.id.clone(),
                    nodes: Default::default(),
                    failure: Some(error),
                    requested_bounds,
                })?;
                continue;
            }
        };

        // One pair of rasters per tile per acquisition. The two lists are read
        // back in lockstep, so both must be appended in the same order.
        //
        // The DSM and DTM the pipeline produced are not themselves stored: the
        // difference between them is the only thing anything ever read, and
        // keeping both to answer that cost eight bytes a pixel where one does.
        for (tile, pair) in pairs.iter().enumerate() {
            check_cancel()?;
            let plane_index = planes.obstruction_files.len();
            planes.write_pair(
                PlaneGeneration {
                    directory: &temporary,
                    prefix: &prefix,
                    acquisition: index,
                    tile,
                },
                pair,
                cancel,
            )?;
            source_order.push(SurfaceProduct::Native(plane_index));
        }
    }

    let effective_prefix;
    let selected = if executed_acquisitions < coverage.acquisitions.len() {
        effective_prefix = crate::engine::lidar::plan::automatic::executed_prefix(
            selected,
            executed_acquisitions,
        )?;
        &effective_prefix
    } else {
        selected
    };
    let build = &selected.request;
    let coverage = &selected.coverage;
    let source_details = selected.source_details();
    let mut fallback_discovery_incomplete = false;
    if allow_fallback
        && request.catalog_source_id.as_deref()
            == Some(crate::engine::lidar::sources::AUTOMATIC_SOURCE_ID)
        && (!preparation_report.complete()
            || !coverage.catalog_complete
            || coverage.covered_fraction < 1.0
            || !(StagedCoverage {
                directory: &temporary,
                planes: &planes,
                supplied: &supplied_surfaces,
                order: &source_order,
                selected,
                generation,
            })
            .covers_request(cancel)?
            || (accepted_points == 0 && supplied_surfaces.is_empty()))
    {
        let available = surface_extract::memory::available()
            .saturating_sub(memory::local_surfaces_bytes(&supplied_surfaces))
            .saturating_sub(selected.working_metadata_bytes()?);
        let fallback = surface_extract::memory::with_available(available, || {
            crate::engine::lidar::plan::automatic::fallback(selected, cancel)
        });
        match fallback {
            Ok(fallback) => {
                // Preserve original frozen inputs, release staged products,
                // then compile the extended selection exactly once. All added
                // transfers use the existing generation and normal progress.
                drop(planes);
                drop(supplied_surfaces);
                drop(supplied_manifests);
                drop(source_order);
                drop(preparation_report);
                drop(cleanup);
                return load_or_build_planned_once(
                    request,
                    key,
                    cancel,
                    generation,
                    Some(&fallback),
                    false,
                );
            }
            Err(error) if crate::engine::lidar::report::fatal(&error) => return Err(error.into()),
            Err(error) => {
                fallback_discovery_incomplete =
                    error.code != SurfaceErrorCode::NoAcquisitionCoverage;
            }
        }
    }

    if accepted_points == 0 && supplied_surfaces.is_empty() {
        let error = preparation_report.acquisitions.iter().find_map(|a| {
            a.failure.clone().or_else(|| {
                a.nodes.failed_nodes.first().map(|node| {
                    SurfaceError::new(
                        node.error.code,
                        format!("node {}: {}", node.key, node.error.detail),
                    )
                })
            })
        });
        return Err(PreparationFailure {
            error: error.unwrap_or_else(|| {
                SurfaceError::new(
                    SurfaceErrorCode::NoAcquisitionCoverage,
                    "successfully decoded sources contain no accepted points in the requested area",
                )
            }),
            source: Some(ResultSourceReport {
                origin_lat: frame.origin_lat,
                origin_lon: frame.origin_lon,
                bearing_rad: frame.bearing_rad,
                catalog_complete: coverage.catalog_complete,
                catalog_footprint_fraction: Some(coverage.covered_fraction),
                preparation: preparation_report,
                omitted_failures: 0,
            }),
        });
    }
    if request.catalog_source_id.as_deref()
        != Some(crate::engine::lidar::sources::AUTOMATIC_SOURCE_ID)
    {
        source_order.clear();
    }
    let mut manifest = SurfaceManifest {
        format: SURFACE_FORMAT,
        origin_lat: frame.origin_lat,
        origin_lon: frame.origin_lon,
        bearing_rad: frame.bearing_rad,
        resolution_m: build.dsm_resolution_m,
        product_identity: [0; 32],
        source_details,
        acquisition_ids: coverage.ids(),
        lidar_coverage_fraction: Some(coverage.covered_fraction),
        catalog_complete: coverage.catalog_complete && !fallback_discovery_incomplete,
        preparation_report,
        obstruction_files: planes.obstruction_files,
        ground_files: planes.ground_files,
        density_files: planes.density_files,
        support_files: planes.support_files,
        support_summary: planes.support_summary,
        supplied_surfaces: supplied_manifests,
        source_order,
        remote_selection: selected.remote_selection_identity(),
        dsm_source: Some(request.dsm_source),
        catalog_source_id: request.catalog_source_id.clone(),
        catalog_revision: request.catalog_revision,
        coverage_ring: ring_to_wgs84(&rings[0], &frame),
        coverage_rings: multipart_coverage(rings, &frame),
        request_kind: Some(request_kind),
        attribution,
        bounds: Some(bounds),
        ordering_digest: None,
        fingerprint: None,
        payload_identity: None,
    };
    manifest.product_identity = manifest.selection_identity();
    write_surface_manifest(&temporary, &manifest)?;

    let temporary_automatic_fallback = !manifest.catalog_complete
        && request.catalog_source_id.as_deref()
            == Some(crate::engine::lidar::sources::AUTOMATIC_SOURCE_ID);
    let surface = if allow_fallback && !temporary_automatic_fallback {
        publish_surface(&temporary, &directory, cancel, &check_cancel)?
    } else {
        publish_surface_with_recovery(&temporary, &directory, cancel, &check_cancel, true)?
    };
    drop(cleanup);
    BUILDS.fetch_add(1, Ordering::Relaxed);
    let persisted = surface
        .disk_identity
        .as_ref()
        .is_some_and(|(path, _)| path == &directory);
    if persisted {
        index_surface(key, &directory, &surface);
    }
    set_last_event(format!(
        "Built {}LiDAR surface for {} from {} acquisition(s): {}",
        if persisted {
            "and cached "
        } else {
            "in-memory "
        },
        request.label,
        coverage.acquisitions.len(),
        hybrid_coverage_label(coverage.covered_fraction)
    ));
    Ok(surface)
}

/// Validates the union at output-cell centers inside requested rings only.
/// Masked pixels outside nonrectangular or multipart requests are irrelevant.
struct StagedCoverage<'a> {
    directory: &'a Path,
    planes: &'a WrittenSurfacePlanes,
    supplied: &'a Vec<FrozenLocalSurface>,
    order: &'a [SurfaceProduct],
    selected: &'a crate::engine::lidar::plan::RequestPlan,
    generation: u64,
}

impl StagedCoverage<'_> {
    fn covers_request(&self, cancel: &AtomicBool) -> crate::engine::lidar::SurfaceResult<bool> {
        use rayon::prelude::*;
        let task = crate::engine::download_tracker::current_task_cancellation();
        let active = || {
            if cancel.load(Ordering::Relaxed)
                || task
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed) != 1)
                || !crate::engine::download_tracker::is_cancel_generation_current(self.generation)
            {
                Err(SurfaceError::canceled())
            } else {
                Ok(())
            }
        };
        let mut remaining = surface_extract::memory::available()
            .saturating_sub(self.selected.working_metadata_bytes()?)
            .saturating_sub(memory::local_surfaces_bytes(self.supplied));
        let mut native = Vec::new();
        for (obstruction_file, support_file) in self
            .planes
            .obstruction_files
            .iter()
            .zip(&self.planes.support_files)
        {
            active()?;
            let obstruction = surface_extract::memory::with_available(remaining, || {
                geometry::read_obstruction_raster(
                    &self.directory.join(obstruction_file),
                    self.selected.request.dsm_resolution_m,
                )
            })?;
            remaining = remaining.saturating_sub(memory::capacity(&obstruction.levels));
            let support = surface_extract::memory::with_available(remaining, || {
                geometry::read_support_raster(&self.directory.join(support_file), &obstruction)
            })?;
            remaining = remaining.saturating_sub(memory::capacity(&support.cells));
            native.push((obstruction, support));
        }
        let policy = crate::engine::propagation::settings().itm_dsm.ground_policy;
        let geometry = &self.selected.geometry;
        let resolution = self.selected.request.dsm_resolution_m;
        let inside = |x: f64, y: f64| -> crate::engine::lidar::SurfaceResult<bool> {
            for ring in &geometry.rings {
                active()?;
                let Some(&last) = ring.last() else {
                    continue;
                };
                let mut previous = last;
                let mut inside = false;
                for (index, &current) in ring.iter().enumerate() {
                    if index.is_multiple_of(1024) {
                        active()?;
                    }
                    if (previous.1 > y) != (current.1 > y) {
                        let crossing = (current.0 - previous.0) * (y - previous.1)
                            / (current.1 - previous.1)
                            + previous.0;
                        if x < crossing {
                            inside = !inside;
                        }
                    }
                    previous = current;
                }
                if inside {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        let gap = AtomicBool::new(false);
        // Raster I/O is complete before entering the shared bounded CPU pool.
        // Independent rows share its configured worker budget with other jobs.
        surface_extract::runtime::cpu_stage(cancel, || {
            let _validation = surface_extract::compiler::span(
                surface_extract::compiler::BuildStage::ValidatePublish,
                0,
                1,
            );
            let checked = geometry
                .crops
                .par_iter()
                .map(|&(min_x, max_x, min_y, max_y)| {
                    let width = ((max_x - min_x) / resolution).ceil() as usize;
                    let height = ((max_y - min_y) / resolution).ceil() as usize;
                    (0..height)
                        .into_par_iter()
                        .map(|row| -> crate::engine::lidar::SurfaceResult<u64> {
                            active()?;
                            let mut checked = 0;
                            for col in 0..width {
                                if col.is_multiple_of(32) {
                                    active()?;
                                    if gap.load(Ordering::Relaxed) {
                                        return Ok(checked);
                                    }
                                }
                                let x = min_x + (col as f64 + 0.5) * resolution;
                                let y = max_y - (row as f64 + 0.5) * resolution;
                                if !inside(x, y)? {
                                    continue;
                                }
                                checked += 1;
                                let location = (!self.supplied.is_empty())
                                    .then(|| geometry.frame.inverse(x, y));
                                let covered = self.order.iter().any(|product| match *product {
                                    SurfaceProduct::Supplied(index) => {
                                        self.supplied.get(index).is_some_and(|surface| {
                                            location.is_some_and(|(lat, lon)| {
                                                surface.height.nearest(lat, lon).is_some()
                                            })
                                        })
                                    }
                                    SurfaceProduct::Native(index) => {
                                        native.get(index).is_some_and(|(obstruction, support)| {
                                            obstruction.cell_at(x, y).is_some_and(|(c, r)| {
                                                obstruction.get(c, r).is_some()
                                                    && support.get(c, r).is_some_and(|cell| {
                                                        support::rejection(
                                                            cell,
                                                            obstruction.resolution_m,
                                                            policy,
                                                        )
                                                        .is_none()
                                                    })
                                            })
                                        })
                                    }
                                });
                                if !covered {
                                    gap.store(true, Ordering::Relaxed);
                                    return Ok(checked);
                                }
                            }
                            Ok(checked)
                        })
                        .try_reduce(|| 0, |a, b| Ok(a + b))
                })
                .try_reduce(|| 0, |a, b| Ok(a + b))?;
            active()?;
            Ok(checked > 0 && !gap.load(Ordering::Relaxed))
        })
    }
}
/// Status-line wording for how much of a request fell inside LiDAR catalog footprints.
pub(super) fn hybrid_coverage_label(covered_fraction: f64) -> String {
    let lidar_percent = (covered_fraction.clamp(0.0, 1.0) * 100.0).round() as u8;
    if lidar_percent >= 100 {
        "catalog footprints cover approximately 100% of request probes".to_string()
    } else {
        format!(
            "catalog footprints cover approximately {lidar_percent}% of request probes; {}% outside catalog footprints",
            100 - lidar_percent
        )
    }
}
