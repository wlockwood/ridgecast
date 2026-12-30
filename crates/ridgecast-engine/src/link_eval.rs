//! Evaluating one radio path end to end.
//!
//! This is the primitive behind a link profile, an antenna-height solve, and a
//! signal-strength reading at a point: sample the terrain between two sites,
//! compose the clutter over it from land cover and any measured LiDAR surface,
//! and run the configured propagation model across the result.
//!
//! It lives at the crate root rather than in `app` because nothing about it is
//! interactive. The desktop application and a headless caller need identical
//! answers, and a second implementation would be a second set of numbers.

use crate::engine::itm_dsm::{PlannedLink, Site, SurfaceContext, SurfacePlan};
use crate::engine::parallel::{LinkProfile, calculate_links_parallel_with_settings};
use crate::engine::terrain::TerrainManager;
use crate::graph::models::ResolvedNodeProfile;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Cache-only compatibility entry point for broad candidate searches. Explicit
/// individual links use `prepare_link_profile` on their existing worker.
pub fn evaluate_link_profile(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    frequency_mhz: f64,
    terrain_manager: &TerrainManager,
    land_cover_manager: &crate::engine::landcover::LandCoverManager,
    land_cover_config: &crate::engine::landcover::LandCoverConfig,
) -> Option<crate::engine::parallel::LinkEvaluation> {
    evaluate_link_profile_with_settings(
        src,
        dst,
        frequency_mhz,
        terrain_manager,
        land_cover_manager,
        land_cover_config,
        &crate::engine::propagation::settings(),
    )
}

/// As [`evaluate_link_profile`], but with explicit propagation settings instead of the
/// process-wide ones, and no cancellation. `None` means the path could not be evaluated.
pub fn evaluate_link_profile_with_settings(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    frequency_mhz: f64,
    terrain_manager: &TerrainManager,
    land_cover_manager: &crate::engine::landcover::LandCoverManager,
    land_cover_config: &crate::engine::landcover::LandCoverConfig,
    propagation: &crate::engine::propagation::PropagationSettings,
) -> Option<crate::engine::parallel::LinkEvaluation> {
    evaluate_link_profile_with_settings_cancellable(
        src,
        dst,
        frequency_mhz,
        terrain_manager,
        land_cover_manager,
        land_cover_config,
        propagation,
        &|| false,
    )
}

/// Cache-only compatibility entry point with cancellation between worker stages.
pub fn evaluate_link_profile_cancellable(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    frequency_mhz: f64,
    terrain_manager: &TerrainManager,
    land_cover_manager: &crate::engine::landcover::LandCoverManager,
    land_cover_config: &crate::engine::landcover::LandCoverConfig,
    canceled: &dyn Fn() -> bool,
) -> Option<crate::engine::parallel::LinkEvaluation> {
    evaluate_link_profile_with_settings_cancellable(
        src,
        dst,
        frequency_mhz,
        terrain_manager,
        land_cover_manager,
        land_cover_config,
        &crate::engine::propagation::settings(),
        canceled,
    )
}

/// Repeated diagnostics share captured settings and never acquire LiDAR.
#[expect(
    clippy::too_many_arguments,
    reason = "Use the same endpoint and RF input order across preparation and evaluation variants"
)]
pub fn evaluate_link_profile_with_settings_cancellable(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    frequency_mhz: f64,
    terrain_manager: &TerrainManager,
    land_cover_manager: &crate::engine::landcover::LandCoverManager,
    land_cover_config: &crate::engine::landcover::LandCoverConfig,
    propagation: &crate::engine::propagation::PropagationSettings,
    canceled: &dyn Fn() -> bool,
) -> Option<crate::engine::parallel::LinkEvaluation> {
    if canceled() {
        return None;
    }
    // `SurfacePlan::cached` reads only surfaces already on disk, so this path never downloads.
    // `canceled` is polled between stages; the plan's own flag is never raised here.
    let cancel = Arc::new(AtomicBool::new(false));
    let a = Site::new(src);
    let b = Site::new(dst);
    let plan = SurfacePlan::cached(
        &[a.clone(), b.clone()],
        &[PlannedLink {
            a,
            b,
            obstructable_spans: vec![(0.0, 1.0)],
        }],
        land_cover_manager,
        propagation,
        &cancel,
    );
    if canceled() {
        return None;
    }
    let context = plan.prepare(&cancel, false)?;
    evaluate_with_context_cancellable(
        src,
        dst,
        frequency_mhz,
        terrain_manager,
        land_cover_manager,
        land_cover_config,
        &context,
        canceled,
        false,
        ProfileDataMode::Resident,
    )
}

/// Why a measured path could not be evaluated for calibration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CalibrationGap {
    Canceled,
    /// Both ends are within a meter of each other, so there is no path to model.
    SameLocation,
    /// Surface (LiDAR) inputs are incomplete; the text says which.
    SurfaceIncomplete(&'static str),
    /// Part of the path has only placeholder elevations.
    FallbackTerrain,
    /// Part of the path has no land-cover class while land cover is enabled.
    LandCoverMissing,
    /// The coarse global-obstruction estimate is enabled but its data is not on disk.
    GlobalObstructionMissing,
    /// The propagation model returned no finite result for this path.
    NoModelResult,
}

impl CalibrationGap {
    /// A sentence fragment for "Excluded because …".
    pub(crate) fn describe(self) -> String {
        match self {
            Self::Canceled => "the search was canceled".into(),
            Self::SameLocation => {
                "both stations are at the same location, so there is no path to model".into()
            }
            Self::SurfaceIncomplete(reason) => reason.into(),
            Self::FallbackTerrain => {
                "part of the path has no terrain elevation data on disk".into()
            }
            Self::LandCoverMissing => "part of the path has no land-cover data on disk".into(),
            Self::GlobalObstructionMissing => {
                "coarse global obstruction is on, but its data for this path is not on disk".into()
            }
            Self::NoModelResult => "the propagation model returned no result for this path".into(),
        }
    }

    /// Whether downloading and preparing the path's data could resolve it.
    pub(crate) fn preparable(self) -> bool {
        !matches!(
            self,
            Self::Canceled | Self::SameLocation | Self::NoModelResult
        )
    }
}

/// Endpoints closer than this have no modelable path.
const MIN_CALIBRATION_DISTANCE_M: f64 = 1.0;

