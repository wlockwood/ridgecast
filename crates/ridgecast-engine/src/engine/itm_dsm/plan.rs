//! Frozen surface plans, worker admission, and preparation progress.

use super::context::SurfaceContext;
use super::node_cache::{
    clear_uncovered_for_surface_key, is_confirmed_uncovered, record_uncovered_surface,
};
use super::overlay::{PreparedOverlay, ReusePolicy, order_overlays, same_prepared_area};
use super::preparation::{PreparationFailure, lookup_with_settings, prepare_planned_result};
use super::requests::{
    Site, blob_request_for, expanded_for_miss, link_request_for, surface_key_for,
    valid_extraction_settings,
};
use super::surface_cache::{
    MAX_CONTEXT_OVERLAYS, SURFACES, cached_request_overlays_cancellable, decoded_cache_limit,
    set_last_event,
};
use super::{memory, prepare_eta};
use crate::engine::lidar::{
    PairRequest, SurfaceError, SurfaceErrorCode, cache, geometry, surface as surface_extract,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// A pair whose corridor will be prepared, and how much of it is worth
/// preparing.
#[derive(Clone, Debug)]
pub struct PlannedLink {
    pub a: Site,
    pub b: Site,
    /// Fractions along `a` → `b` whose ground could still obstruct the path,
    /// from [`obstructable_corridor_spans`](super::obstructable_corridor_spans). Empty means the path is clear of
    /// everything a surface could find and needs no point cloud at all.
    pub obstructable_spans: Vec<(f64, f64)>,
}

/// A plan together with the nodes each part of it belongs to.
pub struct NetworkPlan {
    pub tiles: crate::engine::lidar::plan::TilePlan,
    /// Nodes owning each request, aligned with `tiles.per_request`.
    pub owners: Vec<Vec<crate::graph::models::NodeId>>,
}

impl NetworkPlan {
    /// How far each node's own ground has arrived, given the tiles fetched so
    /// far. A node owning several requests is only as ready as its least
    /// complete one — a corridor still downloading is not "done" because the
    /// blob beside it finished.
    pub fn node_fractions(
        &self,
        arrived: &std::collections::HashSet<String>,
    ) -> HashMap<crate::graph::models::NodeId, f32> {
        let mut worst: HashMap<crate::graph::models::NodeId, f32> = HashMap::new();
        for (share, nodes) in self.tiles.per_request.iter().zip(&self.owners) {
            let ready = share.fraction_ready(arrived);
            for node in nodes {
                let entry = worst.entry(*node).or_insert(1.0);
                *entry = entry.min(ready);
            }
        }
        worst
    }
}

/// What a whole run will need from the providers, before any of it is fetched.
///
/// `nodes` are the sites whose blobs will be prepared; `links` are the pairs
/// that survived the caller's gates and will get corridors. Reading a plan is
/// cheap — catalogs and octree indexes only, both cached — and it is the only
/// way to answer "how much will this cost" before committing to it.
pub fn plan_network(
    nodes: &[Site],
    links: &[PlannedLink],
    land_cover: &crate::engine::landcover::LandCoverManager,
    cancel: &Arc<AtomicBool>,
) -> Option<NetworkPlan> {
    SurfacePlan::new(
        nodes,
        links,
        land_cover,
        &crate::engine::propagation::settings(),
        cancel,
    )
    .plan(cancel)
}

/// A frozen set of geometry-bound requests. IDs name progress only; positions,
/// orientation, spans, footprints, source and extraction settings own identity.
#[derive(Clone, Debug)]
pub struct SurfacePlan {
    pub(super) footprint_inputs_complete: bool,
    pub(super) incomplete_footprint_sites: Vec<(f64, f64)>,
    pub(super) settings: crate::engine::propagation::PropagationSettings,
    pub(super) requests: Vec<PairRequest>,
    pub(super) links: Vec<PlannedLink>,
    pub(super) owners: Vec<Vec<crate::graph::models::NodeId>>,
    pub(super) download_generation: u64,
    pub(super) resolved: Option<Vec<ResolvedSurfaceRequest>>,
    pub(super) input_error: Option<SurfaceError>,
}

#[derive(Clone, Debug)]
pub(super) struct ResolvedSurfaceRequest {
    pub(super) surface: Option<Arc<PreparedOverlay>>,
    pub(super) cached: Vec<Arc<PreparedOverlay>>,
    pub(super) resource_limited: bool,
    pub(super) build: Option<Result<Arc<crate::engine::lidar::plan::RequestPlan>, SurfaceError>>,
}

impl SurfacePlan {
    /// Keep this plan's captured geometry/settings/generation for one coverage
    /// node. Selecting by origin as well as kind avoids reused-ID crossovers.
    pub(crate) fn for_node(&self, site: &Site) -> Self {
        let mut plan = Self {
            settings: self.settings.clone(),
            footprint_inputs_complete: !self
                .incomplete_footprint_sites
                .contains(&(site.lat, site.lon)),
            incomplete_footprint_sites: self
                .incomplete_footprint_sites
                .iter()
                .copied()
                .filter(|&(lat, lon)| lat == site.lat && lon == site.lon)
                .collect(),
            requests: Vec::new(),
            links: Vec::new(),
            owners: Vec::new(),
            download_generation: self.download_generation,
            resolved: self.resolved.as_ref().map(|_| Vec::new()),
            input_error: self.input_error.clone(),
        };
        for (index, (request, owners)) in self.requests.iter().zip(&self.owners).enumerate() {
            if !request.clutter_footprints.is_empty()
                && ((request.a.lat == site.lat && request.a.lon == site.lon)
                    || (request.b.lat == site.lat && request.b.lon == site.lon))
            {
                plan.requests.push(request.clone());
                plan.owners.push(owners.clone());
                if let (Some(out), Some(resolved)) = (&mut plan.resolved, &self.resolved) {
                    out.push(resolved[index].clone());
                }
            }
        }
        plan
    }

    /// Callers may capture Cancel All before earlier terrain/planning work.
    pub fn with_download_generation(mut self, generation: u64) -> Self {
        self.download_generation = generation;
        self
    }
    pub fn new(
        nodes: &[Site],
        links: &[PlannedLink],
        land_cover: &crate::engine::landcover::LandCoverManager,
        settings: &crate::engine::propagation::PropagationSettings,
        cancel: &Arc<AtomicBool>,
    ) -> Self {
        Self::with_land_cover_policy(nodes, links, land_cover, settings, cancel, true)
    }

    /// Cache-only workers may decode local land cover but never acquire a tile
    /// merely to discover a footprint for a candidate or diagnostic.
    pub fn cached(
        nodes: &[Site],
        links: &[PlannedLink],
        land_cover: &crate::engine::landcover::LandCoverManager,
        settings: &crate::engine::propagation::PropagationSettings,
        cancel: &Arc<AtomicBool>,
    ) -> Self {
        Self::with_land_cover_policy(nodes, links, land_cover, settings, cancel, false)
    }

    /// Builds the request list: one blob per node (when enabled), then one corridor per link.
    /// Returns an empty plan for non-ITM models and a plan carrying `input_error` for invalid
    /// input. `footprint_inputs_complete` goes false when a node's land-cover tile is not loaded,
    /// so its blob may be missing rather than genuinely empty. Stops early on `cancel`.
    pub(super) fn with_land_cover_policy(
        nodes: &[Site],
        links: &[PlannedLink],
        land_cover: &crate::engine::landcover::LandCoverManager,
        settings: &crate::engine::propagation::PropagationSettings,
        cancel: &Arc<AtomicBool>,
        acquire_land_cover: bool,
    ) -> Self {
        let mut plan = Self {
            settings: settings.clone(),
            footprint_inputs_complete: true,
            incomplete_footprint_sites: Vec::new(),
            requests: Vec::new(),
            links: links.to_vec(),
            owners: Vec::new(),
            download_generation: crate::engine::download_tracker::current_download_generation(),
            resolved: None,
            input_error: None,
        };
        if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice {
            return plan;
        }
        if nodes
            .iter()
            .chain(links.iter().flat_map(|link| [&link.a, &link.b]))
            .any(|site| !geometry::valid_coordinate(site.lat, site.lon))
            || !valid_extraction_settings(&settings.itm_dsm)
        {
            plan.input_error = Some(geometry::invalid_geometry(
                "invalid LiDAR site or extraction settings",
            ));
            return plan;
        }
        if settings.itm_dsm.land_cover_blobs {
            for site in nodes {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                // A snapshot of the footprint is retained along with its settings.
                if acquire_land_cover {
                    land_cover.fetch_tile_for_point(site.lat, site.lon);
                } else {
                    land_cover.load_cached_tile_for_point(site.lat, site.lon);
                }
                let complete = land_cover
                    .loaded_tile_for_point(site.lat, site.lon)
                    .is_some_and(|tile| tile.get_pixel(site.lat, site.lon) != 0);
                plan.footprint_inputs_complete &= complete;
                if !complete {
                    plan.incomplete_footprint_sites.push((site.lat, site.lon));
                }
                let footprints = geometry::terminal_clutter_footprints_radial(
                    land_cover,
                    &[(site.lat, site.lon)],
                    settings.itm_dsm.blob_max_range_m,
                );
                if !footprints.is_empty() {
                    plan.requests
                        .push(blob_request_for(site, footprints, &settings.itm_dsm));
                    plan.owners.push(vec![site.id]);
                }
            }
        }
        for link in links {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Some(request) =
                link_request_for(&link.a, &link.b, link.obstructable_spans.clone(), settings)
            {
                plan.requests.push(request);
                plan.owners.push(vec![link.a.id, link.b.id]);
            }
        }
        plan
    }

    /// Freeze cache hits, expanded misses, catalog selection and exact EPT
    /// dependencies once. for_node retains these same entries in coverage jobs.
    /// Worker-only: reads disk and, when `allow_acquisition` and downloads are current, queries
    /// the LiDAR catalog. Idempotent; an already-resolved plan is returned unchanged.
    pub fn resolve(&self, cancel: &Arc<AtomicBool>, allow_acquisition: bool) -> Self {
        self.resolve_with_pin_limit(cancel, allow_acquisition, decoded_cache_limit())
    }

    /// Bounds retained planning rasters on first resolution. An already-frozen
    /// plan preserves its original admission. Construction scratch, metadata
    /// capacity and simultaneous context admission belong to the job allocator.
    pub(crate) fn resolve_with_pin_limit(
        &self,
        cancel: &Arc<AtomicBool>,
        allow_acquisition: bool,
        pin_limit: u64,
    ) -> Self {
        if self.resolved.is_some() {
            return self.clone();
        }
        crate::engine::lidar::sources::ensure_loaded_on_worker();
        let mut frozen = self.clone();
        for request in &mut frozen.requests {
            if request.catalog_revision.is_none() {
                request.catalog_revision = crate::engine::lidar::sources::snapshot()
                    .catalog
                    .request_configuration_id(
                        request.dsm_source,
                        request.catalog_source_id.as_deref(),
                    );
            }
        }
        let mut entries = Vec::new();
        let mut shared = HashMap::new();
        let mut pinned = self.resident_graph();
        for request in &frozen.requests {
            if pinned.bytes() > pin_limit {
                entries.push(ResolvedSurfaceRequest {
                    surface: None,
                    cached: Vec::new(),
                    resource_limited: true,
                    build: None,
                });
                continue;
            }
            let validation = request.validate();
            if let Err(error) = validation {
                entries.push(ResolvedSurfaceRequest {
                    surface: None,
                    cached: Vec::new(),
                    resource_limited: false,
                    build: Some(Err(error)),
                });
                continue;
            }
            let expanded = expanded_for_miss(request);
            // Prepared rectangles can be shared while their required-ground
            // catalog queries remain different (for example survey holes).
            let key = (surface_key_for(request), cache::catalog_key(&expanded));
            if let Some(entry) = shared.get(&key) {
                entries.push(ResolvedSurfaceRequest::clone(entry));
                continue;
            }
            let mut held = self.resident_graph();
            held.extend(&pinned);
            let acquire = allow_acquisition
                && self.downloads_current()
                && !cancel.load(Ordering::Relaxed)
                && crate::engine::download_tracker::current_task_active();
            let policy = if acquire {
                ReusePolicy::online()
            } else {
                ReusePolicy::Partial
            };
            let found = surface_extract::memory::with_available(
                pin_limit.saturating_sub(held.bytes()),
                || lookup_with_settings(request, &self.settings, policy, cancel),
            );
            let mut resource_limited = false;
            let pin = |pinned: &mut memory::ResidentGraph, surface: &Arc<PreparedOverlay>| {
                let mut next = pinned.clone();
                next.overlay(surface);
                if next.bytes() > pin_limit {
                    false
                } else {
                    *pinned = next;
                    true
                }
            };
            let surface = found
                .as_ref()
                .filter(|surface| {
                    let accepted = pin(&mut pinned, surface);
                    resource_limited |= !accepted;
                    accepted
                })
                .cloned();
            if surface.is_some() {
                clear_uncovered_for_surface_key(&surface_key_for(request));
            }
            // Give the complete exact/containing hit first claim on memory.
            // Optional partial overlaps must not force a usable disk hit into
            // acquisition. Complete acquisition does not imply every raster
            // cell has usable support: retain overlaps to fill such holes.
            held.extend(&pinned);
            let (cached, limited) = surface_extract::memory::with_available(
                pin_limit.saturating_sub(held.bytes()),
                || cached_request_overlays_cancellable(request, cancel),
            );
            resource_limited |= limited;
            let cached = cached
                .into_iter()
                .filter(|surface| {
                    let accepted = pin(&mut pinned, surface);
                    resource_limited |= !accepted;
                    accepted
                })
                .collect();
            let mut build = (found.is_none() && acquire).then(|| {
                crate::engine::download_tracker::with_download_generation(
                    self.download_generation,
                    || {
                        let _settings = crate::engine::propagation::enter_settings_snapshot(
                            self.settings.clone(),
                        );
                        crate::engine::lidar::plan::RequestPlan::resolve(&expanded, cancel)
                            .map(Arc::new)
                    },
                )
            });
            match &build {
                Some(Ok(_)) => {
                    clear_uncovered_for_surface_key(&surface_key_for(request));
                }
                Some(Err(error))
                    if error.code == SurfaceErrorCode::NoAcquisitionCoverage
                        && acquire
                        && self.downloads_current()
                        && !cancel.load(Ordering::Relaxed)
                        && crate::engine::download_tracker::control_state()
                            == crate::engine::download_tracker::DownloadControlState::Running =>
                {
                    record_uncovered_surface(request);
                }
                _ => {}
            }
            if let Some(Ok(selection)) = &build {
                let mut next = pinned.clone();
                next.request_plan(selection);
                if next.bytes() > pin_limit {
                    resource_limited = true;
                    build = Some(Err(SurfaceError::new(
                        SurfaceErrorCode::SurfaceTooLarge,
                        "frozen LiDAR selections exceed the calculation memory allowance",
                    )));
                } else {
                    pinned = next;
                }
            }
            let entry = ResolvedSurfaceRequest {
                surface,
                cached,
                resource_limited,
                build,
            };
            shared.insert(key, entry.clone());
            entries.push(entry);
        }
        frozen.resolved = Some(entries);
        frozen
    }

    /// Summarize frozen dependencies. Compatibility callers may resolve here;
    /// calculation workers retain resolve()'s returned plan before this call.
    pub fn plan(&self, cancel: &Arc<AtomicBool>) -> Option<NetworkPlan> {
        let frozen;
        let plan = if self.resolved.is_none() {
            frozen = self.resolve(cancel, true);
            &frozen
        } else {
            self
        };
        let entries = plan.resolved.as_ref()?;
        if !entries.iter().any(|entry| entry.build.is_some()) {
            return None;
        }
        let (requests, owners): (Vec<_>, Vec<_>) = entries
            .iter()
            .zip(&plan.owners)
            .filter_map(|(entry, owners)| {
                entry
                    .build
                    .as_ref()
                    .map(|build| (build.as_ref().ok().cloned(), owners.clone()))
            })
            .unzip();
        match crate::engine::lidar::plan::plan_resolved(&requests, cancel) {
            Ok(tiles) => Some(NetworkPlan { tiles, owners }),
            Err(error) => {
                set_last_event(format!("Could not plan LiDAR downloads: {error}"));
                None
            }
        }
    }

    fn downloads_current(&self) -> bool {
        crate::engine::download_tracker::is_cancel_generation_current(self.download_generation)
    }

    /// Resolve once on a worker, then keep these exact rasters for the entire
    /// calculation. Unrelated preparation cannot change an existing context.
    pub fn prepare(
        &self,
        cancel: &Arc<AtomicBool>,
        allow_acquisition: bool,
    ) -> Option<SurfaceContext> {
        self.prepare_with_residents(cancel, allow_acquisition, &memory::ResidentGraph::default())
    }

    /// `prepare` for callers that keep a status line. Cropping a DSM out of
    /// already-cached tiles is the longest step of a run that downloads
    /// nothing, so a caller that says nothing here leaves the last word on
    /// screen — usually the "all tiles cached" line — for minutes at a time.
    pub fn prepare_reporting(
        &self,
        cancel: &Arc<AtomicBool>,
        allow_acquisition: bool,
        on_progress: &mut dyn FnMut(PrepareProgress),
    ) -> Option<SurfaceContext> {
        self.prepare_with_residents_reporting(
            cancel,
            allow_acquisition,
            &memory::ResidentGraph::default(),
            on_progress,
        )
    }

    pub(crate) fn resident_graph(&self) -> memory::ResidentGraph {
        let mut graph = memory::ResidentGraph::default();
        graph.plan(self);
        graph
    }

    /// A resolved plan can publish its existing handles without allocating or
    /// decoding raster planes. Such contexts may overtake a constructing node.
    pub(crate) fn uses_only_resident_surfaces(&self, acquire: bool) -> bool {
        self.resolved.as_ref().is_some_and(|entries| {
            !acquire
                || entries
                    .iter()
                    .all(|entry| entry.surface.is_some() || !matches!(entry.build, Some(Ok(_))))
        })
    }

    pub(crate) fn prepare_with_residents(
        &self,
        cancel: &Arc<AtomicBool>,
        allow_acquisition: bool,
        residents: &memory::ResidentGraph,
    ) -> Option<SurfaceContext> {
        self.prepare_with_residents_reporting(cancel, allow_acquisition, residents, &mut |_| {})
    }

    /// Worker-only. Resolves the plan if needed, builds missing surfaces in CPU- and
    /// memory-admitted waves, and admits the results
    /// into a frozen [`SurfaceContext`]. Returns `None` only when canceled. Every other
    /// shortfall (memory budget, failed acquisitions, offline) yields a context that records it
    /// and leaves those cells to categorical clutter. `residents` are rasters already held by
    /// other contexts of the same job, counted against the decoded-cache budget.
    pub(crate) fn prepare_with_residents_reporting(
        &self,
        cancel: &Arc<AtomicBool>,
        allow_acquisition: bool,
        residents: &memory::ResidentGraph,
        on_progress: &mut dyn FnMut(PrepareProgress),
    ) -> Option<SurfaceContext> {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let _settings = crate::engine::propagation::enter_settings_snapshot(self.settings.clone());
        if self.resolved.is_none() {
            return self
                .resolve(cancel, allow_acquisition)
                .prepare_with_residents_reporting(
                    cancel,
                    allow_acquisition,
                    residents,
                    on_progress,
                );
        }
        let mut overlays = Vec::new();
        let mut cache_misses = 0;
        let mut preparation_failures: Vec<PreparationFailure> = self
            .input_error
            .clone()
            .into_iter()
            .map(Into::into)
            .collect();
        let mut resource_limited = false;
        let mut missing_requests = false;
        let mut unconfirmed_missing_requests = false;
        let mut graph = residents.clone();
        graph.plan(self);
        for entry in SURFACES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .values()
        {
            graph.overlay(&entry.surface);
        }
        let mut retained_bytes = graph.bytes();
        let budget = decoded_cache_limit();
        let entries = self.resolved.as_ref()?;
        let surfaces_total = self.requests.len().min(entries.len());
        let mut surfaces_done = 0usize;
        let mut progress = PrepareProgress {
            total: surfaces_total,
            ..Default::default()
        };
        let mut eta = prepare_eta::PreparationEta::default();
        let work_for = |entry: &ResolvedSurfaceRequest| {
            let build = entry.build.as_ref()?.as_ref().ok()?;
            let cells = build
                .geometry
                .crops
                .iter()
                .map(|crop| {
                    let width = ((crop.1 - crop.0) / build.request.dsm_resolution_m).ceil() as u64;
                    let height = ((crop.3 - crop.2) / build.request.dsm_resolution_m).ceil() as u64;
                    width.saturating_mul(height)
                })
                .fold(0u64, u64::saturating_add);
            let nodes = build
                .acquisitions
                .iter()
                .filter_map(|plan| plan.as_ref().ok()?.as_ref())
                .map(|plan| plan.tiles.len() as u64)
                .sum();
            Some(prepare_eta::Work { cells, nodes })
        };
        let mut compiled = std::collections::VecDeque::new();
        let health = surface_extract::runtime::health::BuildRuntimeHealth::new();
        let classes: Vec<_> = entries
            .iter()
            .map(|entry| {
                if entry.surface.is_some() {
                    return None;
                }
                let build = entry.build.as_ref()?.as_ref().ok()?;
                surface_extract::runtime::execution::known_class(build, self.download_generation)
                    .map(|class| (class, build.request.dsm_resolution_m.to_bits()))
            })
            .collect();
        let cohorts = surface_extract::runtime::execution::homogeneous_cohorts(&classes);
        let estimate_pending = |start: usize, slots: usize, eta: &prepare_eta::PreparationEta| {
            let mut range = prepare_eta::CombinedEta::default();
            for (i, entry) in entries
                .iter()
                .enumerate()
                .skip(start)
                .filter(|(_, entry)| entry.surface.is_none())
            {
                let build = entry.build.as_ref()?.as_ref().ok()?;
                if let Some(estimate) = surface_extract::runtime::execution::for_plan(
                    build,
                    self.download_generation,
                    cohorts[i],
                    slots,
                )
                .estimate
                {
                    range.add_calibrated(&estimate);
                } else {
                    range.add_observed(eta.estimate(&[work_for(entry)?])?);
                }
            }
            Some(range.finish())
        };
        on_progress(progress);
        for (index, (request, entry)) in self.requests.iter().zip(entries).enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if compiled.is_empty()
                && entry.surface.is_none()
                && allow_acquisition
                && self.downloads_current()
                && matches!(entry.build, Some(Ok(_)))
            {
                let available = budget
                    .saturating_sub(retained_bytes)
                    .min(surface_extract::memory::available());
                let isolated_gpu = cohorts[index] == 1
                    && entry
                        .build
                        .as_ref()
                        .and_then(|plan| plan.as_ref().ok())
                        .is_some_and(|plan| {
                            surface_extract::runtime::execution::may_use_isolated_gpu(
                                plan,
                                self.download_generation,
                            )
                        });
                let slots = if isolated_gpu {
                    1
                } else {
                    surface_extract::runtime::pipeline_limit()
                };
                let wave_len = surface_extract::runtime::admitted_wave_len(
                    entries[index..surfaces_total].iter().map(|entry| {
                        if entry.surface.is_some() {
                            return None;
                        }
                        entry.build.as_ref()?.as_ref().ok()?.working_peak().ok()
                    }),
                    slots,
                    available,
                );
                progress.pipeline_slots = wave_len;
                let jobs: Vec<_> = (index..index + wave_len)
                    .map(|i| {
                        (
                            cohorts[i],
                            &self.requests[i],
                            entries[i]
                                .build
                                .as_ref()
                                .and_then(|plan| plan.as_ref().ok())
                                .unwrap(),
                        )
                    })
                    .collect();
                let active = Arc::new(Mutex::new(None));
                let observed = active.clone();
                let trace = surface_extract::compiler::capture_trace()
                    .unwrap_or_default()
                    .observing(move |stage| {
                        let backend = if matches!(
                            stage,
                            surface_extract::compiler::BuildStage::Upload
                                | surface_extract::compiler::BuildStage::DispatchReadback
                        ) {
                            surface_extract::runtime::SurfaceBackend::Gpu
                        } else {
                            surface_extract::runtime::SurfaceBackend::Cpu
                        };
                        *observed.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some((stage, backend));
                    });
                let estimate = estimate_pending(index, wave_len, &eta);
                progress.eta_seconds = estimate.map(|(range, _)| range);
                progress.eta_calibrated = estimate.is_some_and(|(_, calibrated)| calibrated);
                let remaining_builds = entries[index..]
                    .iter()
                    .filter(|entry| entry.surface.is_none() && matches!(entry.build, Some(Ok(_))))
                    .count();
                let results = surface_extract::runtime::with_health(health.clone(), || {
                    surface_extract::memory::with_available(available, || {
                        surface_extract::runtime::with_batch(remaining_builds, wave_len, || {
                            trace.run(|| {
                                surface_extract::runtime::compile_cohort_reporting(
                                    &jobs,
                                    cancel,
                                    &|(cohort, request, build)| {
                                        let _settings =
                                            crate::engine::propagation::enter_settings_snapshot(
                                                self.settings.clone(),
                                            );
                                        surface_extract::runtime::reset_compiled();
                                        let started = std::time::Instant::now();
                                        let result = surface_extract::runtime::with_batch(
                                            *cohort,
                                            wave_len,
                                            || {
                                                prepare_planned_result(
                                                    request,
                                                    build,
                                                    cancel,
                                                    self.download_generation,
                                                )
                                            },
                                        );
                                        Ok::<_, SurfaceError>((
                                            result,
                                            started.elapsed().as_secs_f64(),
                                            surface_extract::runtime::was_compiled(),
                                            surface_extract::runtime::had_gpu_fallback(),
                                        ))
                                    },
                                    &mut || {
                                        if let Some((stage, backend)) =
                                            *active.lock().unwrap_or_else(|e| e.into_inner())
                                        {
                                            progress.active_stage = Some(stage);
                                            progress.backend = Some(backend);
                                            on_progress(progress);
                                        }
                                    },
                                )
                            })
                        })
                    })
                });
                match results {
                    Ok(results) => compiled.extend(results),
                    Err(error) if error.code == SurfaceErrorCode::Canceled => return None,
                    Err(error) => compiled.push_back((Err(error.into()), 0.0, false, false)),
                }
            }
            let cached = entry.cached.clone();
            resource_limited |= entry.resource_limited;
            let mut did_compile = false;
            let mut elapsed = 0.0;
            let surface = entry.surface.clone().or_else(|| {
                cache_misses += 1;
                if allow_acquisition && self.downloads_current() {
                    let result = if let Some((result, seconds, built, fallback)) =
                        compiled.pop_front()
                    {
                        progress.gpu_fallback |= fallback;
                        elapsed = seconds;
                        did_compile = built;
                        result
                    } else {
                        match &entry.build {
                            Some(Ok(build)) => surface_extract::memory::with_available(
                                budget.saturating_sub(retained_bytes),
                                || {
                                    surface_extract::runtime::with_batch(cohorts[index], 1, || {
                                        prepare_planned_result(
                                            request,
                                            build,
                                            cancel,
                                            self.download_generation,
                                        )
                                    })
                                },
                            ),
                            Some(Err(error)) => Err(error.clone().into()),
                            None => return None,
                        }
                    };
                    match result {
                        Ok(surface) => Some(surface),
                        Err(mut failure) => {
                            resource_limited |= failure.code == SurfaceErrorCode::SurfaceTooLarge;
                            let bytes = failure
                                .source
                                .as_ref()
                                .map_or(0, |source| source.preparation.decoded_bytes());
                            if retained_bytes.saturating_add(bytes) > budget {
                                resource_limited = true;
                                if let Some(source) = &mut failure.source {
                                    let (prefix, omitted) = source.preparation.diagnostic_prefix(1);
                                    source.preparation = prefix;
                                    source.omitted_failures += omitted;
                                }
                            } else {
                                retained_bytes += bytes;
                            }
                            if preparation_failures.len() < MAX_CONTEXT_OVERLAYS {
                                preparation_failures.push(failure);
                            } else {
                                resource_limited = true;
                            }
                            None
                        }
                    }
                } else {
                    None
                }
            });
            if surface.is_some() {
                if did_compile {
                    progress.completed += 1;
                    if let Some(work) = work_for(entry) {
                        eta.observe(work, elapsed);
                    }
                } else {
                    progress.reused += 1;
                }
            } else if allow_acquisition && entry.build.is_some() {
                progress.failed += 1;
            }
            let cached: Vec<_> = cached
                .into_iter()
                .filter(|old| {
                    !surface
                        .as_ref()
                        .is_some_and(|new| same_prepared_area(old, new))
                })
                .collect();
            if surface.is_none() && cached.is_empty() {
                missing_requests = true;
                // A survey index that has already confirmed no LiDAR here makes
                // the absent surface a known result rather than missing input.
                unconfirmed_missing_requests |= !is_confirmed_uncovered(request);
            }
            for surface in cached.into_iter().chain(surface) {
                if overlays
                    .iter()
                    .any(|existing| Arc::ptr_eq(existing, &surface))
                {
                    continue;
                }
                let mut candidate = graph.clone();
                candidate.overlay(&surface);
                let bytes = candidate.bytes().saturating_sub(graph.bytes());
                if overlays.len() >= MAX_CONTEXT_OVERLAYS
                    || retained_bytes.saturating_add(bytes) > budget
                {
                    resource_limited = true;
                    continue;
                }
                retained_bytes += bytes;
                graph = candidate;
                overlays.push(surface);
            }
            surfaces_done += 1;
            progress.done = surfaces_done;
            progress.active_stage = None;
            // A wave can finish the next product before ordered publication
            // reporting consumes it. Those retained results need no more work.
            let estimate = estimate_pending(
                index + 1 + compiled.len(),
                progress.pipeline_slots.max(1),
                &eta,
            );
            progress.eta_seconds = estimate.map(|(range, _)| range);
            progress.eta_calibrated = estimate.is_some_and(|(_, calibrated)| calibrated);
            on_progress(progress);
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        order_overlays(&mut overlays);
        if resource_limited {
            set_last_event(
                "Surface memory limit reached; omitted cells retain categorical clutter",
            );
        }
        let mut intent = self.clone();
        intent.resolved = None; // Published contexts retain only admitted final overlays.
        Some(SurfaceContext {
            plan: intent,
            overlays,
            cache_misses,
            preparation_failures,
            acquisition_requested: allow_acquisition,
            offline: crate::engine::download_tracker::control_state()
                == crate::engine::download_tracker::DownloadControlState::Offline,
            downloads_canceled: !self.downloads_current(),
            resource_limited,
            missing_requests,
            unconfirmed_missing_requests,
        })
    }
}

/// How far a `prepare` pass has got through its requests. Counted in requests
/// rather than tiles: one request is one DSM crop, which is the unit that
/// takes the time once the tiles behind it are already on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrepareProgress {
    pub done: usize,
    pub total: usize,
    /// Requests answered from an existing surface; `completed` were built this pass.
    pub reused: usize,
    pub completed: usize,
    pub failed: usize,
    pub active_stage: Option<surface_extract::compiler::BuildStage>,
    pub backend: Option<surface_extract::runtime::SurfaceBackend>,
    pub pipeline_slots: usize,
    pub gpu_fallback: bool,
    /// Estimated `(lower, upper)` seconds remaining. An observed range is marked rough; no
    /// unmatched class is calibrated.
    pub eta_seconds: Option<(u64, u64)>,
    pub eta_calibrated: bool,
}
impl PrepareProgress {
    /// One-line status text for the progress display.
    pub fn label(&self) -> String {
        let mut label = format!(
            "Building LiDAR surfaces: {} of {} · {} built, {} reused, {} failed",
            self.done, self.total, self.completed, self.reused, self.failed
        );
        if let Some(stage) = self.active_stage {
            label.push_str(&format!(" · {}", stage.label()));
        }
        if let Some(backend) = self.backend {
            label.push_str(match backend {
                surface_extract::runtime::SurfaceBackend::Cpu => " · CPU",
                surface_extract::runtime::SurfaceBackend::Gpu => " · GPU",
                surface_extract::runtime::SurfaceBackend::Auto => " · Auto",
            });
        }
        if self.pipeline_slots > 1 {
            label.push_str(&format!(" · {} slots", self.pipeline_slots));
        }
        if self.gpu_fallback {
            label.push_str(" · GPU retry on CPU");
        }
        if let Some((lower, upper)) = self.eta_seconds.filter(|(_, upper)| *upper > 0) {
            label.push_str(&format!(
                " · {}{}–{}s remaining",
                if self.eta_calibrated { "" } else { "roughly " },
                lower,
                upper
            ));
        }
        label
    }
}
