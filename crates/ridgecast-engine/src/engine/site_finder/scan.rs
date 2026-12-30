use super::filters::ExistingCoverageSource;
use super::grid::{required_terrain_bounds, scan_points_for_bounds};
use super::refinement::{apply_cluster_suppression_cancellable, top_site_results};
use super::sampling::{
    MAX_TARGET_LAND_COVER_DEGREES, SiteOrigin, SiteSampleMode, SiteSamplingFootprint,
    TargetLandCoverAcquisition, prepare_terrain_for_candidates, sample_land_cover_classes,
    sample_profile_with_prepared, sample_site_origin, water_footprint_bounds,
};
use super::scoring::{
    NUM_RAYS, PROFILE_POINTS, RayData, ReferenceReceiver, ScoreCtx, SiteNoiseModel, Tally,
    compute_ray_coastline_distances, is_water_sample,
};
use super::targets::{TargetPointsScanParams, compact_target_preload, evaluate_target_points_scan};
use super::{
    EvaluatedSiteOrigin, SiteFinderRadioAssumptions, SiteScanAssumptions, SiteScanMode,
    SiteTargetDirection,
};
use crate::engine::gpu::GpuEngine;
use crate::engine::site_fast;
use crate::engine::terrain::{RasterBounds, TerrainManager};
use crate::jobs::{SiteFinderPhase, SiteFinderResult, SiteFinderUpdate};
use rayon::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Runs `operation` inside `pool` when given (so nested rayon work uses that pool's thread
/// budget), otherwise on the current thread/global pool.
pub(super) fn in_parallel_pool<R: Send>(
    pool: Option<&rayon::ThreadPool>,
    operation: impl FnOnce() -> R + Send,
) -> R {
    if let Some(pool) = pool {
        pool.install(operation)
    } else {
        operation()
    }
}

/// Desktop publication retains the earlier overlay prefix on the worker.
pub struct SiteScanPublication {
    placement: super::constraints::PlacementInput,
    pub prior_overlays: Arc<crate::site_results::SiteResults>,
    pub overlay_baseline: usize,
    pub is_overlay: bool,
    published: crate::site_results::SiteResults,
    published_count: usize,
    pub water: Option<SiteWaterPublication>,
    cached_water: Option<crate::water_vector::WaterVectorSnapshot>,
    #[cfg(test)]
    pub(super) fast_test_execution: Option<FastTestExecution>,
}

#[cfg(test)]
#[derive(Clone)]
pub(super) struct FastTestExecution {
    pub(super) adapters: Vec<Arc<GpuEngine>>,
    pub(super) cpu_lane: bool,
    /// false injects a fallible dispatch; true injects a backend panic.
    pub(super) dispatch_failure: Option<bool>,
}

/// Water-vector inputs for a scan. `retained` keeps the frozen snapshot so a later refinement
/// can reuse exactly the water data the original scan saw (`reuse`) instead of re-requesting.
pub struct SiteWaterPublication {
    pub service: Arc<crate::water_vector::WaterVectorService>,
    pub retained: Arc<std::sync::Mutex<Option<crate::water_vector::WaterVectorSnapshot>>>,
    pub reuse: bool,
}

impl SiteScanPublication {
    pub fn with_placement(mut self, input: super::constraints::PlacementInput) -> Self {
        self.placement = input;
        self
    }
    pub(crate) fn headless_with_cached_water(
        water: crate::water_vector::WaterVectorSnapshot,
    ) -> Self {
        let mut publication = Self::new(Default::default(), 0, false);
        publication.cached_water = Some(water);
        publication
    }

    pub fn with_water(
        mut self,
        service: Arc<crate::water_vector::WaterVectorService>,
        retained: Arc<std::sync::Mutex<Option<crate::water_vector::WaterVectorSnapshot>>>,
        reuse: bool,
    ) -> Self {
        self.water = Some(SiteWaterPublication {
            service,
            retained,
            reuse,
        });
        self
    }
    pub fn new(
        prior_overlays: Arc<crate::site_results::SiteResults>,
        overlay_baseline: usize,
        is_overlay: bool,
    ) -> Self {
        let published = if is_overlay {
            prior_overlays.prefix(overlay_baseline)
        } else {
            Default::default()
        };
        Self {
            prior_overlays,
            overlay_baseline,
            is_overlay,
            published,
            placement: Default::default(),
            published_count: 0,
            water: None,
            cached_water: None,
            #[cfg(test)]
            fast_test_execution: None,
        }
    }

    /// Appends results not yet published and returns a shared copy of everything published so
    /// far. `None` if the scan was superseded (`flag != version`), so stale data is never shown.
    pub(super) fn snapshot(
        &mut self,
        results: &[SiteFinderResult],
        flag: &AtomicU64,
        version: u64,
    ) -> Option<Arc<crate::site_results::SiteResults>> {
        if self.cached_water.is_some() || flag.load(Ordering::Relaxed) != version {
            return None;
        }
        self.published
            .append(&results[self.published_count.min(results.len())..]);
        self.published_count = results.len();
        Some(Arc::new(self.published.clone()))
    }

    /// Rebuilds the published set from scratch (prior overlays plus all `results`) and, when a
    /// `display` is given, marks resolution tiers that did not exist before this scan as
    /// suppressed. `None` if the scan was superseded.
    pub(super) fn final_snapshot(
        &mut self,
        results: &[SiteFinderResult],
        flag: &AtomicU64,
        version: u64,
        display: Option<crate::site_export::SiteScoreDisplay>,
    ) -> Option<Arc<crate::site_results::SiteResults>> {
        if self.cached_water.is_some() {
            return None;
        }
        self.published = if self.is_overlay {
            self.prior_overlays.prefix(self.overlay_baseline)
        } else {
            Default::default()
        };
        self.published_count = 0;
        let prior_tiers: std::collections::HashSet<_> = self
            .published
            .iter()
            .map(|row| row.resolution_m.to_bits())
            .collect();
        self.snapshot(results, flag, version)?;
        if let Some(display) = display {
            for resolution in results
                .iter()
                .map(|row| row.resolution_m.to_bits())
                .collect::<std::collections::HashSet<_>>()
            {
                if !prior_tiers.contains(&resolution) {
                    self.published
                        .mark_tier_suppressed(f64::from_bits(resolution), display);
                }
            }
        }
        Some(Arc::new(self.published.clone()))
    }
}

/// The scan's sender, noting what the scan reports in its performance record.
#[derive(Clone)]
pub(super) struct SiteSender {
    placement_terrain: Option<Arc<TerrainManager>>,
    inner: crate::site_results::SiteUpdateSender,
    record: Option<Arc<std::sync::Mutex<crate::perf_log::TaskRecord>>>,
}

impl From<crate::site_results::SiteUpdateSender> for SiteSender {
    fn from(inner: crate::site_results::SiteUpdateSender) -> Self {
        Self {
            inner,
            placement_terrain: None,
            record: None,
        }
    }
}

/// Sends `update` and mirrors progress into the scan's performance record. When the update
/// carries a snapshot, its `results` chunk is dropped: the snapshot already contains them and
/// shipping both would copy the data twice.
pub(super) fn send_site_update(tx: &SiteSender, mut update: SiteFinderUpdate) {
    if update.is_finished
        && let Some(terrain) = &tx.placement_terrain
        && update
            .assumptions
            .as_ref()
            .and_then(|s| s.placement.as_ref())
            .is_some_and(|report| !report.terrain_current(terrain))
    {
        update.snapshot = None;
        update.assumptions = None;
        update.refinement_seeds.clear();
        update.results.clear();
        update.evaluated_cells = 0;
        update.phase = Some(SiteFinderPhase::Failed(
            super::constraints::PlacementTerrain::CHANGED.into(),
        ));
    }
    if let Some(record) = &tx.record {
        let mut record = record.lock().unwrap_or_else(|e| e.into_inner());
        record.set("evaluated_cells", update.evaluated_cells);
        record.set("total_cells", update.total_cells);
        if update.is_finished {
            match &update.phase {
                Some(SiteFinderPhase::Failed(reason)) => record.failed(reason.clone()),
                _ => {
                    record.set("candidates", update.results.len());
                    record.finished();
                }
            }
        }
    }
    if update.snapshot.is_some() {
        update.results = Vec::new();
    }
    tx.inner.send(update);
}

/// Starts a Site Finder scan on a new thread and returns immediately; progress and results
/// arrive as `SiteFinderUpdate`s on `tx`, each followed by `wake.notify()`. The scan ends with
/// an update where `is_finished` is true (including failures, reported as
/// `SiteFinderPhase::Failed`), or silently if `cancel_flag` no longer equals `version`.
///
/// `points` supplies explicit candidate centers (a refinement of a saved scan); otherwise
/// candidates are generated from `bounds`. The scan works on forked, frozen copies of the
/// terrain, land-cover and population managers so edits made while it runs cannot change its
/// inputs.
#[expect(
    clippy::too_many_arguments,
    reason = "Preserve the public scan entry point used by desktop and headless workers"
)]
pub fn run_site_finder(
    bounds: (f64, f64, f64, f64),
    points: Option<Vec<(f64, f64)>>,
    sf_res: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    tm: Arc<TerrainManager>,
    gpu_opt: Option<Arc<GpuEngine>>,
    tx: impl Into<crate::site_results::SiteUpdateSender>,
    cancel_flag: Arc<AtomicU64>,
    version: u64,
    existing_coverage: Option<ExistingCoverageSource>,
    lcm: Arc<crate::engine::landcover::LandCoverManager>,
    // Caller must pass this with `enabled` forced on; clutter heights and
    // attenuation rates read as 0 from a disabled config.
    lcc: crate::engine::landcover::LandCoverConfig,
    use_land_cover_clutter: bool,
    sample_mode: SiteSampleMode,
    pop_mgr: Option<Arc<crate::engine::population::PopulationManager>>,
    noise_model: Option<SiteNoiseModel>,
    water_weight: f64,
    coastline_attenuation: bool,
    coastline_falloff_m: f64,
    // Nudged whenever the scan has something new to report; see `jobs::Wake`.
    wake: crate::jobs::Wake,
    execution_pool: Option<Arc<rayon::ThreadPool>>,
    radio: SiteFinderRadioAssumptions,
    propagation: crate::engine::propagation::PropagationSettings,
    mut assumptions: Option<SiteScanAssumptions>,
    mut publication: Option<SiteScanPublication>,
) {
    let mut record = crate::perf_log::TaskRecord::start("site_finder");
    record.set("resolution_m", sf_res);
    record.set("range_m", global_range_m);
    record.set("model", propagation.model.coverage_model().label());
    use super::constraints::PlacementTerrain;
    let slope = publication
        .as_ref()
        .is_some_and(|p| p.placement.settings().max_slope_deg.is_some());
    let start_terrain = slope.then(|| PlacementTerrain::capture(&tm)).transpose();
    let tx = SiteSender {
        placement_terrain: slope.then(|| tm.clone()),
        inner: tx.into(),
        record: Some(Arc::new(std::sync::Mutex::new(record))),
    };
    std::thread::spawn(move || {
        let download_generation = crate::engine::download_tracker::current_download_generation();
        if let Err(error) = radio.validate() {
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: None,
                    assumptions,
                    results: Vec::new(),
                    evaluated_cells: 0,
                    total_cells: 0,
                    is_finished: true,
                    phase: Some(SiteFinderPhase::Failed(error)),
                },
            );
            wake.notify();
            return;
        }
        let reject_changed = || {
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: None,
                    assumptions: None,
                    results: Vec::new(),
                    evaluated_cells: 0,
                    total_cells: 0,
                    is_finished: true,
                    phase: Some(SiteFinderPhase::Failed(PlacementTerrain::CHANGED.into())),
                },
            );
            wake.notify();
        };
        let Ok(start_terrain) = start_terrain else {
            reject_changed();
            return;
        };
        if let Some(revision) = start_terrain
            && (!revision.current(&tm)
                || assumptions
                    .as_ref()
                    .and_then(|s| s.placement.as_ref())
                    .is_some_and(|r| r.terrain != Some(revision)))
        {
            reject_changed();
            return;
        }
        let local_revision = tm.local_source_store().revision();
        let tm = Arc::new(tm.fork_for_site_scan());
        let Some(frozen_land_cover) = lcm.fork_for_site_scan() else {
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: None,
                    assumptions: None,
                    results: Vec::new(),
                    evaluated_cells: 0,
                    total_cells: 0,
                    is_finished: true,
                    phase: Some(SiteFinderPhase::Failed(
                        "Land-cover sources are changing. Retry the scan once the update finishes."
                            .into(),
                    )),
                },
            );
            wake.notify();
            return;
        };
        let lcm = Arc::new(frozen_land_cover);
        let original_population = pop_mgr.clone();
        let pop_mgr = pop_mgr.map(|manager| Arc::new(manager.fork_for_site_scan()));
        let mut noise_model = noise_model;
        if let Some(model) = &mut noise_model {
            model.land_cover = lcm.clone();
            model.population = model.population.as_ref().map(|manager| {
                if original_population
                    .as_ref()
                    .is_some_and(|original| Arc::ptr_eq(original, manager))
                    && let Some(frozen) = &pop_mgr
                {
                    frozen.clone()
                } else {
                    Arc::new(manager.fork_for_site_scan())
                }
            });
        }
        let refining_saved_scan = points.is_some();
        let refinement_water = if refining_saved_scan {
            match assumptions
                .as_ref()
                .and_then(|snapshot| snapshot.water_source_identity.as_deref())
            {
                None => Some(crate::water_vector::WaterVectorSnapshot::default()),
                Some(expected) => {
                    let retained = publication
                        .as_ref()
                        .and_then(|publication| publication.water.as_ref())
                        .and_then(|water| {
                            water
                                .retained
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .clone()
                        })
                        .filter(|water| water.identity() == expected);
                    if retained.is_none() {
                        send_site_update(
                            &tx,
                            SiteFinderUpdate {
                                refinement_seeds: Vec::new(),
                                snapshot: None,
                                assumptions: None,
                                results: Vec::new(),
                                evaluated_cells: 0,
                                total_cells: 0,
                                is_finished: true,
                                phase: Some(SiteFinderPhase::Failed(
                                    "The saved scan's original water snapshot is unavailable. Start a new scan before refining.".into(),
                                )),
                            },
                        );
                        wake.notify();
                        return;
                    }
                    retained
                }
            }
        } else {
            None
        };
        if refining_saved_scan
            && assumptions.as_ref().is_some_and(|snapshot| {
                serde_json::to_value(tm.config()).ok().as_ref() != Some(&snapshot.terrain_sources)
                    || lcm.worldcover_sources() != snapshot.land_cover.worldcover_sources
                    || pop_mgr
                        .as_ref()
                        .is_some_and(|manager| manager.sources() != snapshot.population_sources)
                    || noise_model
                        .as_ref()
                        .and_then(|model| model.population.as_ref())
                        .is_some_and(|manager| manager.sources() != snapshot.population_sources)
            })
        {
            send_site_update(&tx, SiteFinderUpdate { refinement_seeds: Vec::new(), snapshot: None, assumptions: None, results: Vec::new(), evaluated_cells: 0,
                total_cells: 0, is_finished: true, phase: Some(SiteFinderPhase::Failed("Configured terrain, population or land-cover sources differ from the saved scan. Restore those sources or start a new scan.".into())) });
            wake.notify();
            return;
        }
        if !refining_saved_scan && let Some(snapshot) = &mut assumptions {
            let requested = snapshot.land_cover.worldcover_sources.clone();
            snapshot.terrain_sources =
                serde_json::to_value(tm.config()).unwrap_or(serde_json::Value::Null);
            snapshot.land_cover.worldcover_sources = lcm.worldcover_sources();
            snapshot.population_sources = pop_mgr
                .as_ref()
                .map(|manager| manager.sources())
                .or_else(|| {
                    noise_model
                        .as_ref()
                        .and_then(|model| model.population.as_ref())
                        .map(|manager| manager.sources())
                })
                .unwrap_or_else(|| snapshot.population_sources.clone());
            if requested != snapshot.land_cover.worldcover_sources {
                snapshot.data_availability.push_str(" Requested categorical crop sources were unavailable at capture; the scan uses the active sources recorded here.");
            }
        }
        let target_config = assumptions
            .as_ref()
            .and_then(|snapshot| snapshot.target_points.clone());
        let fast = assumptions
            .as_ref()
            .is_some_and(|snapshot| snapshot.backend == SiteScanMode::Fast.backend_identity());
        let requested_full = assumptions
            .as_ref()
            .is_some_and(|snapshot| snapshot.backend == "cpu");
        let requested_legacy_gpu = assumptions
            .as_ref()
            .is_some_and(|snapshot| snapshot.backend == "gpu");
        let unsupported = assumptions
            .as_ref()
            .and_then(|snapshot| snapshot.validate().err())
            .or_else(|| {
                if target_config.is_some() && (fast || requested_legacy_gpu) {
                    Some("Target points scans require Full quality (CPU).".into())
                } else if fast
                    && (!propagation.supports_gpu()
                        || !radio.supports_gpu()
                        || noise_model
                            .as_ref()
                            .is_some_and(|model| model.config.atmospheric.is_some()))
                {
                    Some("Fast Site Finder requires legacy ITM settings, ground-referenced antennas without elevation patterns, and no atmospheric noise. Choose Full quality for these inputs.".into())
                } else {
                    None
                }
            });
        if let Some(error) = unsupported {
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: None,
                    assumptions,
                    results: Vec::new(),
                    evaluated_cells: 0,
                    total_cells: 0,
                    is_finished: true,
                    phase: Some(SiteFinderPhase::Failed(error)),
                },
            );
            wake.notify();
            return;
        }
        let _snapshot = crate::engine::propagation::enter_settings_snapshot(propagation.clone());
        let gpu_opt = gpu_opt.filter(|_| {
            target_config.is_none()
                && !requested_full
                && !fast
                && propagation.supports_gpu()
                && radio.supports_gpu()
                && noise_model
                    .as_ref()
                    .is_none_or(|model| model.config.atmospheric.is_none())
        });
        if requested_legacy_gpu && gpu_opt.is_none() {
            send_site_update(&tx, SiteFinderUpdate { refinement_seeds: Vec::new(), snapshot: None, assumptions, results: Vec::new(), evaluated_cells: 0,
                total_cells: 0, is_finished: true, phase: Some(SiteFinderPhase::Failed("The saved legacy GPU scan requires a compatible GPU. Start a new Fast scan to use approximate CPU fallback.".into())) });
            wake.notify();
            return;
        }
        if let Some(model) = &mut noise_model {
            model.receiver_radio = Some(radio.receiver.clone());
            model.receiver = ReferenceReceiver {
                sensitivity_dbm: radio.receiver.rx_sensitivity_dbm,
                noise_equivalent_bandwidth_hz: radio.receiver.noise_equivalent_bandwidth_hz,
                noise_figure_db: Some(radio.receiver.receiver_noise_figure_db),
            };
        }
        // Bin, then drop the shared point list: holding it for the whole scan
        // would make the streaming coverage receiver copy it on every chunk.
        let effective_existing_coverage = if target_config.is_some() {
            None
        } else {
            existing_coverage
        };
        if let Some(snapshot) = &mut assumptions {
            snapshot.coverage_cutoff_db = effective_existing_coverage
                .as_ref()
                .map(|source| source.cutoff_db);
            if !fast {
                snapshot.backend = if gpu_opt.is_some() { "gpu" } else { "cpu" }.into();
            }
            snapshot.coverage_exclusion = effective_existing_coverage.as_ref().map(|source| {
                use sha2::{Digest, Sha256};
                let mut digest = Sha256::new();
                digest.update(source.resolution_m.to_le_bytes());
                digest.update(source.cutoff_db.to_le_bytes());
                for &(lat, lon, margin) in source.points.iter() {
                    if cancel_flag.load(Ordering::Relaxed) != version {
                        break;
                    }
                    digest.update(lat.to_le_bytes());
                    digest.update(lon.to_le_bytes());
                    digest.update(margin.to_le_bytes());
                }
                format!("sha256:{:x}", digest.finalize())
            });
        }
        let cov_filter = effective_existing_coverage.map(|source| source.build());
        use super::constraints::{PlacementDecision, SiteFacts};
        let cancelled = || cancel_flag.load(Ordering::Relaxed) != version;
        let input = publication
            .as_ref()
            .map(|p| p.placement.clone())
            .unwrap_or_default();
        let height = radio.transmitter.antenna_height_agl;
        let mut points = points;
        let placement = match super::filters::screen_centers(
            &input,
            &mut assumptions,
            &mut points,
            bounds,
            sf_res,
            height,
            &cancelled,
        ) {
            Ok(rules) => rules,
            Err(error) => {
                if !cancelled() {
                    send_site_update(
                        &tx,
                        SiteFinderUpdate {
                            refinement_seeds: Vec::new(),
                            snapshot: None,
                            assumptions: None,
                            results: Vec::new(),
                            evaluated_cells: 0,
                            total_cells: 0,
                            is_finished: true,
                            phase: Some(SiteFinderPhase::Failed(error)),
                        },
                    );
                    wake.notify();
                }
                return;
            }
        };
        if let Some(report) = assumptions.as_mut().and_then(|s| s.placement.as_mut()) {
            report.terrain = start_terrain;
        }
        if placement.is_some() && points.as_ref().is_some_and(Vec::is_empty) {
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: publication
                        .as_mut()
                        .and_then(|view| view.snapshot(&[], &cancel_flag, version)),
                    assumptions,
                    results: Vec::new(),
                    evaluated_cells: 0,
                    total_cells: 0,
                    is_finished: true,
                    phase: None,
                },
            );
            wake.notify();
            return;
        }
        let compact_target_area = target_config.as_ref().and_then(|tc| {
            let target_coords: Vec<(f64, f64)> = tc
                .targets
                .iter()
                .map(|target| (target.lat, target.lon))
                .collect();
            let noise_pad = noise_model.as_ref().map_or(0.0, |model| {
                model
                    .config
                    .context_radius_m
                    .max(model.config.local_radius_m)
            });
            compact_target_preload(
                bounds,
                points.as_deref(),
                &target_coords,
                sf_res.max(1000.0) + noise_pad,
            )
        });
        let required_terrain = compact_target_area.unwrap_or_else(|| {
            let padding_m = if target_config.is_some() {
                sf_res.max(1000.0)
            } else {
                global_range_m
            };
            required_terrain_bounds(bounds, points.as_deref(), padding_m)
        });
        let status_tx = tx.clone();
        let status_wake = wake.clone();
        tm.prepare_site_finder_terrain(required_terrain, &cancel_flag, version, move |estimate| {
            if estimate.total_tiles() > 0 {
                send_site_update(
                    &status_tx,
                    SiteFinderUpdate {
                        refinement_seeds: Vec::new(),
                        snapshot: None,
                        assumptions: None,
                        results: Vec::new(),
                        evaluated_cells: 0,
                        total_cells: 0,
                        is_finished: false,
                        phase: Some(SiteFinderPhase::WaitingForTerrain(estimate.clone())),
                    },
                );
                status_wake.notify();
            }
        });
        if cancel_flag.load(Ordering::Relaxed) != version {
            return;
        }
        // Preparing the footprint can populate shared provider caches. Freeze
        // their data revision before the first placement sample. A different
        // local DEM or provider configuration means our fork is already stale.
        if let (Some(start), Some(live)) = (start_terrain, &tx.placement_terrain) {
            let Ok(now) = PlacementTerrain::capture(live) else {
                reject_changed();
                return;
            };
            if now.configuration != start.configuration
                || now.deletion != start.deletion
                || local_revision != live.local_source_store().revision()
                || (refining_saved_scan && now != start)
            {
                reject_changed();
                return;
            }
            if let Some(report) = assumptions.as_mut().and_then(|s| s.placement.as_mut()) {
                report.terrain = Some(now);
            }
        }
        if target_config.is_none()
            && let Some(ref mgr) = pop_mgr
        {
            let countries = crate::engine::population::country_codes_for_bounds(&required_terrain);
            for country in countries {
                mgr.fetch_tile_for_country(country);
            }
        }
        if cancel_flag.load(Ordering::Relaxed) != version {
            return;
        }
        let (_, min_lat, _, max_lat) = bounds;
        let mid_lat = (min_lat + max_lat) / 2.0;
        let lat_to_m = 111320.0;
        let lon_to_m = 111320.0 * mid_lat.to_radians().cos().max(0.1);

        let mut test_points = if let Some(pts) = points {
            pts
        } else {
            scan_points_for_bounds(bounds, sf_res)
        };
        if assumptions
            .as_ref()
            .is_none_or(|snapshot| snapshot.exclude_fully_water)
        {
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: None,
                    assumptions: assumptions.clone(),
                    results: Vec::new(),
                    evaluated_cells: 0,
                    total_cells: 0,
                    is_finished: false,
                    phase: Some(SiteFinderPhase::LocatingCandidates),
                },
            );
            wake.notify();
            let footprint = SiteSamplingFootprint { lat_to_m, lon_to_m };
            let footprints: Vec<_> = test_points
                .iter()
                .map(|&(lat, lon)| footprint.bounds(lat, lon, sf_res))
                .collect();
            let water = publication.as_ref().and_then(|publication| {
                publication.cached_water.clone().or_else(|| {
                    publication.water.as_ref().map(|water| {
                        if water.reuse {
                            return refinement_water.clone().unwrap_or_default();
                        }
                        let water_bounds = water_footprint_bounds(
                            RasterBounds {
                                west: bounds.0,
                                south: bounds.1,
                                east: bounds.2,
                                north: bounds.3,
                            },
                            sf_res,
                        );
                        water.service.request_bounds(water_bounds);
                        let frozen = water
                            .service
                            .snapshot_for_bounds_cancellable(water_bounds, || {
                                cancel_flag.load(Ordering::Relaxed) != version
                            });
                        if cancel_flag.load(Ordering::Relaxed) == version {
                            let old = water
                                .retained
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .replace(frozen.clone());
                            drop(old);
                        }
                        frozen
                    })
                })
            });
            if let Some(snapshot) = &mut assumptions
                && let Some(water) = &water
            {
                snapshot.water_source_identity = water.has_data().then(|| water.identity());
            }
            let classified = in_parallel_pool(execution_pool.as_deref(), || {
                lcm.prepare_site_water(&footprints, &cancel_flag, version)
            });
            let excluded: Vec<bool> = in_parallel_pool(execution_pool.as_deref(), || {
                footprints
                    .par_iter()
                    .enumerate()
                    .map(|(index, &footprint)| {
                        if cancel_flag.load(Ordering::Relaxed) != version {
                            return false;
                        }
                        water
                            .as_ref()
                            .and_then(|water| {
                                water.classify_bounds_with_cancel(footprint, &|| {
                                    cancel_flag.load(Ordering::Relaxed) != version
                                })
                            })
                            .unwrap_or_else(|| classified.get(index).copied().unwrap_or(false))
                    })
                    .collect()
            });
            let mut index = 0;
            test_points.retain(|_| {
                let keep = !excluded[index];
                if !keep
                    && let Some(report) = assumptions.as_mut().and_then(|s| s.placement.as_mut())
                {
                    report.record(PlacementDecision::Rejected("Fully water"));
                }
                index += 1;
                keep
            });
        }
        if cancel_flag.load(Ordering::Relaxed) != version {
            return;
        }

        send_site_update(
            &tx,
            SiteFinderUpdate {
                refinement_seeds: Vec::new(),
                snapshot: None,
                assumptions: assumptions.clone(),
                results: Vec::new(),
                evaluated_cells: 0,
                total_cells: 0,
                is_finished: false,
                phase: Some(SiteFinderPhase::Evaluating(Instant::now())),
            },
        );
        wake.notify();

        let total_points = test_points.len();
        if total_points == 0 {
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: publication
                        .as_mut()
                        .and_then(|view| view.snapshot(&[], &cancel_flag, version)),
                    assumptions,
                    results: Vec::new(),
                    evaluated_cells: 0,
                    total_cells: 0,
                    is_finished: true,
                    phase: None,
                },
            );
            wake.notify();
            return;
        }

        let mut evaluated = 0;
        let mut pending = Vec::new();
        let mut all_results = Vec::with_capacity(total_points);
        let mut last_send = Instant::now();

        // Default Tx params
        let tx_height_m = radio.transmitter.antenna_height_agl;
        let eirp = radio.transmitter.prediction_dbm();
        let ant_gain = radio.receiver.antenna_gain_dbi;
        let sys_loss = radio.receiver.system_loss_db;
        let rx_height_m = radio.receiver.antenna_height_agl;
        let has_directional = radio.has_directional_pattern();

        let land_cover = use_land_cover_clutter.then(|| (lcm.clone(), lcc.clone()));
        let needs_land_cover = sample_mode.needs_land_cover(use_land_cover_clutter);
        let lc_snapshot = ((target_config.is_none() || compact_target_area.is_some())
            && needs_land_cover)
            .then(|| lcm.prepare_site_scan_snapshot(required_terrain, &cancel_flag, version))
            .flatten();
        let target_acquisition = (target_config.is_some()
            && needs_land_cover
            && !tm.config().downloads_offline)
            .then(|| {
                TargetLandCoverAcquisition::new(cancel_flag.clone(), version, download_generation)
            });
        if cancel_flag.load(Ordering::Relaxed) != version {
            return;
        }

        let pop_mgr_ref = pop_mgr.as_deref();

        let score_ctx = ScoreCtx {
            legacy_clutter_penalty: propagation.uses_legacy_clutter_penalty(),
            snr_good,
            snr_fair,
            snr_marg,
            eirp,
            ant_gain,
            sys_loss,
            cov_filter: cov_filter.as_ref(),
            lcc: land_cover.as_ref().map(|(_, lcc)| lcc),
            grade_by_population: pop_mgr.is_some(),
            water_weight,
            coastline_attenuation,
            coastline_falloff_m,
        };

        // `ray_idx` is the ray's angle in degrees, counter-clockwise from east (not a compass
        // bearing); 360 rays give 1-degree spacing. Uses the scan-local projection above.
        let ray_end = |lat: f64, lon: f64, ray_idx: usize| -> (f64, f64) {
            let rad = (ray_idx as f64).to_radians();
            (
                lat + (global_range_m * rad.sin()) / lat_to_m,
                lon + (global_range_m * rad.cos()) / lon_to_m,
            )
        };

        // Builds one ray's terrain (and land-cover) profile. `None` means any sample is missing
        // or a fallback, or the scan was cancelled; the ray is then counted as unavailable
        // rather than scored from guessed data. Complete P.1812 keeps clutter separate from the
        // profile; every other model sees clutter added into the elevations.
        let build_ray = |site: usize,
                         origin: &SiteOrigin,
                         ray_idx: usize,
                         prepared: Option<&crate::engine::terrain::PreparedTerrain>|
         -> Option<RayData> {
            let complete_model = propagation.model
                == crate::engine::propagation::PropagationModel::ItuRP1812Complete;
            let (hlat, hlon) = ray_end(origin.lat, origin.lon, ray_idx);
            let samples = crate::engine::download_tracker::with_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::SiteFinder,
                || {
                    sample_profile_with_prepared(
                        &tm,
                        prepared,
                        origin.lat,
                        origin.lon,
                        hlat,
                        hlon,
                        PROFILE_POINTS,
                        &cancel_flag,
                        version,
                    )
                },
            );
            if samples.len() < 2
                || samples.iter().any(|sample| {
                    sample.source == crate::engine::terrain::ElevationSource::Fallback
                        || !sample.elevation_m.is_finite()
                })
            {
                return None;
            }
            let mut profile: Vec<f64> = samples
                .into_iter()
                .map(|sample| sample.elevation_m)
                .collect();
            if let Some(elev) = origin.elev_override {
                profile[0] = elev;
            }
            let mut clutter = Vec::new();
            let mut classes = Vec::new();
            if let Some((lcm, lcc)) = &land_cover {
                classes = sample_land_cover_classes(
                    lcm,
                    lc_snapshot.as_ref(),
                    None,
                    origin.lat,
                    origin.lon,
                    hlat,
                    hlon,
                    profile.len(),
                    &cancel_flag,
                    version,
                )?;
                if classes.len() == profile.len() && !classes.contains(&0) {
                    clutter = classes.iter().map(|&c| lcc.clutter_height(c)).collect();
                    if origin.on_canopy {
                        // The TX already stands on the canopy top; don't bury it.
                        clutter[0] = 0.0;
                    }
                    if !complete_model {
                        for (elev, clut) in profile.iter_mut().zip(&clutter) {
                            *elev += *clut;
                        }
                    }
                } else {
                    return None;
                }
            }
            if complete_model && clutter.is_empty() {
                clutter.resize(profile.len(), 0.0);
                classes.resize(profile.len(), 0);
            }
            Some(RayData {
                site,
                profile,
                clutter,
                classes,
                hlat,
                hlon,
            })
        };

        let sample_origin = |lat: f64,
                             lon: f64,
                             prepared: Option<&crate::engine::terrain::PreparedTerrain>|
         -> SiteOrigin {
            crate::engine::download_tracker::with_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::SiteFinder,
                || {
                    sample_site_origin(
                        sample_mode,
                        lat,
                        lon,
                        sf_res,
                        lat_to_m,
                        lon_to_m,
                        &tm,
                        prepared,
                        &lcm,
                        lc_snapshot.as_ref(),
                        target_acquisition.as_ref(),
                        &lcc,
                        Some(&cancel_flag),
                        version,
                    )
                },
            )
        };

        // Freeze the exact sampled origin before any rays or target paths.
        // A second highest-point lookup could move to a different pixel.
        let mut screened_origins = std::collections::HashMap::new();
        if let Some(rules) = &placement
            && let Some(report) = assumptions.as_mut().and_then(|s| s.placement.as_mut())
        {
            test_points.retain(|&(lat, lon)| {
                if cancelled() {
                    return false;
                }
                let origin = sample_origin(lat, lon, None);
                let site = SiteFacts::new(origin.lat, origin.lon, height);
                let decision = rules.evaluate(&rules.terrain_facts(site, &tm));
                let decision =
                    if decision.accepted() && origin.published(sample_mode, &tm, None).is_none() {
                        PlacementDecision::NeedsReview(vec!["origin terrain unavailable"])
                    } else {
                        decision
                    };
                if report.record(decision) {
                    screened_origins.insert((lat.to_bits(), lon.to_bits()), origin);
                    true
                } else {
                    false
                }
            });
            if cancelled() {
                return;
            }
        }
        let total_points = test_points.len();
        if total_points == 0 {
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: publication
                        .as_mut()
                        .and_then(|view| view.snapshot(&[], &cancel_flag, version)),
                    assumptions,
                    results: Vec::new(),
                    evaluated_cells: 0,
                    total_cells: 0,
                    is_finished: true,
                    phase: None,
                },
            );
            wake.notify();
            return;
        }
        let site_origin =
            |lat: f64, lon: f64, prepared: Option<&crate::engine::terrain::PreparedTerrain>| {
                screened_origins
                    .get(&(lat.to_bits(), lon.to_bits()))
                    .copied()
                    .unwrap_or_else(|| sample_origin(lat, lon, prepared))
            };
        if let Some(target_config) = target_config {
            let Some(outcome) = evaluate_target_points_scan(TargetPointsScanParams {
                test_points: &test_points,
                sf_res,
                frequency_mhz,
                thresholds_db: [snr_good, snr_fair, snr_marg],
                tm: &tm,
                lcm: &lcm,
                lc_snapshot: lc_snapshot.as_ref(),
                target_acquisition: target_acquisition.as_ref(),
                lcc: &lcc,
                use_land_cover_clutter,
                sample_mode,
                noise_model: noise_model.as_ref(),
                radio: &radio,
                propagation: &propagation,
                target_config: &target_config,
                execution_pool: execution_pool.as_deref(),
                cancel_flag: &cancel_flag,
                version,
                tx: &tx,
                wake: &wake,
                publication: publication.as_mut(),
                compact_target_area: compact_target_area.is_some(),
                site_origin: &site_origin,
            }) else {
                return;
            };
            let mut all_results = outcome.results;
            if let Some(snapshot) = &mut assumptions {
                snapshot.data_availability = format!(
                    "{} of {} candidates qualified across {} target(s); {} below minimum fade margin; {} omitted due to unavailable target path data; terrain providers captured at start; elevations are virtual model inputs, not surveyed locations.",
                    all_results.len(),
                    total_points,
                    target_config.targets.len(),
                    outcome.excluded_below_min,
                    outcome.excluded_unavailable,
                );
                if noise_model
                    .as_ref()
                    .is_some_and(|model| model.config.atmospheric.is_some())
                {
                    let receivers = match target_config.direction {
                        SiteTargetDirection::Downlink => "at each target",
                        SiteTargetDirection::Uplink => "at each candidate site",
                        SiteTargetDirection::TwoWay => "at both endpoints",
                    };
                    snapshot.data_availability.push_str(&format!(" Requested atmospheric noise is evaluated {receivers}; unavailable components, including frequencies outside 20..30 MHz, omit candidates."));
                }
                if target_acquisition
                    .as_ref()
                    .is_some_and(|acquisition| acquisition.limit_reached.load(Ordering::Relaxed))
                {
                    snapshot.data_availability.push_str(&format!(" The scan reached its {MAX_TARGET_LAND_COVER_DEGREES}-degree limit for missing land-cover requests. Narrow the search or prepare the remaining target paths separately."));
                }
            }
            if let Some(snapshot) = &assumptions {
                apply_cluster_suppression_cancellable(
                    &mut all_results,
                    snapshot.cluster_radius,
                    snapshot.cluster_jealousy,
                    Some((&cancel_flag, version)),
                );
            }
            if cancel_flag.load(Ordering::Relaxed) != version {
                return;
            }
            let refinement_seeds = top_site_results(
                all_results
                    .iter()
                    .take_while(|_| cancel_flag.load(Ordering::Relaxed) == version),
                10,
            );
            if cancel_flag.load(Ordering::Relaxed) != version {
                return;
            }
            send_site_update(
                &tx,
                SiteFinderUpdate {
                    refinement_seeds,
                    snapshot: publication.as_mut().and_then(|view| {
                        view.final_snapshot(
                            &all_results,
                            &cancel_flag,
                            version,
                            assumptions.as_ref().map(|snapshot| {
                                crate::site_export::SiteScoreDisplay {
                                    radius: snapshot.cluster_radius,
                                    jealousy: snapshot.cluster_jealousy,
                                }
                            }),
                        )
                    }),
                    results: all_results,
                    assumptions: assumptions.take(),
                    evaluated_cells: total_points,
                    total_cells: total_points,
                    is_finished: true,
                    phase: None,
                },
            );
            wake.notify();
            return;
        }

        if fast || gpu_opt.is_some() {
            #[cfg(test)]
            let fast_test_execution = publication
                .as_ref()
                .and_then(|view| view.fast_test_execution.clone());
            #[cfg(test)]
            let is_test_execution = fast_test_execution.is_some();
            #[cfg(not(test))]
            let is_test_execution = false;
            let discover_hardware = fast;
            #[cfg(test)]
            let discover_hardware = discover_hardware && fast_test_execution.is_none();
            let mut adapter_notes = Vec::new();
            let adapters = if discover_hardware && cancel_flag.load(Ordering::Relaxed) == version {
                let discovered =
                    site_fast::try_backend(|| Some(GpuEngine::cached_hardware_adapters()));
                if discovered.is_none() {
                    adapter_notes.push("GPU discovery or initialization failed; matching CPU approximation remains active.".into());
                }
                discovered.unwrap_or_default().into_iter().filter_map(|(identity, engine)| {
                    if engine.is_none() { adapter_notes.push(format!("Unavailable physical GPU: {identity}; matching CPU approximation remains active.")); }
                    engine
                }).collect::<Vec<_>>()
            } else if fast {
                Vec::new()
            } else {
                gpu_opt.iter().cloned().collect()
            };
            #[cfg(test)]
            let adapters = fast_test_execution
                .as_ref()
                .map_or(adapters, |execution| execution.adapters.clone());
            let scan_terrain = prepare_terrain_for_candidates(
                &tm,
                &test_points,
                &[],
                global_range_m + sf_res,
                &cancel_flag,
                version,
            );
            if cancel_flag.load(Ordering::Relaxed) != version {
                return;
            }
            let failures: Vec<_> = adapters
                .iter()
                .map(|_| std::sync::atomic::AtomicBool::new(false))
                .collect();
            let device_sites: Vec<_> = adapters
                .iter()
                .map(|_| std::sync::atomic::AtomicUsize::new(0))
                .collect();
            let cpu_sites = std::sync::atomic::AtomicUsize::new(0);
            let fallback_sites = std::sync::atomic::AtomicUsize::new(0);
            struct PreparedFastBatch {
                origins: Vec<SiteOrigin>,
                published_origins: Vec<Option<EvaluatedSiteOrigin>>,
                valid: Vec<RayData>,
                flat_profiles: Vec<f32>,
                cap: usize,
                chunk_len: usize,
            }
            let prepare_fast_batch = |chunk: &[(f64, f64)]| -> Option<PreparedFastBatch> {
                if cancel_flag.load(Ordering::Relaxed) != version {
                    return None;
                }
                let batch_terrain = if scan_terrain.is_none() {
                    prepare_terrain_for_candidates(
                        &tm,
                        chunk,
                        &[],
                        global_range_m + sf_res,
                        &cancel_flag,
                        version,
                    )
                } else {
                    None
                };
                if cancel_flag.load(Ordering::Relaxed) != version {
                    return None;
                }
                let active_terrain = scan_terrain.as_ref().or(batch_terrain.as_ref());
                let origins: Vec<SiteOrigin> = in_parallel_pool(execution_pool.as_deref(), || {
                    chunk
                        .par_iter()
                        .map(|&(lat, lon)| site_origin(lat, lon, active_terrain))
                        .collect()
                });
                let per_site_terrain: Vec<Option<crate::engine::terrain::PreparedTerrain>> =
                    if active_terrain.is_none() && chunk.len() > 1 {
                        in_parallel_pool(execution_pool.as_deref(), || {
                            origins
                                .par_iter()
                                .map(|origin| {
                                    prepare_terrain_for_candidates(
                                        &tm,
                                        &[(origin.lat, origin.lon)],
                                        &[],
                                        global_range_m,
                                        &cancel_flag,
                                        version,
                                    )
                                })
                                .collect()
                        })
                    } else {
                        Vec::new()
                    };
                if cancel_flag.load(Ordering::Relaxed) != version {
                    return None;
                }

                // Generate every ray profile for the whole chunk in one parallel pass.
                let rays: Vec<Option<RayData>> =
                    in_parallel_pool(execution_pool.as_deref(), || {
                        (0..chunk.len() * NUM_RAYS)
                            .into_par_iter()
                            .map(|job| {
                                let si = job / NUM_RAYS;
                                let ray_idx = job % NUM_RAYS;
                                let ray_terrain = active_terrain
                                    .or_else(|| per_site_terrain.get(si).and_then(Option::as_ref));
                                build_ray(si, &origins[si], ray_idx, ray_terrain)
                            })
                            .collect()
                    });
                let published_origins: Vec<_> = origins
                    .iter()
                    .enumerate()
                    .map(|(si, origin)| {
                        let origin_terrain = active_terrain
                            .or_else(|| per_site_terrain.get(si).and_then(Option::as_ref));
                        origin.published(sample_mode, &tm, origin_terrain)
                    })
                    .collect();
                drop(per_site_terrain);
                drop(batch_terrain);

                if cancel_flag.load(Ordering::Relaxed) != version {
                    return None;
                }

                let valid: Vec<RayData> = rays.into_iter().flatten().collect();
                let cap = valid.iter().map(|r| r.profile.len()).max().unwrap_or(0);
                let mut flat_profiles = Vec::new();
                if !valid.is_empty() {
                    // Rays are packed as [step_m, n, profile[cap], clutter[cap]] in the layout
                    // `site_fast::calculate_radial` and the shader share; results come back as
                    // `cap - 1` losses per ray (`rings`), indexed `vi * rings + (i - 1)`.
                    let stride = 2 * cap + 2;
                    flat_profiles.reserve(valid.len() * stride);
                    for ray in &valid {
                        let step_m = global_range_m / (ray.profile.len() - 1) as f64;
                        flat_profiles.push(step_m as f32);
                        flat_profiles.push(ray.profile.len() as f32);
                        flat_profiles.extend(ray.profile.iter().map(|&v| v as f32));
                        flat_profiles.resize(flat_profiles.len() + (cap - ray.profile.len()), 0.0);
                        // Clutter slots: the kernel subtracts these at the endpoints
                        // so antennas stand on the ground, not on the canopy.
                        if ray.clutter.is_empty() {
                            flat_profiles.resize(flat_profiles.len() + cap, 0.0);
                        } else {
                            flat_profiles.extend(ray.clutter.iter().map(|&v| v as f32));
                            flat_profiles
                                .resize(flat_profiles.len() + (cap - ray.clutter.len()), 0.0);
                        }
                    }
                }
                Some(PreparedFastBatch {
                    origins,
                    published_origins,
                    valid,
                    flat_profiles,
                    cap,
                    chunk_len: chunk.len(),
                })
            };
            let finish_fast_batch = |chunk: &[(f64, f64)],
                                     prepared: PreparedFastBatch,
                                     gpu: Option<&GpuEngine>,
                                     device_failed: &std::sync::atomic::AtomicBool|
             -> Option<Vec<SiteFinderResult>> {
                if cancel_flag.load(Ordering::Relaxed) != version {
                    return None;
                }
                let PreparedFastBatch {
                    origins,
                    published_origins,
                    valid,
                    flat_profiles,
                    cap,
                    chunk_len,
                } = prepared;
                // Start every site as entirely unavailable so a site with no valid rays (or an
                // early return) reports that, not a perfect empty score.
                let mut tallies: Vec<_> = (0..chunk_len)
                    .map(|_| Tally {
                        unavailable: (NUM_RAYS * (PROFILE_POINTS - 1)) as u32,
                        ..Default::default()
                    })
                    .collect();

                if !valid.is_empty() {
                    let stride = 2 * cap + 2;
                    let gpu_params = crate::engine::gpu::ProfileParams {
                        freq_mhz: frequency_mhz as f32,
                        tx_height_m: tx_height_m as f32,
                        rx_height_m: rx_height_m as f32,
                        step_m: 0.0,
                        points_per_profile: cap as u32,
                        num_profiles: 0,
                        _padding: [0; 2],
                    };

                    let rings = cap - 1;

                    let approximate_cpu = || {
                        in_parallel_pool(execution_pool.as_deref(), || {
                            site_fast::calculate_radial(
                                gpu_params,
                                &flat_profiles,
                                Some((&cancel_flag, version)),
                            )
                            .unwrap_or_default()
                        })
                    };
                    let device_results = || {
                        gpu.and_then(|gpu| {
                            site_fast::try_backend(|| {
                                #[cfg(test)]
                                if let Some(panic) = fast_test_execution
                                    .as_ref()
                                    .and_then(|execution| execution.dispatch_failure)
                                {
                                    if panic {
                                        panic!("Injected private GPU dispatch panic");
                                    }
                                    return None;
                                }
                                gpu.try_calculate_propagation_radial(gpu_params, &flat_profiles)
                            })
                        })
                        .filter(|results| {
                            results.len() == valid.len() * rings
                                && results.iter().all(|loss| loss.is_finite())
                        })
                    };
                    let pl_results = if fast {
                        site_fast::retry_fast_batch(
                            || {
                                let result = device_results();
                                if gpu.is_some() && result.is_none() {
                                    device_failed.store(true, Ordering::Relaxed);
                                }
                                result
                            },
                            approximate_cpu,
                        )
                    } else {
                        device_results()?
                    };
                    if pl_results.len() != valid.len() * rings {
                        return None;
                    }

                    let mut site_rays: Vec<Vec<usize>> = vec![Vec::new(); chunk_len];
                    for (vi, r) in valid.iter().enumerate() {
                        site_rays[r.site].push(vi);
                    }

                    tallies = in_parallel_pool(execution_pool.as_deref(), || {
                        site_rays
                            .par_iter()
                            .enumerate()
                            .map(|(si, vis)| {
                                let (lat, lon) = (origins[si].lat, origins[si].lon);
                                let site_noise_floor = noise_model.as_ref().map_or(
                                    radio.receiver.rx_sensitivity_dbm,
                                    |model| {
                                        model.noise_floor_dbm(
                                            lat,
                                            lon,
                                            frequency_mhz,
                                            Some(&cancel_flag),
                                            version,
                                        )
                                    },
                                );
                                let mut t = Tally {
                                    unavailable: ((NUM_RAYS - vis.len()) * (PROFILE_POINTS - 1))
                                        as u32,
                                    ..Default::default()
                                };
                                for &vi in vis {
                                    let ray = &valid[vi];
                                    let has_clutter = !ray.clutter.is_empty();
                                    let tx_pen = if has_clutter {
                                        score_ctx.clutter_penalty(
                                            tx_height_m,
                                            ray.clutter[0],
                                            ray.classes[0],
                                        )
                                    } else {
                                        0.0
                                    };
                                    let step_m = global_range_m / (ray.profile.len() - 1) as f64;
                                    let mut coast_dists = [0.0; PROFILE_POINTS];
                                    let ray_has_water = if score_ctx.coastline_attenuation {
                                        compute_ray_coastline_distances(
                                            &ray.profile,
                                            &ray.classes,
                                            step_m,
                                            &mut coast_dists,
                                        )
                                    } else {
                                        false
                                    };
                                    let mut boundary_cpu_losses = None;
                                    for i in 1..ray.profile.len() {
                                        if cancel_flag.load(Ordering::Relaxed) != version {
                                            return t;
                                        }
                                        let ratio = i as f64 / (ray.profile.len() - 1) as f64;
                                        let pt_lat = lat + (ray.hlat - lat) * ratio;
                                        let pt_lon = lon + (ray.hlon - lon) * ratio;
                                        if score_ctx.is_covered(pt_lat, pt_lon) {
                                            continue;
                                        }
                                        let mut pl = pl_results[vi * rings + (i - 1)] as f64;
                                        if has_directional {
                                            let elevation = crate::graph::models::ray_elevation_deg(
                                                ray.profile[0]
                                                    + (tx_height_m
                                                        - ray
                                                            .clutter
                                                            .first()
                                                            .copied()
                                                            .unwrap_or(0.0))
                                                    .max(1.0),
                                                ray.profile[i]
                                                    + (rx_height_m
                                                        - ray
                                                            .clutter
                                                            .get(i)
                                                            .copied()
                                                            .unwrap_or(0.0))
                                                    .max(1.0),
                                                step_m * i as f64,
                                            );
                                            let bearing = crate::graph::models::bearing_deg(
                                                lat, lon, pt_lat, pt_lon,
                                            );
                                            pl -= radio.directional_offset_db(bearing, elevation);
                                        }
                                        if !pl.is_finite() {
                                            t.unavailable += 1;
                                            continue;
                                        }
                                        pl += tx_pen;
                                        if has_clutter {
                                            pl += score_ctx.clutter_penalty(
                                                rx_height_m,
                                                ray.clutter[i],
                                                ray.classes[i],
                                            );
                                        }
                                        // Canonical f32 CPU classification near grade boundaries prevents
                                        // tiny GPU transcendental differences from changing candidate scores.
                                        let snr =
                                            eirp - pl + ant_gain - sys_loss - site_noise_floor;
                                        if fast && gpu.is_some() {
                                            let raw = pl_results[vi * rings + i - 1];
                                            let canonical = site_fast::stabilize_grade_loss(
                                                raw,
                                                snr,
                                                [snr_good, snr_fair, snr_marg],
                                                || {
                                                    boundary_cpu_losses
                                                        .get_or_insert_with(|| {
                                                            site_fast::calculate_radial(
                                                                gpu_params,
                                                                &flat_profiles[vi * stride
                                                                    ..(vi + 1) * stride],
                                                                Some((&cancel_flag, version)),
                                                            )
                                                            .unwrap_or_default()
                                                        })
                                                        .get(i - 1)
                                                        .copied()
                                                },
                                            );
                                            let Some(canonical) = canonical else {
                                                t.unavailable += 1;
                                                continue;
                                            };
                                            pl += canonical as f64 - raw as f64;
                                        }
                                        let is_water = if score_ctx.coastline_attenuation {
                                            ray_has_water
                                                && (coast_dists[i] > 0.0
                                                    || is_water_sample(
                                                        ray.classes.get(i).copied(),
                                                        ray.profile[i],
                                                    ))
                                        } else {
                                            is_water_sample(
                                                ray.classes.get(i).copied(),
                                                ray.profile[i],
                                            )
                                        };
                                        let weight =
                                            score_ctx.sample_water_weight(is_water, coast_dists[i]);
                                        // Annular sector: radius * radial step * one degree.
                                        let sample_area_m2 = (i as f64)
                                            * step_m
                                            * step_m
                                            * (std::f64::consts::TAU / 360.0);
                                        score_ctx.tally_path_loss(
                                            pl,
                                            pt_lat,
                                            pt_lon,
                                            sample_area_m2,
                                            weight,
                                            site_noise_floor,
                                            &mut t,
                                        );
                                    }
                                }
                                if let Some(mgr) = pop_mgr_ref
                                    && mgr.has_loaded_data()
                                {
                                    let pop_good =
                                        mgr.sum_population_from_area_weighted_samples(&t.good_pts);
                                    let pop_fair =
                                        mgr.sum_population_from_area_weighted_samples(&t.fair_pts);
                                    let pop_marg =
                                        mgr.sum_population_from_area_weighted_samples(&t.marg_pts);
                                    let pop_score =
                                        pop_good * 1.0 + pop_fair * 0.5 + pop_marg * 0.1;
                                    t.calculation.population = Some([pop_good, pop_fair, pop_marg]);
                                    // Population dominates; the area score only breaks ties.
                                    t.score = pop_score + 0.001 * t.score;
                                }
                                t
                            })
                            .collect()
                    });
                }

                let results = tallies
                    .into_iter()
                    .zip(published_origins)
                    .enumerate()
                    .map(|(si, (tally, published_origin))| {
                        let (lat, lon) = chunk[si];
                        let mut result = tally.into_result(lat, lon, sf_res);
                        result.evaluated_origin = published_origin;
                        result
                    })
                    .collect();
                (cancel_flag.load(Ordering::Relaxed) == version).then_some(results)
            };
            let evaluate_batch = |chunk: &[(f64, f64)],
                                  gpu: Option<&GpuEngine>,
                                  device_failed: &std::sync::atomic::AtomicBool|
             -> Option<Vec<SiteFinderResult>> {
                let prepared = prepare_fast_batch(chunk)?;
                finish_fast_batch(chunk, prepared, gpu, device_failed)
            };
            let cpu_lane = true;
            #[cfg(test)]
            let cpu_lane = cpu_lane
                && fast_test_execution
                    .as_ref()
                    .is_none_or(|execution| execution.cpu_lane);
            let (cpu_batch, gpu_batch) = if adapters.is_empty() {
                (16.min(total_points.max(1)), 32)
            } else if total_points >= 64 {
                (8, 32)
            } else {
                (1, 8)
            };
            // One batch size per lane. Legacy GPU path uses one lane of 32.
            let sizes = if fast {
                cpu_lane
                    .then_some(cpu_batch)
                    .into_iter()
                    .chain(std::iter::repeat_n(gpu_batch, adapters.len()))
                    .collect::<Vec<_>>()
            } else {
                vec![32]
            };
            let cpu_failure = std::sync::atomic::AtomicBool::new(false);
            let mut publish_batch = |(_start, results): (usize, Vec<SiteFinderResult>)| {
                evaluated += results.len();
                pending.extend(results.iter().cloned());
                all_results.extend(results);
                if last_send.elapsed() >= Duration::from_millis(200) || evaluated == total_points {
                    send_site_update(
                        &tx,
                        SiteFinderUpdate {
                            refinement_seeds: Vec::new(),
                            snapshot: publication.as_mut().and_then(|view| {
                                view.snapshot(&all_results, &cancel_flag, version)
                            }),
                            assumptions: None,
                            results: std::mem::take(&mut pending),
                            evaluated_cells: evaluated,
                            total_cells: total_points,
                            is_finished: false,
                            phase: None,
                        },
                    );
                    wake.notify();
                    last_send = Instant::now();
                }
            };
            let complete = if fast && !adapters.is_empty() && total_points >= gpu_batch * 2 {
                let next = std::sync::atomic::AtomicUsize::new(0);
                let mut ok = true;
                std::thread::scope(|scope| {
                    let (result_tx, result_rx) = std::sync::mpsc::sync_channel::<
                        Option<(usize, Vec<SiteFinderResult>)>,
                    >(sizes.len().max(1));
                    if cpu_lane {
                        let tx_cpu = result_tx.clone();
                        let next_ref = &next;
                        let cancel_ref = &cancel_flag;
                        let cpu_fail_ref = &cpu_failure;
                        let cpu_sites_ref = &cpu_sites;
                        let test_points_ref = &test_points;
                        let evaluate_ref = &evaluate_batch;
                        scope.spawn(move || {
                            while cancel_ref.load(Ordering::Relaxed) == version {
                                let start = next_ref.fetch_add(cpu_batch, Ordering::Relaxed);
                                if start >= total_points {
                                    break;
                                }
                                let range = start..total_points.min(start + cpu_batch);
                                let len = range.len();
                                let res = site_fast::try_backend(|| {
                                    evaluate_ref(
                                        &test_points_ref[range.clone()],
                                        None,
                                        cpu_fail_ref,
                                    )
                                })
                                .map(|results| {
                                    cpu_sites_ref.fetch_add(len, Ordering::Relaxed);
                                    (range.start, results)
                                });
                                if cancel_ref.load(Ordering::Relaxed) != version {
                                    break;
                                }
                                if tx_cpu.send(res).is_err() {
                                    break;
                                }
                            }
                        });
                    }
                    for (dev_idx, adapter) in adapters.iter().enumerate() {
                        let (prep_tx, prep_rx) = std::sync::mpsc::sync_channel::<
                            Option<(std::ops::Range<usize>, PreparedFastBatch)>,
                        >(1);
                        let next_ref = &next;
                        let cancel_ref = &cancel_flag;
                        let test_points_ref = &test_points;
                        let prepare_ref = &prepare_fast_batch;
                        scope.spawn(move || {
                            while cancel_ref.load(Ordering::Relaxed) == version {
                                let start = next_ref.fetch_add(gpu_batch, Ordering::Relaxed);
                                if start >= total_points {
                                    break;
                                }
                                let range = start..total_points.min(start + gpu_batch);
                                let prepared = site_fast::try_backend(|| {
                                    prepare_ref(&test_points_ref[range.clone()])
                                });
                                if cancel_ref.load(Ordering::Relaxed) != version {
                                    break;
                                }
                                if prep_tx.send(prepared.map(|p| (range, p))).is_err() {
                                    break;
                                }
                            }
                        });
                        let tx_gpu = result_tx.clone();
                        let cancel_ref = &cancel_flag;
                        let test_points_ref = &test_points;
                        let finish_ref = &finish_fast_batch;
                        let failed_ref = &failures[dev_idx];
                        let dev_sites_ref = &device_sites[dev_idx];
                        let fb_sites_ref = &fallback_sites;
                        let adapter_ref = adapter.as_ref();
                        scope.spawn(move || {
                            for item in prep_rx {
                                if cancel_ref.load(Ordering::Relaxed) != version {
                                    break;
                                }
                                let res = item.and_then(|(range, prepared)| {
                                    let len = range.len();
                                    let gpu_active = (!failed_ref.load(Ordering::Relaxed))
                                        .then_some(adapter_ref);
                                    let results = site_fast::try_backend(|| {
                                        finish_ref(
                                            &test_points_ref[range.clone()],
                                            prepared,
                                            gpu_active,
                                            failed_ref,
                                        )
                                    })?;
                                    if gpu_active.is_some() && !failed_ref.load(Ordering::Relaxed) {
                                        dev_sites_ref.fetch_add(len, Ordering::Relaxed);
                                    } else {
                                        fb_sites_ref.fetch_add(len, Ordering::Relaxed);
                                    }
                                    Some((range.start, results))
                                });
                                if cancel_ref.load(Ordering::Relaxed) != version {
                                    break;
                                }
                                if tx_gpu.send(res).is_err() {
                                    break;
                                }
                            }
                        });
                    }
                    drop(result_tx);
                    for batch in result_rx {
                        if cancel_flag.load(Ordering::Relaxed) != version {
                            ok = false;
                            continue;
                        }
                        if let Some(batch) = batch {
                            publish_batch(batch);
                        } else {
                            ok = false;
                        }
                    }
                });
                ok && cancel_flag.load(Ordering::Relaxed) == version
            } else {
                site_fast::run_batches(
                    total_points,
                    &sizes,
                    &cancel_flag,
                    version,
                    |lane, range| {
                        let device = if fast && cpu_lane {
                            lane.checked_sub(1)
                        } else {
                            Some(lane)
                        };
                        let failed = device.map_or(&cpu_failure, |index| &failures[index]);
                        let gpu = device
                            .filter(|_| !failed.load(Ordering::Relaxed))
                            .map(|index| adapters[index].as_ref());
                        evaluate_batch(&test_points[range.clone()], gpu, failed).map(|results| {
                            if gpu.is_some() && !failed.load(Ordering::Relaxed) {
                                device_sites[device.unwrap()]
                                    .fetch_add(range.len(), Ordering::Relaxed);
                            } else if device.is_some() {
                                fallback_sites.fetch_add(range.len(), Ordering::Relaxed);
                            } else {
                                cpu_sites.fetch_add(range.len(), Ordering::Relaxed);
                            }
                            (range.start, results)
                        })
                    },
                    publish_batch,
                )
            };
            if cancel_flag.load(Ordering::Relaxed) != version {
                return;
            }
            if fast
                && !is_test_execution
                && failures.iter().any(|failed| failed.load(Ordering::Relaxed))
            {
                GpuEngine::invalidate_cached_hardware_adapters();
            }
            if fast && let Some(snapshot) = &mut assumptions {
                let devices = adapters
                    .iter()
                    .zip(&failures)
                    .zip(&device_sites)
                    .map(|((gpu, failed), sites)| {
                        format!(
                            "{} ({} candidates){}",
                            gpu.identity(),
                            sites.load(Ordering::Relaxed),
                            if failed.load(Ordering::Relaxed) {
                                " (failed; identical CPU approximation retried)"
                            } else {
                                ""
                            }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                snapshot.data_availability.push_str(&format!(" Fast v1 approximation: {} candidates on the shared {}-worker CPU pool; {} candidates retried or evaluated on CPU after GPU failure; {} initialized physical GPUs: {}. {}",cpu_sites.load(Ordering::Relaxed),execution_pool.as_ref().map_or_else(rayon::current_num_threads,|pool|pool.current_num_threads()),fallback_sites.load(Ordering::Relaxed), adapters.len(), if devices.is_empty() { "none" } else { &devices },adapter_notes.join(" ")));
            }
            if !complete {
                send_site_update(
                    &tx,
                    SiteFinderUpdate {
                        refinement_seeds: Vec::new(),
                        snapshot: publication
                            .as_mut()
                            .and_then(|view| view.snapshot(&all_results, &cancel_flag, version)),
                        assumptions,
                        results: all_results,
                        evaluated_cells: evaluated,
                        total_cells: total_points,
                        is_finished: true,
                        phase: Some(SiteFinderPhase::Failed(
                            "Propagation batch failed; partial candidates were retained.".into(),
                        )),
                    },
                );
                wake.notify();
                return;
            }
        } else {
            // CPU path: parallelize across all (candidate, ray) jobs in each chunk
            // so Rayon work-steals without per-candidate barriers while preserving order.
            let scan_terrain = prepare_terrain_for_candidates(
                &tm,
                &test_points,
                &[],
                global_range_m + sf_res,
                &cancel_flag,
                version,
            );
            if cancel_flag.load(Ordering::Relaxed) != version {
                return;
            }
            for chunk in test_points.chunks(16) {
                if cancel_flag.load(Ordering::Relaxed) != version {
                    return;
                }
                let batch_terrain = if scan_terrain.is_none() {
                    prepare_terrain_for_candidates(
                        &tm,
                        chunk,
                        &[],
                        global_range_m + sf_res,
                        &cancel_flag,
                        version,
                    )
                } else {
                    None
                };
                if cancel_flag.load(Ordering::Relaxed) != version {
                    return;
                }
                let chunk_results: Option<Vec<SiteFinderResult>> = in_parallel_pool(
                    execution_pool.as_deref(),
                    || {
                        chunk
                            .par_iter()
                            .map(|&(lat, lon)| -> Option<SiteFinderResult> {
                                if cancel_flag.load(Ordering::Relaxed) != version {
                                    return None;
                                }
                                let cand_terrain =
                                    if scan_terrain.is_none() && batch_terrain.is_none() {
                                        prepare_terrain_for_candidates(
                                            &tm,
                                            &[(lat, lon)],
                                            &[],
                                            global_range_m + sf_res,
                                            &cancel_flag,
                                            version,
                                        )
                                    } else {
                                        None
                                    };
                                let active_terrain = scan_terrain
                                    .as_ref()
                                    .or(batch_terrain.as_ref())
                                    .or(cand_terrain.as_ref());

                                let origin = site_origin(lat, lon, active_terrain);
                                let (o_lat, o_lon) = (origin.lat, origin.lon);
                                let site_noise_floor = noise_model.as_ref().map_or(
                                    radio.receiver.rx_sensitivity_dbm,
                                    |model| {
                                        model.noise_floor_dbm(
                                            o_lat,
                                            o_lon,
                                            frequency_mhz,
                                            Some(&cancel_flag),
                                            version,
                                        )
                                    },
                                );
                                let mut tally = (0..NUM_RAYS)
                                    .into_par_iter()
                                    .map(|ray_idx| {
                                        let mut t = Tally::default();
                                        if cancel_flag.load(Ordering::Relaxed) != version {
                                            return t;
                                        }
                                        let Some(ray) =
                                            build_ray(0, &origin, ray_idx, active_terrain)
                                        else {
                                            t.unavailable += (PROFILE_POINTS - 1) as u32;
                                            return t;
                                        };
                                        let profile = &ray.profile;
                                        let step_m = global_range_m / (profile.len() - 1) as f64;
                                        let has_clutter = !ray.clutter.is_empty();
                                        let mut coast_dists = [0.0; PROFILE_POINTS];
                                        let ray_has_water = if score_ctx.coastline_attenuation {
                                            compute_ray_coastline_distances(
                                                profile,
                                                &ray.classes,
                                                step_m,
                                                &mut coast_dists,
                                            )
                                        } else {
                                            false
                                        };
                                        // CPU convention (matches the coverage engine): endpoint
                                        // clutter shrinks the effective antenna height above the
                                        // clutter-topped profile, plus a canopy attenuation penalty.
                                        let tx_clut =
                                            if has_clutter { ray.clutter[0] } else { 0.0 };
                                        let tx_agl = radio.transmitter.height_agl_over(tx_clut);
                                        let tx_h_val = (tx_agl - tx_clut).max(1.0);
                                        let tx_pen = if has_clutter {
                                            score_ctx.clutter_penalty(
                                                tx_agl,
                                                tx_clut,
                                                ray.classes[0],
                                            )
                                        } else {
                                            0.0
                                        };
                                        let complete_model = propagation.model
                                            == crate::engine::propagation::PropagationModel::ItuRP1812Complete;
                                        for i in 1..profile.len() {
                                            let ratio = i as f64 / (profile.len() - 1) as f64;
                                            let pt_lat = o_lat + (ray.hlat - o_lat) * ratio;
                                            let pt_lon = o_lon + (ray.hlon - o_lon) * ratio;
                                            if score_ctx.is_covered(pt_lat, pt_lon) {
                                                continue;
                                            }
                                            let rx_clut =
                                                if has_clutter { ray.clutter[i] } else { 0.0 };
                                            let rx_agl = radio.receiver.height_agl_over(rx_clut);
                                            let rx_h_val = (rx_agl - rx_clut).max(1.0);
                                            let pl_res = crate::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
                                                &propagation, frequency_mhz,
                                                tx_h_val,
                                                rx_h_val,
                                                step_m,
                                                &profile[0..=i],
                                                crate::engine::propagation::TerminalContext {
                                                    receiver_at_start: false,
                                                    endpoints: Some([(o_lat, o_lon), (pt_lat, pt_lon)]),
                                                    clutter_profile: ray.clutter.get(..=i),
                                                    tx_height_agl_m: tx_agl,
                                                    rx_height_agl_m: rx_agl,
                                                    tx_clutter_m: tx_clut,
                                                    rx_clutter_m: rx_clut,
                                                },
                                            );
                                            let directional_offset = if has_directional {
                                                // Elevation angle for the antenna pattern: complete P.1812 uses
                                                // true AGL heights; the others use the clutter-adjusted ones.
                                                let elevation = crate::graph::models::ray_elevation_deg(
                                                    profile[0] + if complete_model { tx_agl } else { tx_h_val },
                                                    profile[i] + if complete_model { rx_agl } else { rx_h_val },
                                                    step_m * i as f64,
                                                );
                                                let bearing = crate::graph::models::bearing_deg(
                                                    o_lat, o_lon, pt_lat, pt_lon,
                                                );
                                                radio.directional_offset_db(bearing, elevation)
                                            } else {
                                                0.0
                                            };
                                            let mut pl = pl_res.path_loss_db - directional_offset;
                                            if !pl.is_finite() {
                                                t.unavailable += 1;
                                                continue;
                                            }
                                            pl += tx_pen;
                                            if has_clutter {
                                                pl += score_ctx.clutter_penalty(
                                                    rx_agl,
                                                    rx_clut,
                                                    ray.classes[i],
                                                );
                                            }
                                            let is_water = if score_ctx.coastline_attenuation {
                                                ray_has_water
                                                    && (coast_dists[i] > 0.0
                                                        || is_water_sample(
                                                            ray.classes.get(i).copied(),
                                                            profile[i],
                                                        ))
                                            } else {
                                                is_water_sample(
                                                    ray.classes.get(i).copied(),
                                                    profile[i],
                                                )
                                            };
                                            let weight = score_ctx
                                                .sample_water_weight(is_water, coast_dists[i]);
                                            let sample_area_m2 = (i as f64)
                                                * step_m
                                                * step_m
                                                * (std::f64::consts::TAU / 360.0);
                                            // Full quality re-samples noise at each receiving point (only
                                            // differs from the site floor with atmospheric noise enabled).
                                            let receiver_floor = noise_model.as_ref().map_or(
                                                site_noise_floor,
                                                |model| {
                                                    model.receiver_noise_floor_dbm(
                                                        (pt_lat, pt_lon),
                                                        frequency_mhz,
                                                        site_noise_floor,
                                                        Some(&cancel_flag),
                                                        version,
                                                    )
                                                },
                                            );
                                            if !receiver_floor.is_finite() {
                                                t.unavailable += 1;
                                                continue;
                                            }
                                            score_ctx.tally_path_loss(
                                                pl,
                                                pt_lat,
                                                pt_lon,
                                                sample_area_m2,
                                                weight,
                                                receiver_floor,
                                                &mut t,
                                            );
                                        }
                                        t
                                    })
                                    .reduce(Tally::default, Tally::merge);

                                if cancel_flag.load(Ordering::Relaxed) != version {
                                    return None;
                                }

                                if let Some(mgr) = pop_mgr_ref
                                    && mgr.has_loaded_data()
                                {
                                    let pop_good = mgr
                                        .sum_population_from_area_weighted_samples(&tally.good_pts);
                                    let pop_fair = mgr
                                        .sum_population_from_area_weighted_samples(&tally.fair_pts);
                                    let pop_marg = mgr
                                        .sum_population_from_area_weighted_samples(&tally.marg_pts);
                                    let pop_score =
                                        pop_good * 1.0 + pop_fair * 0.5 + pop_marg * 0.1;
                                    tally.calculation.population =
                                        Some([pop_good, pop_fair, pop_marg]);
                                    tally.score = pop_score + 0.001 * tally.score;
                                }

                                let mut res = tally.into_result(lat, lon, sf_res);
                                res.evaluated_origin =
                                    origin.published(sample_mode, &tm, active_terrain);
                                Some(res)
                            })
                            .collect()
                    },
                );
                let Some(chunk_results) = chunk_results else {
                    return;
                };
                evaluated += chunk_results.len();
                pending.extend(chunk_results.iter().cloned());
                all_results.extend(chunk_results);

                if last_send.elapsed() >= Duration::from_millis(200) || evaluated == total_points {
                    send_site_update(
                        &tx,
                        SiteFinderUpdate {
                            refinement_seeds: Vec::new(),
                            snapshot: publication.as_mut().and_then(|view| {
                                view.snapshot(&all_results, &cancel_flag, version)
                            }),
                            assumptions: None,
                            results: std::mem::take(&mut pending),
                            evaluated_cells: evaluated,
                            total_cells: total_points,
                            is_finished: false,
                            phase: None,
                        },
                    );
                    wake.notify();
                    last_send = Instant::now();
                }
            }
        }

        if cancel_flag.load(Ordering::Relaxed) != version {
            return;
        }

        if fast {
            // Stream finished ranges immediately so a slow early device cannot
            // retain an unbounded reorder buffer. Restore input order before
            // stable score ranking so device ratios do not change tied leaders.
            let order: std::collections::HashMap<_, _> = test_points
                .iter()
                .enumerate()
                .map(|(index, (lat, lon))| ((lat.to_bits(), lon.to_bits()), index))
                .collect();
            all_results.sort_by_key(|result| order[&(result.lat.to_bits(), result.lon.to_bits())]);
        }
        if let Some(snapshot) = &mut assumptions {
            let unavailable: u64 = all_results
                .iter()
                .map(|result| result.count_unavailable as u64)
                .sum();
            let preparation_notes = std::mem::take(&mut snapshot.data_availability);
            snapshot.data_availability = format!(
                "{} unavailable ray samples; terrain providers captured at start; population data {}loaded; elevations are virtual model inputs, not surveyed locations.",
                unavailable,
                if pop_mgr_ref.is_some_and(|manager| manager.has_loaded_data()) {
                    ""
                } else {
                    "not "
                }
            );
            if preparation_notes.contains("unavailable at capture") || fast {
                snapshot.data_availability.push_str(&preparation_notes);
            }
            if noise_model
                .as_ref()
                .is_some_and(|model| model.config.atmospheric.is_some())
            {
                snapshot.data_availability.push_str(" Requested atmospheric noise is evaluated at each receiving location; unavailable components, including frequencies outside 20..30 MHz, produce unknown samples unless a compatible measurement overrides the modeled floor.");
            }
        }
        if let Some(snapshot) = &assumptions {
            apply_cluster_suppression_cancellable(
                &mut all_results,
                snapshot.cluster_radius,
                snapshot.cluster_jealousy,
                Some((&cancel_flag, version)),
            );
        }
        if cancel_flag.load(Ordering::Relaxed) != version {
            return;
        }

        let refinement_seeds = top_site_results(
            all_results
                .iter()
                .take_while(|_| cancel_flag.load(Ordering::Relaxed) == version),
            10,
        );
        if cancel_flag.load(Ordering::Relaxed) != version {
            return;
        }
        send_site_update(
            &tx,
            SiteFinderUpdate {
                refinement_seeds,
                snapshot: publication.as_mut().and_then(|view| {
                    view.final_snapshot(
                        &all_results,
                        &cancel_flag,
                        version,
                        assumptions
                            .as_ref()
                            .map(|snapshot| crate::site_export::SiteScoreDisplay {
                                radius: snapshot.cluster_radius,
                                jealousy: snapshot.cluster_jealousy,
                            }),
                    )
                }),
                results: all_results,
                assumptions: assumptions.take(),
                evaluated_cells: evaluated,
                total_cells: total_points,
                is_finished: true,
                phase: None,
            },
        );
        wake.notify();
    });
}