/// Prepare a frozen cache-only path for fitting observations. Unlike the
/// compatibility evaluator, the caller's cancellation flag reaches surface
/// preparation, and incomplete input evidence is not accepted for calibration.
#[expect(
    clippy::too_many_arguments,
    reason = "Use the same endpoint and RF input order across preparation and evaluation variants"
)]
pub(crate) fn evaluate_link_profile_for_calibration(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    frequency_mhz: f64,
    terrain_manager: &TerrainManager,
    land_cover_manager: &crate::engine::landcover::LandCoverManager,
    land_cover_config: &crate::engine::landcover::LandCoverConfig,
    propagation: &crate::engine::propagation::PropagationSettings,
    cancel: &Arc<AtomicBool>,
) -> Result<crate::engine::parallel::LinkEvaluation, CalibrationGap> {
    let canceled = || cancel.load(Ordering::Relaxed);
    let check = || {
        if canceled() {
            Err(CalibrationGap::Canceled)
        } else {
            Ok(())
        }
    };
    check()?;
    // ITM rejects a zero sample spacing, and co-located stations have no path.
    if crate::engine::terrain::haversine_distance_m(src.lat, src.lon, dst.lat, dst.lon)
        < MIN_CALIBRATION_DISTANCE_M
    {
        return Err(CalibrationGap::SameLocation);
    }
    let a = Site::new(src);
    let b = Site::new(dst);
    let plan = SurfacePlan::cached(
        &[a.clone(), b.clone()],
        &[PlannedLink {
            a,
            b,
            obstructable_spans: vec![(0.0, 1.0)],
        }],
        land_cover_manager,
        propagation,
        cancel,
    );
    check()?;
    let context = plan.prepare(cancel, false).ok_or_else(|| {
        if canceled() {
            CalibrationGap::Canceled
        } else {
            CalibrationGap::SurfaceIncomplete("its LiDAR surface request could not be planned")
        }
    })?;
    check()?;
    context
        .calibration_inputs_complete()
        .map_err(CalibrationGap::SurfaceIncomplete)?;
    let evaluation = evaluate_with_context_cancellable(
        src,
        dst,
        frequency_mhz,
        terrain_manager,
        land_cover_manager,
        land_cover_config,
        &context,
        &canceled,
        true,
        ProfileDataMode::Cached,
    );
    check()?;
    let Some(evaluation) = evaluation else {
        // Diagnose only on failure; the shared evaluator reports no reason.
        return Err(
            if cached_profile_has_fallback_terrain(src, dst, terrain_manager, &canceled) {
                CalibrationGap::FallbackTerrain
            } else {
                CalibrationGap::NoModelResult
            },
        );
    };
    if land_cover_config.enabled && evaluation.landcover_classes.contains(&0) {
        return Err(CalibrationGap::LandCoverMissing);
    }
    if evaluation.provenance.modeled_global_obstruction_missing {
        return Err(CalibrationGap::GlobalObstructionMissing);
    }
    if !evaluation.path_loss_db.is_finite() {
        return Err(CalibrationGap::NoModelResult);
    }
    Ok(evaluation)
}

/// Whether the cache-only profile for a path contains placeholder elevations.
fn cached_profile_has_fallback_terrain(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    terrain_manager: &TerrainManager,
    canceled: &dyn Fn() -> bool,
) -> bool {
    let distance_m =
        crate::engine::terrain::haversine_distance_m(src.lat, src.lon, dst.lat, dst.lon);
    let point_count = ((distance_m / 30.0).ceil() as usize).clamp(10, 600);
    let mut sampler = terrain_manager.cached_worker_sampler();
    (0..point_count).any(|i| {
        if canceled() {
            return false;
        }
        let t = i as f64 / (point_count - 1) as f64;
        let (lat, lon) =
            crate::engine::terrain::profile_point((src.lat, src.lon), (dst.lat, dst.lon), t);
        let sample = sampler.sample(lat, lon);
        sample.source == crate::engine::terrain::ElevationSource::Fallback
            || !sample.elevation_m.is_finite()
    })
}

/// Explicit potentially downloading preparation. The caller runs this on a
/// worker and owns cancellation through preparation and publication.
pub fn prepare_link_profile(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    frequency_mhz: f64,
    terrain_manager: &TerrainManager,
    land_cover_manager: &crate::engine::landcover::LandCoverManager,
    land_cover_config: &crate::engine::landcover::LandCoverConfig,
    cancel: &Arc<AtomicBool>,
) -> Option<crate::engine::parallel::LinkEvaluation> {
    prepare_link_profile_with_settings(
        src,
        dst,
        frequency_mhz,
        terrain_manager,
        land_cover_manager,
        land_cover_config,
        &crate::engine::propagation::settings(),
        cancel,
    )
}

/// As [`prepare_link_profile`], with explicit settings. Tags any downloads it starts as
/// belonging to this link's LiDAR corridor so the download tracker can attribute them.
/// `None` means cancelled or not evaluable.
#[expect(
    clippy::too_many_arguments,
    reason = "Use the same endpoint and RF input order across preparation and evaluation variants"
)]
pub fn prepare_link_profile_with_settings(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    frequency_mhz: f64,
    terrain_manager: &TerrainManager,
    land_cover_manager: &crate::engine::landcover::LandCoverManager,
    land_cover_config: &crate::engine::landcover::LandCoverConfig,
    settings: &crate::engine::propagation::PropagationSettings,
    cancel: &Arc<AtomicBool>,
) -> Option<crate::engine::parallel::LinkEvaluation> {
    prepare_link_profile_cancellable(
        src,
        dst,
        frequency_mhz,
        terrain_manager,
        land_cover_manager,
        land_cover_config,
        settings,
        cancel,
        &|| cancel.load(Ordering::Relaxed),
        false,
    )
}

/// Shared preparation for retained profiles, with an option to require observed DEM samples.
#[expect(
    clippy::too_many_arguments,
    reason = "Use the same endpoint and RF input order across preparation and evaluation variants"
)]
pub fn prepare_link_profile_cancellable(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    frequency_mhz: f64,
    terrain_manager: &TerrainManager,
    land_cover_manager: &crate::engine::landcover::LandCoverManager,
    land_cover_config: &crate::engine::landcover::LandCoverConfig,
    settings: &crate::engine::propagation::PropagationSettings,
    cancel: &Arc<AtomicBool>,
    canceled: &dyn Fn() -> bool,
    require_observed_terrain: bool,
) -> Option<crate::engine::parallel::LinkEvaluation> {
    if canceled() {
        return None;
    }
    let _trigger = crate::engine::download_tracker::set_download_trigger(
        crate::engine::download_tracker::DownloadTrigger::LidarLinkCorridor,
    );
    let _context = crate::engine::download_tracker::set_download_context(
        crate::engine::download_tracker::DownloadContext::link_corridor(src, dst),
    );
    if (land_cover_config.enabled || settings.itm_dsm.enabled())
        && !land_cover_manager.prepare_link_path((src.lat, src.lon), (dst.lat, dst.lon), cancel)
    {
        return None;
    }
    if canceled() {
        return None;
    }
    let plan = individual_surface_plan(src, dst, land_cover_manager, settings, cancel)
        .with_download_generation(crate::engine::download_tracker::current_download_generation());
    let context = plan.prepare(cancel, true)?;
    evaluate_with_context_cancellable(
        src,
        dst,
        frequency_mhz,
        terrain_manager,
        land_cover_manager,
        land_cover_config,
        &context,
        canceled,
        require_observed_terrain,
        ProfileDataMode::Prepare,
    )
}

/// A surface plan for one link; the whole path (fractions 0..1) may be obstructed by clutter.
fn individual_surface_plan(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    land_cover: &crate::engine::landcover::LandCoverManager,
    settings: &crate::engine::propagation::PropagationSettings,
    cancel: &Arc<AtomicBool>,
) -> SurfacePlan {
    let a = Site::new(src);
    let b = Site::new(dst);
    SurfacePlan::new(
        &[a.clone(), b.clone()],
        &[PlannedLink {
            a,
            b,
            obstructable_spans: vec![(0.0, 1.0)],
        }],
        land_cover,
        settings,
        cancel,
    )
}

/// Evaluates solely against the supplied frozen surfaces, including heights at
/// both terminals. Later cache fills never alter this input.
#[expect(
    clippy::too_many_arguments,
    reason = "Use the same endpoint and RF input order across preparation and evaluation variants"
)]
pub fn evaluate_with_context(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    frequency_mhz: f64,
    terrain_manager: &TerrainManager,
    land_cover_manager: &crate::engine::landcover::LandCoverManager,
    land_cover_config: &crate::engine::landcover::LandCoverConfig,
    context: &SurfaceContext,
    cancel: &Arc<AtomicBool>,
) -> Option<crate::engine::parallel::LinkEvaluation> {
    evaluate_with_context_cancellable(
        src,
        dst,
        frequency_mhz,
        terrain_manager,
        land_cover_manager,
        land_cover_config,
        context,
        &|| cancel.load(Ordering::Relaxed),
        false,
        ProfileDataMode::Resident,
    )
}

/// Samples terrain and clutter along the path and runs the context's propagation model.
///
/// Returns `None` on cancellation, when the context was not prepared for this pair, or
/// (Complete P.1812 only) when the terrain or land cover under the path is missing. Runs
/// the model twice when needed: once with clutter, and once bare, so `landcover_loss_db`
/// is the loss the clutter added. Blocking CPU work; callers keep it off the UI thread.
#[derive(Clone, Copy)]
enum ProfileDataMode {
    Resident,
    Cached,
    Prepare,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Use the same endpoint and RF input order across preparation and evaluation variants"
)]
fn evaluate_with_context_cancellable(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    frequency_mhz: f64,
    terrain_manager: &TerrainManager,
    land_cover_manager: &crate::engine::landcover::LandCoverManager,
    land_cover_config: &crate::engine::landcover::LandCoverConfig,
    context: &SurfaceContext,
    canceled: &dyn Fn() -> bool,
    require_observed_terrain: bool,
    data_mode: ProfileDataMode,
) -> Option<crate::engine::parallel::LinkEvaluation> {
    let frequency_mhz = src.radio.pair_mhz(dst.radio, frequency_mhz)?;
    if canceled() || !context.accepts_link((src.lat, src.lon), (dst.lat, dst.lon)) {
        return None;
    }
    let propagation = context.settings();
    let terrain_revision = terrain_manager.configuration_revision();
    let distance_m =
        crate::engine::terrain::haversine_distance_m(src.lat, src.lon, dst.lat, dst.lon);
    // About one sample per 30 m, but never fewer than 10 or more than 600, which bounds the
    // model's cost on very long paths (beyond ~18 km the spacing widens).
    let point_count = ((distance_m / 30.0).ceil() as usize).clamp(10, 600);
    let samples = if matches!(data_mode, ProfileDataMode::Cached) {
        let mut sampler = terrain_manager.cached_worker_sampler();
        let mut samples = Vec::with_capacity(point_count);
        for i in 0..point_count {
            if canceled() {
                return None;
            }
            let t = i as f64 / (point_count - 1) as f64;
            let (lat, lon) =
                crate::engine::terrain::profile_point((src.lat, src.lon), (dst.lat, dst.lon), t);
            samples.push(sampler.sample(lat, lon));
        }
        samples
    } else {
        terrain_manager.generate_profile_samples_cancellable(
            src.lat,
            src.lon,
            dst.lat,
            dst.lon,
            point_count,
            &|_| canceled(),
        )
    };
    if matches!(data_mode, ProfileDataMode::Prepare)
        && propagation.model == crate::engine::propagation::PropagationModel::ItmLongleyRice
        && propagation.itm_dsm.coarse_global_obstruction
    {
        terrain_manager.prepare_coarse_obstruction_profile(
            &samples,
            (src.lat, src.lon),
            (dst.lat, dst.lon),
            &|| !canceled(),
        );
    }
    // Complete P.1812 and observed-terrain profiles require real, finite DEM samples.
    // Fallback elevations cannot support these calculations.
    if (require_observed_terrain
        || propagation.model == crate::engine::propagation::PropagationModel::ItuRP1812Complete)
        && samples.iter().any(|sample| {
            sample.source == crate::engine::terrain::ElevationSource::Fallback
                || !sample.elevation_m.is_finite()
        })
    {
        return None;
    }
    let profile: Vec<f64> = samples.iter().map(|sample| sample.elevation_m).collect();
    if canceled() || profile.len() < 2 {
        return None;
    }
    let terrain_profile = profile.clone();
    let (terrain_source_summary, fallback_samples) = crate::engine::terrain::profile_sources(
        &samples,
        terrain_manager.config().three_dep_target_resolution_m,
    );
    let mut landcover_classes = vec![0; profile.len()];
    let mut clutter_profile = vec![0.0; profile.len()];
    if land_cover_config.enabled {
        landcover_classes = if matches!(
            data_mode,
            ProfileDataMode::Cached | ProfileDataMode::Prepare
        ) {
            land_cover_manager.generate_class_profile_cached_cancellable(
                src.lat,
                src.lon,
                dst.lat,
                dst.lon,
                profile.len(),
                &|_| canceled(),
            )
        } else {
            land_cover_manager.generate_class_profile_cancellable(
                src.lat,
                src.lon,
                dst.lat,
                dst.lon,
                profile.len(),
                &|_| canceled(),
            )
        };
        for (index, class) in landcover_classes.iter().copied().enumerate() {
            if let Some(clutter) = clutter_profile.get_mut(index) {
                *clutter = land_cover_config.clutter_height(class);
            }
        }
    }
    if canceled() {
        return None;
    }
    let overlays = context.overlays_for_path((src.lat, src.lon), (dst.lat, dst.lon));
    let (composed, measured) = crate::engine::itm_dsm::compose_clutter_profile_with_coverage(
        &clutter_profile,
        &landcover_classes,
        (src.lat, src.lon),
        (dst.lat, dst.lon),
        &overlays,
        context.settings().itm_dsm.ground_policy,
    );
    clutter_profile = composed;
    let modeled_used = if propagation.model
        == crate::engine::propagation::PropagationModel::ItmLongleyRice
        && propagation.itm_dsm.coarse_global_obstruction
    {
        crate::engine::itm_dsm::apply_coarse_obstruction_fallback(
            terrain_manager,
            crate::engine::itm_dsm::CoarseProfile {
                samples: &samples,
                classes: &landcover_classes,
                start: (src.lat, src.lon),
                end: (dst.lat, dst.lon),
                measured: &measured,
                clutter: &mut clutter_profile,
                active: &|| !canceled(),
            },
        )
    } else {
        Default::default()
    };
    if canceled() {
        return None;
    }
    if propagation.itm_dsm.coarse_global_obstruction
        && (!terrain_revision.is_multiple_of(2)
            || terrain_revision != terrain_manager.configuration_revision())
    {
        return None;
    }
    let building_samples = propagation.point_buildings.as_ref().map_or(0, |surface| {
        surface.fill_profile(crate::engine::itm_dsm::CoarseProfile {
            samples: &samples,
            classes: &landcover_classes,
            start: (src.lat, src.lon),
            end: (dst.lat, dst.lon),
            measured: &measured,
            clutter: &mut clutter_profile,
            active: &|| !canceled(),
        })
    });
    if canceled() {
        return None;
    }
    let tx_clutter = clutter_profile.first().copied().unwrap_or(0.0);
    let rx_clutter = clutter_profile.last().copied().unwrap_or(0.0);
    let step_m = distance_m / (profile.len() - 1) as f64;
    // Class 0 is "no data"; Complete P.1812 needs a real clutter class at every sample.
    if propagation.model == crate::engine::propagation::PropagationModel::ItuRP1812Complete
        && land_cover_config.enabled
        && landcover_classes.contains(&0)
    {
        return None;
    }
    let make_profile = |elevation_profile: Vec<f64>,
                        tx_height_m: f64,
                        rx_height_m: f64,
                        tx_clutter_m: f64,
                        rx_clutter_m: f64,
                        tx_class: u8,
                        rx_class: u8,
                        bare: bool| {
        LinkProfile {
            clutter_profile: Some(if bare {
                vec![0.0; elevation_profile.len()]
            } else {
                clutter_profile.clone()
            }),
            id: 0,
            freq_mhz: frequency_mhz,
            tx_height_m,
            rx_height_m,
            tx_height_agl_m: tx_height_m,
            rx_height_agl_m: rx_height_m,
            step_m,
            elevation_profile,
            tx_clutter_m,
            rx_clutter_m,
            tx_class,
            rx_class,
            endpoints: Some([(src.lat, src.lon), (dst.lat, dst.lon)]),
        }
    };
    // Antenna heights are measured over the clutter standing at each end; the "bare" run
    // measures them over bare ground instead, so the two runs differ only in clutter.
    let tx_height_m = src.height_agl_over(tx_clutter);
    let rx_height_m = dst.height_agl_over(rx_clutter);
    let bare_tx_height_m = src.height_agl_over(0.0);
    let bare_rx_height_m = dst.height_agl_over(0.0);

    let evaluated = calculate_links_parallel_with_settings(
        &[make_profile(
            profile.clone(),
            tx_height_m,
            rx_height_m,
            tx_clutter,
            rx_clutter,
            landcover_classes.first().copied().unwrap_or(0),
            landcover_classes.last().copied().unwrap_or(0),
            false,
        )],
        propagation,
    );
    let result = evaluated.first()?;
    let mut path_loss_db = result.path_loss_db;
    // Only models without their own clutter handling get the extra excess-loss term added here.
    if land_cover_config.enabled && propagation.uses_legacy_clutter_penalty() {
        path_loss_db += crate::engine::itm_dsm::clutter_excess_db_with_settings(
            propagation,
            path_loss_db,
            &profile,
            &clutter_profile,
            &landcover_classes,
            crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
            tx_height_m,
            rx_height_m,
            step_m,
            frequency_mhz,
            land_cover_config,
        );
    }
    if canceled() {
        return None;
    }
    let is_itm = !matches!(
        propagation.model.coverage_model(),
        crate::engine::propagation::PropagationModel::ItuRP1812
            | crate::engine::propagation::PropagationModel::ItuRP1812Complete
    );
    // For ITM the first run already is the bare answer when clutter did not change either
    // antenna height (mid-path clutter is added afterwards as excess loss, not fed to the
    // model), so the second run is skipped. P.1812 consumes the clutter profile itself.
    let can_reuse_bare =
        is_itm && tx_height_m == bare_tx_height_m && rx_height_m == bare_rx_height_m;
    let bare_path_loss_db = if can_reuse_bare {
        result.path_loss_db
    } else {
        let bare = calculate_links_parallel_with_settings(
            &[make_profile(
                terrain_profile.clone(),
                bare_tx_height_m,
                bare_rx_height_m,
                0.0,
                0.0,
                0,
                0,
                true,
            )],
            propagation,
        );
        bare.first()?.path_loss_db
    };
    if canceled() {
        return None;
    }
    let mut provenance =
        crate::engine::propagation::PredictionProvenance::with_settings(result.method, propagation);
    provenance.modeled_global_obstruction_used = modeled_used.estimated;
    provenance.modeled_global_obstruction_missing = modeled_used.missing;
    provenance.building_samples = building_samples;
    provenance.glo_surface_clutter_suppressed = modeled_used.surface_suppressed;
    Some(crate::engine::parallel::LinkEvaluation {
        propagation: context.settings().clone(),
        surface_status: context.status((src.lat, src.lon), (dst.lat, dst.lon), profile.len()),
        path_loss_db,
        distance_m,
        profile,
        terrain_profile,
        clutter_profile,
        landcover_classes,
        landcover_loss_db: path_loss_db - bare_path_loss_db,
        tx_height_m: src.height_agl_over(tx_clutter),
        rx_height_m: dst.height_agl_over(rx_clutter),
        freq_mhz: frequency_mhz,
        terrain_source_summary,
        fallback_samples,
        provenance,
    })
}

/// Snapshot of all mutable profile inputs. Reused IDs, moved endpoints, radio
/// edits and propagation settings all supersede an in-flight preparation.
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileInput {
    pub source: ResolvedNodeProfile,
    pub target: ResolvedNodeProfile,
    pub frequency_mhz: f64,
    pub land_cover: crate::engine::landcover::LandCoverConfig,
    pub propagation: crate::engine::propagation::PropagationSettings,
}

/// One in-flight profile evaluation on its own worker thread, polled from the UI thread.
///
/// Superseded by any change to its `ProfileInput`, cancelled on drop, and tied to the
/// download-cancel generation current when it started, so a global "cancel downloads" also
/// abandons it.
pub struct ProfilePreparation {
    input: ProfileInput,
    cancel: Arc<AtomicBool>,
    receiver: std::sync::mpsc::Receiver<Option<crate::engine::parallel::LinkEvaluation>>,
    finished: bool,
    download_generation: u64,
}

impl ProfilePreparation {
    /// Spawns the worker and returns immediately. The worker may download LiDAR.
    pub fn start(
        input: ProfileInput,
        terrain: Arc<TerrainManager>,
        land_cover: Arc<crate::engine::landcover::LandCoverManager>,
    ) -> Self {
        let download_generation = crate::engine::download_tracker::cancel_all_generation();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let worker_input = input.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if worker_cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::is_cancel_generation_current(
                    download_generation,
                )
            {
                return;
            }
            let _trigger = crate::engine::download_tracker::set_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::LidarLinkCorridor,
            );
            let _context = crate::engine::download_tracker::set_download_context(
                crate::engine::download_tracker::DownloadContext::link_corridor(
                    &worker_input.source,
                    &worker_input.target,
                ),
            );
            let plan = individual_surface_plan(
                &worker_input.source,
                &worker_input.target,
                &land_cover,
                &worker_input.propagation,
                &worker_cancel,
            )
            .with_download_generation(download_generation);
            let evaluation = plan.prepare(&worker_cancel, true).and_then(|context| {
                evaluate_with_context_cancellable(
                    &worker_input.source,
                    &worker_input.target,
                    worker_input.frequency_mhz,
                    &terrain,
                    &land_cover,
                    &worker_input.land_cover,
                    &context,
                    &|| worker_cancel.load(Ordering::Relaxed),
                    false,
                    ProfileDataMode::Prepare,
                )
            });
            if !worker_cancel.load(Ordering::Relaxed) {
                let _ = sender.send(evaluation);
            }
        });
        Self {
            input,
            cancel,
            receiver,
            finished: false,
            download_generation,
        }
    }

    pub fn matches(&self, input: &ProfileInput) -> bool {
        self.input == *input
    }
    pub fn is_finished(&self) -> bool {
        self.finished
    }
    pub fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.finished = true;
    }

    /// Non-blocking check, safe on the UI thread. Old completions cannot clear a newer
    /// pending job or update its result.
    ///
    /// `None` means nothing to report (still running, cancelled, or superseded by a changed
    /// `current`); `Some(None)` means it finished without a result (failed, or downloads
    /// were cancelled); `Some(Some(_))` is the evaluation.
    pub fn poll(
        &mut self,
        current: &ProfileInput,
    ) -> Option<Option<crate::engine::parallel::LinkEvaluation>> {
        if !self.matches(current) {
            self.cancel();
        }
        if self.finished || self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        if !crate::engine::download_tracker::is_cancel_generation_current(self.download_generation)
        {
            self.cancel();
            return Some(None);
        }
        match self.receiver.try_recv() {
            Ok(result) => {
                self.finished = true;
                Some(result)
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.finished = true;
                Some(None)
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
        }
    }
}

impl Drop for ProfilePreparation {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod preparation_tests {
    use super::*;

    #[test]
    fn shared_cancel_stops_cache_only_profile_before_work() {
        let (_scratch, input, terrain, land_cover) = fixture();
        let cancel = Arc::new(AtomicBool::new(true));
        assert_eq!(
            evaluate_link_profile_for_calibration(
                &input.source,
                &input.target,
                input.frequency_mhz,
                &terrain,
                &land_cover,
                &input.land_cover,
                &input.propagation,
                &cancel,
            )
            .err(),
            Some(CalibrationGap::Canceled)
        );
        assert_eq!(land_cover.download_attempts.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn calibration_rejects_fallback_terrain() {
        let (_scratch, input, terrain, land_cover) = fixture();
        let cancel = Arc::new(AtomicBool::new(false));
        assert_eq!(
            evaluate_link_profile_for_calibration(
                &input.source,
                &input.target,
                input.frequency_mhz,
                &terrain,
                &land_cover,
                &input.land_cover,
                &input.propagation,
                &cancel,
            )
            .err(),
            Some(CalibrationGap::FallbackTerrain)
        );
    }

    #[test]
    fn calibration_rejects_co_located_stations_as_unmodelable() {
        let (_scratch, mut input, terrain, land_cover) = fixture();
        input.target.lat = input.source.lat;
        input.target.lon = input.source.lon;
        let gap = evaluate_link_profile_for_calibration(
            &input.source,
            &input.target,
            input.frequency_mhz,
            &terrain,
            &land_cover,
            &input.land_cover,
            &input.propagation,
            &Arc::new(AtomicBool::new(false)),
        )
        .err();
        assert_eq!(gap, Some(CalibrationGap::SameLocation));
        assert!(!CalibrationGap::SameLocation.preparable());
    }

    #[test]
    fn calibration_loads_cached_land_cover_after_memory_eviction() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let (scratch, mut input, _, land_cover) = fixture();
        input.source.lat = 43.5;
        input.source.lon = -78.5;
        input.target.lat = 43.51;
        input.target.lon = -78.45;
        input.land_cover.enabled = true;
        let mut classes = tiff::encoder::TiffEncoder::new(
            std::fs::File::create(land_cover.cache_dir().join("nlcd_n43_w079.tif")).unwrap(),
        )
        .unwrap();
        classes
            .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
            .unwrap()
            .write_data(&[41; 4])
            .unwrap();
        drop(classes);
        assert!(
            land_cover
                .loaded_tile_for_point(input.source.lat, input.source.lon)
                .is_none()
        );
        let path = scratch.path().join("terrain/3dep13/USGS_13_n44w079.tif");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut terrain_file =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(&path).unwrap()).unwrap();
        terrain_file
            .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
            .unwrap()
            .write_data(&[100.0, 160.0, 120.0, 180.0])
            .unwrap();
        drop(terrain_file);
        let terrain = TerrainManager::with_config_prepared(
            Some(scratch.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: false,
                enable_gedtm30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        );
        let result = evaluate_link_profile_for_calibration(
            &input.source,
            &input.target,
            input.frequency_mhz,
            &terrain,
            &land_cover,
            &input.land_cover,
            &input.propagation,
            &Arc::new(AtomicBool::new(false)),
        );
        assert!(
            result.is_ok(),
            "cached land cover and terrain should support calibration without requiring the tile to already be resident"
        );
        assert_eq!(land_cover.download_attempts.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn frozen_height_trials_match_direct_path_and_candidate_radio_budgets() {
        let (_scratch, mut input, terrain, land_cover) = fixture();
        input.source.antenna_height_reference = crate::graph::models::HeightReference::Ground;
        input.target.antenna_height_reference = crate::graph::models::HeightReference::Ground;
        let evaluate = |src: &ResolvedNodeProfile, dst: &ResolvedNodeProfile| {
            evaluate_link_profile_with_settings_cancellable(
                src,
                dst,
                input.frequency_mhz,
                &terrain,
                &land_cover,
                &input.land_cover,
                &input.propagation,
                &|| false,
            )
            .unwrap()
        };
        let frozen = evaluate(&input.source, &input.target);
        for (tx_height, rx_height, tx_power, tx_gain, rx_gain) in
            [(3.0, 9.0, 10.0, 1.0, 5.0), (12.0, 6.0, 25.0, 6.0, 2.0)]
        {
            let base = crate::solve_height::calculate_margin_for_pair(
                &frozen,
                &input.source,
                &input.target,
                tx_height,
                rx_height,
                0.0,
                &input.land_cover,
            );
            let adjusted = base
                + (tx_power - input.source.tx_power_dbm)
                + (tx_gain - input.source.antenna_gain_dbi)
                + (rx_gain - input.target.antenna_gain_dbi);
            let mut tx = input.source.clone();
            let mut rx = input.target.clone();
            tx.antenna_height_agl = tx_height;
            rx.antenna_height_agl = rx_height;
            tx.tx_power_dbm = tx_power;
            tx.antenna_gain_dbi = tx_gain;
            rx.antenna_gain_dbi = rx_gain;
            let direct = evaluate(&tx, &rx);
            let elevation = direct.geometric_ray_elevation_deg();
            let expected = tx.eirp_for_ray(
                crate::graph::models::bearing_deg(tx.lat, tx.lon, rx.lat, rx.lon),
                elevation,
            ) - direct.path_loss_db
                + rx.gain_for_ray_dbi(
                    crate::graph::models::bearing_deg(rx.lat, rx.lon, tx.lat, tx.lon),
                    -elevation,
                )
                - rx.system_loss_db;
            assert!(
                (adjusted - expected).abs() < 1e-8,
                "{adjusted} vs {expected}"
            );
        }
    }

    pub fn fixture() -> (
        tempfile::TempDir,
        ProfileInput,
        Arc<TerrainManager>,
        Arc<crate::engine::landcover::LandCoverManager>,
    ) {
        let scratch = tempfile::tempdir().unwrap();
        let mut source = crate::headless::link::default_receiver();
        source.id = 90201;
        source.lat = 10.0;
        source.lon = 11.0;
        let mut target = source.clone();
        target.id = 90202;
        target.lon += 0.001;
        let input = ProfileInput {
            source,
            target,
            frequency_mhz: 915.0,
            land_cover: crate::engine::landcover::LandCoverConfig {
                enabled: false,
                ..Default::default()
            },
            propagation: crate::engine::propagation::PropagationSettings::default(),
        };
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(scratch.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                fallback_elevation_m: 100.0,
                ..Default::default()
            },
        ));
        let land_cover = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
            scratch.path().join("land-cover"),
        )));
        (scratch, input, terrain, land_cover)
    }

    #[test]
    fn explicit_link_samples_prepared_crops_after_lru_eviction() {
        let (_scratch, mut input, terrain, land_cover) = fixture();
        input.source.lat = 35.5;
        input.source.lon = 130.5;
        input.target.lat = 35.5;
        input.target.lon = 138.5;
        input.land_cover.enabled = true;
        let source = land_cover.cache_dir().join("worldcover_n35_e130.tif");
        crate::engine::landcover::write_test_crop(
            &mut std::fs::File::create(&source).unwrap(),
            &vec![10; 3600 * 3600],
        );
        for lon in 131..=138 {
            std::fs::hard_link(
                &source,
                land_cover
                    .cache_dir()
                    .join(format!("worldcover_n35_e{lon}.tif")),
            )
            .unwrap();
        }
        let evaluation = prepare_link_profile_with_settings(
            &input.source,
            &input.target,
            input.frequency_mhz,
            &terrain,
            &land_cover,
            &input.land_cover,
            &input.propagation,
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert!(!evaluation.landcover_classes.is_empty());
        assert!(
            evaluation
                .landcover_classes
                .iter()
                .all(|class| *class == 43)
        );
        assert_eq!(land_cover.download_attempts.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn combined_complete_p1812_keeps_terminals_environment_and_reverse_headless_budget() {
        use crate::engine::p1812_complete::{P1812Settings, RadioClimaticZone};
        use crate::engine::propagation::{
            self, PropagationModel, PropagationSettings, TerminalContext,
        };
        // Network planning may inspect land cover even with clutter disabled.
        // A prepared terrain config does not activate the process download gate.
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        assert_eq!(
            crate::engine::download_tracker::control_state(),
            crate::engine::download_tracker::DownloadControlState::Offline
        );
        let (scratch, mut input, _, land_cover) = fixture();
        input.source.lat = 43.5;
        input.source.lon = -78.5;
        input.target.lat = 43.51;
        input.target.lon = -78.45;
        let mut classes = tiff::encoder::TiffEncoder::new(
            std::fs::File::create(land_cover.cache_dir().join("nlcd_n43_w079.tif")).unwrap(),
        )
        .unwrap();
        classes
            .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
            .unwrap()
            .write_data(&[41; 4])
            .unwrap();
        drop(classes);
        land_cover.load_cached_tile_for_point(input.source.lat, input.source.lon);
        assert_eq!(
            land_cover
                .loaded_tile_for_point(input.source.lat, input.source.lon)
                .unwrap()
                .get_pixel(input.source.lat, input.source.lon),
            41
        );
        input.source.antenna_height_agl = 20.0;
        input.target.antenna_height_agl = 3.0;
        input.propagation = PropagationSettings {
            model: PropagationModel::ItuRP1812Complete,
            p1812_complete: Some(P1812Settings {
                delta_n_n_per_km: Some(45.0),
                sea_level_refractivity_n: Some(320.0),
                radio_climatic_zone: Some(RadioClimaticZone::CoastalLand),
                time_percent: 10.0,
                location_percent: 80.0,
                coast_distance_tx_km: Some(1.0),
                coast_distance_rx_km: Some(300.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let path = scratch.path().join("terrain/3dep13/USGS_13_n44w079.tif");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut encoder =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(&path).unwrap()).unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
            .unwrap()
            .write_data(&[100.0, 160.0, 120.0, 180.0])
            .unwrap();
        drop(encoder);
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(scratch.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        ));
        let cancel = Arc::new(AtomicBool::new(false));
        let context = individual_surface_plan(
            &input.source,
            &input.target,
            &land_cover,
            &input.propagation,
            &cancel,
        )
        .prepare(&cancel, false)
        .unwrap();
        // The compatibility thread defaults deliberately disagree with this captured job.
        let _other_job = propagation::enter_settings_snapshot(PropagationSettings::default());
        let eval = evaluate_with_context(
            &input.source,
            &input.target,
            input.frequency_mhz,
            &terrain,
            &land_cover,
            &input.land_cover,
            &context,
            &cancel,
        )
        .unwrap();
        assert!(eval.path_loss_db.is_finite());
        assert_eq!(
            eval.provenance.p1812_complete,
            input.propagation.p1812_complete
        );
        assert_eq!(eval.propagation, input.propagation);
        let engine = crate::headless::engine::Engine::for_profile_tests(
            scratch.path(),
            terrain.clone(),
            land_cover.clone(),
            input.propagation.clone(),
            input.land_cover.clone(),
        );
        let report = crate::headless::link::evaluate_link_cached(
            &engine,
            &input.source,
            &input.target,
            input.frequency_mhz,
            crate::headless::link::ReferenceLevel::Sensitivity,
            &Default::default(),
            &|| false,
        )
        .unwrap();
        assert_eq!(report.forward.path_loss_db, eval.path_loss_db);
        let reverse = propagation::calculate_path_loss_with_terminal_clutter_and_settings(
            &input.propagation,
            input.frequency_mhz,
            eval.tx_height_m,
            eval.rx_height_m,
            eval.distance_m / (eval.profile.len() - 1) as f64,
            &eval.profile,
            TerminalContext {
                receiver_at_start: true,
                endpoints: Some([
                    (input.source.lat, input.source.lon),
                    (input.target.lat, input.target.lon),
                ]),
                clutter_profile: Some(&eval.clutter_profile),
                tx_height_agl_m: eval.tx_height_m,
                rx_height_agl_m: eval.rx_height_m,
                tx_clutter_m: 0.0,
                rx_clutter_m: 0.0,
            },
        );
        assert_eq!(report.reverse.path_loss_db, reverse.path_loss_db);
        assert!(report.prediction_method.contains("80% locations"));
        let height_profile =
            crate::solve_height::make_link_profile(&eval, &input.source, &input.target, 8.0, 11.0);
        let direct_loss =
            calculate_links_parallel_with_settings(&[height_profile], &input.propagation)[0]
                .path_loss_db;
        let expected_margin = input.source.eirp() - direct_loss + input.target.antenna_gain_dbi
            - input.target.system_loss_db
            + 105.0;
        let scalar = crate::solve_height::calculate_margin_for_pair(
            &eval,
            &input.source,
            &input.target,
            8.0,
            11.0,
            -105.0,
            &input.land_cover,
        );
        assert!((scalar - expected_margin).abs() < 1e-8);
        let batch = crate::solve_height::batch_calculate_margins(
            &eval,
            &input.source,
            &input.target,
            &[(8.0, 11.0); 24],
            -105.0,
            &input.land_cover,
        );
        assert!(batch.iter().all(|margin| (*margin - scalar).abs() < 1e-8));
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.frequency_mhz = input.frequency_mhz;
        let points = crate::link_path::evaluate_link_along_path(
            &mesh,
            &terrain,
            &land_cover,
            &input.land_cover,
            &input.source,
            &input.target,
            &input.propagation,
        );
        // Complete P.1812 needs at least three samples, so the first prefix is unavailable.
        assert!(points[0].1.is_nan());
        assert!(points[1..].iter().all(|(_, margin)| margin.is_finite()));
        // The plotted margin includes the same receiver loss as both
        // the height solver and the independent headless direction budget.
        let expected_end = input.source.eirp() - eval.path_loss_db + input.target.antenna_gain_dbi
            - input.target.system_loss_db
            - input.target.rx_sensitivity_dbm;
        assert!((expected_end - report.forward.fade_margin_db).abs() < 1e-8);
        assert!((points.last().unwrap().1 - expected_end).abs() < 1e-8);
        let mut source = input.source.clone();
        let mut target = input.target.clone();
        source.node_type = crate::graph::models::NodeType::Repeater;
        target.node_type = crate::graph::models::NodeType::Repeater;
        let (sender, receiver) = std::sync::mpsc::channel();
        crate::link_solve::LinkSolve {
            cache: None,
            nodes: vec![source, target],
            target: None,
            frequency_mhz: input.frequency_mhz,
            snr_marginal_db: -1000.0,
            ambient_noise: Default::default(),
            propagation: input.propagation.clone(),
            land_cover_config: input.land_cover.clone(),
            terrain: terrain.clone(),
            land_cover: land_cover.clone(),
            population: Arc::new(crate::engine::population::PopulationManager::with_sources(
                Some(scratch.path().join("population")),
                Vec::new(),
            )),
            lidar_storage: Default::default(),
            population_data_revision: 0,
            propagation_status: "combined Complete P.1812 fixture".into(),
            cancel: None,
            saved_links: None,
        }
        .run(sender, crate::jobs::Wake::noop());
        let links: Vec<_> = receiver
            .try_iter()
            .flat_map(|message| match message {
                crate::jobs::CalcMessage::PartialResult(links) => links,
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(links.len(), 2);
        for link in &links {
            assert!(link.path_loss_db.is_finite());
            assert_eq!(
                link.provenance.p1812_complete,
                input.propagation.p1812_complete
            );
        }
        assert_eq!(
            links
                .iter()
                .find(|link| link.source_id == input.source.id)
                .unwrap()
                .path_loss_db,
            eval.path_loss_db
        );
        let fallback = fixture().2;
        assert!(
            evaluate_with_context(
                &input.source,
                &input.target,
                input.frequency_mhz,
                &fallback,
                &land_cover,
                &input.land_cover,
                &context,
                &cancel
            )
            .is_none(),
            "Complete P.1812 must still reject fallback terrain"
        );
        assert_eq!(land_cover.download_attempts.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn frozen_profile_dispatch_survives_a_global_model_change() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        use crate::engine::propagation::{self, PredictionMethod, PropagationModel};
        struct Restore(crate::engine::propagation::PropagationSettings);
        impl Drop for Restore {
            fn drop(&mut self) {
                propagation::configure(self.0.clone());
            }
        }
        let _restore = Restore(propagation::settings());
        let (_scratch, input, terrain, land_cover) = fixture();
        propagation::configure(input.propagation.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        let context = individual_surface_plan(
            &input.source,
            &input.target,
            &land_cover,
            &input.propagation,
            &cancel,
        )
        .prepare(&cancel, false)
        .unwrap();
        let evaluate = || {
            evaluate_with_context(
                &input.source,
                &input.target,
                input.frequency_mhz,
                &terrain,
                &land_cover,
                &input.land_cover,
                &context,
                &cancel,
            )
            .unwrap()
        };
        let before = evaluate();
        let mut height_input = before.clone();
        height_input.distance_m = 5_000.0;
        height_input.profile[5] += 80.0;
        let pairs = vec![(10.0, 12.0); 24];
        let height_trials = || {
            crate::solve_height::batch_calculate_margins(
                &height_input,
                &input.source,
                &input.target,
                &pairs,
                -105.0,
                &input.land_cover,
            )
        };
        let scalar_height = || {
            crate::solve_height::calculate_margin_for_pair(
                &height_input,
                &input.source,
                &input.target,
                10.0,
                12.0,
                -105.0,
                &input.land_cover,
            )
        };
        let heights_before = height_trials();
        let scalar_before = scalar_height();
        propagation::configure(crate::engine::propagation::PropagationSettings {
            model: PropagationModel::ItuRP1812,
            ..input.propagation.clone()
        });
        let after = evaluate();
        assert_eq!(after.provenance.method, PredictionMethod::ItmLongleyRice);
        assert_eq!(before.path_loss_db, after.path_loss_db);
        assert_eq!(before.landcover_loss_db, after.landcover_loss_db);
        assert_eq!(
            heights_before,
            height_trials(),
            "parallel height trials escaped captured settings"
        );
        assert_eq!(
            scalar_before,
            scalar_height(),
            "single height trial escaped captured settings"
        );
    }

    #[test]
    fn asynchronous_profile_preparation_publishes_the_requested_geometry() {
        // Real preparation captures the process-wide cancellation generation.
        // Keep controlled transport tests from canceling this unrelated job.
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (_scratch, input, terrain, land_cover) = fixture();
        let mut job = ProfilePreparation::start(input.clone(), terrain, land_cover);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(result) = job.poll(&input) {
                let result = result.expect("prepared evaluation");
                assert_eq!(result.terrain_profile, vec![100.0; 10]);
                assert_eq!(result.clutter_profile, vec![0.0; 10]);
                assert_eq!(
                    result.surface_status.use_kind,
                    crate::engine::itm_dsm::SurfaceUse::Categorical
                );
                assert!(job.is_finished());
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "profile worker did not complete"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    #[test]
    fn canceled_or_superseded_preparation_rejects_an_already_queued_result() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (_scratch, input, terrain, land_cover) = fixture();
        let cancel = Arc::new(AtomicBool::new(false));
        let context = individual_surface_plan(
            &input.source,
            &input.target,
            &land_cover,
            &input.propagation,
            &cancel,
        )
        .prepare(&cancel, false)
        .unwrap();
        let result = evaluate_with_context(
            &input.source,
            &input.target,
            input.frequency_mhz,
            &terrain,
            &land_cover,
            &input.land_cover,
            &context,
            &cancel,
        )
        .unwrap();
        for change in 0..4 {
            let (sender, receiver) = std::sync::mpsc::channel();
            let mut job = ProfilePreparation {
                input: input.clone(),
                cancel: Arc::new(AtomicBool::new(false)),
                receiver,
                finished: false,
                download_generation: crate::engine::download_tracker::cancel_all_generation(),
            };
            sender.send(Some(result.clone())).unwrap();
            let mut current = input.clone();
            match change {
                0 => job.cancel(),
                1 => current.target.lon += 0.01,
                2 => current.propagation.itm_dsm.link_half_width_m = 12.0,
                _ => current.source.antenna_height_agl += 5.0,
            }
            assert!(
                job.poll(&current).is_none(),
                "a canceled or obsolete result reached the UI"
            );
            assert!(job.is_finished());
        }
    }
}
