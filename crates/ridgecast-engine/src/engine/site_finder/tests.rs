use super::sampling::{
    MAX_TARGET_LAND_COVER_DEGREES, TargetLandCoverAcquisition, prepare_terrain_for_candidates,
    sample_profile_with_prepared, sample_site_origin,
};
use super::scan::{FastTestExecution, send_site_update};
use super::scoring::{
    NUM_RAYS, PROFILE_POINTS, ScoreCtx, Tally, evaluate_site_score_gpu_or_cpu_cancellable,
};
use super::*;
use crate::engine::gpu::GpuEngine;
use crate::engine::terrain::TerrainManager;
use crate::jobs::{SiteFinderPhase, SiteFinderResult, SiteFinderUpdate};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

fn flat_cached_sources() -> (
    tempfile::TempDir,
    Arc<TerrainManager>,
    Arc<crate::engine::landcover::LandCoverManager>,
) {
    use tiff::encoder::{
        TiffEncoder,
        colortype::{Gray8, Gray32Float},
    };
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("3dep13/USGS_13_n44w079.tif");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
    encoder
        .new_image::<Gray32Float>(2, 2)
        .unwrap()
        .write_data(&[120.0; 4])
        .unwrap();
    drop(encoder);
    let terrain = Arc::new(TerrainManager::with_config_prepared(
        Some(root.path().into()),
        crate::engine::terrain::TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: true,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        },
    ));
    let landcover_dir = root.path().join("landcover");
    std::fs::create_dir_all(&landcover_dir).unwrap();
    let mut encoder =
        TiffEncoder::new(std::fs::File::create(landcover_dir.join("nlcd_n43_w079.tif")).unwrap())
            .unwrap();
    encoder
        .new_image::<Gray8>(2, 2)
        .unwrap()
        .write_data(&[42; 4])
        .unwrap();
    drop(encoder);
    let landcover = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
        landcover_dir,
    )));
    (root, terrain, landcover)
}

#[test]
fn desktop_publication_retains_overlay_prefix_and_old_view_without_ui_appends() {
    let result = SiteFinderResult {
        lat: 43.0,
        lon: -78.0,
        resolution_m: 100.0,
        score: 1.0,
        base_score: 1.0,
        count_good: 1,
        count_fair: 0,
        count_marg: 0,
        count_none: 0,
        count_unavailable: 0,
        explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
            evaluated_origin: None,
            calculation: None,
            target_points: None,
            diversity: None,
        }),
    };
    let mut view = SiteScanPublication::new(
        Arc::new(vec![result.clone(), result.clone()].into()),
        1,
        true,
    );
    let flag = AtomicU64::new(7);
    let first = view
        .snapshot(std::slice::from_ref(&result), &flag, 7)
        .unwrap();
    let second = view
        .snapshot(&[result.clone(), result.clone()], &flag, 7)
        .unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(second.len(), 3);
    assert_eq!(view.final_snapshot(&[], &flag, 7, None).unwrap().len(), 1);
    flag.store(8, Ordering::Relaxed);
    assert!(
        view.snapshot(std::slice::from_ref(&result), &flag, 7)
            .is_none()
    );
    let (sender, receiver) = std::sync::mpsc::channel();
    send_site_update(
        &crate::site_results::SiteUpdateSender::from(sender).into(),
        SiteFinderUpdate {
            snapshot: Some(second.clone()),
            assumptions: None,
            results: vec![result],
            refinement_seeds: Vec::new(),
            evaluated_cells: 2,
            total_cells: 2,
            is_finished: false,
            phase: None,
        },
    );
    let update = receiver.recv().unwrap();
    assert!(update.results.is_empty());
    assert!(Arc::ptr_eq(update.snapshot.as_ref().unwrap(), &second));
}

#[test]
fn cpu_scan_preserves_legacy_and_applies_selected_receiver_to_refinements() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_root, terrain, landcover) = flat_cached_sources();
    let run = |radio: SiteFinderRadioAssumptions, resolution, backend: &str| {
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut snapshot = crate::engine::site_assumptions::test_snapshot();
        snapshot.radio = radio.clone();
        snapshot.backend = backend.into();
        snapshot.bounds = (-78.751, 43.249, -78.749, 43.251);
        snapshot.terrain_sources = serde_json::to_value(terrain.config()).unwrap();
        snapshot.cluster_radius = 0;
        let propagation = snapshot.propagation.clone();
        run_site_finder(
            snapshot.bounds,
            Some(vec![(43.25, -78.75)]),
            resolution,
            500.0,
            915.0,
            20.0,
            10.0,
            0.0,
            terrain.clone(),
            None,
            sender,
            Arc::new(AtomicU64::new(1)),
            1,
            None,
            landcover.clone(),
            Default::default(),
            false,
            SiteSampleMode::HexCenter,
            None,
            None,
            1.0,
            false,
            3000.0,
            crate::jobs::Wake::noop(),
            None,
            radio,
            propagation,
            Some(snapshot),
            None,
        );
        loop {
            let update = receiver
                .recv_timeout(Duration::from_secs(30))
                .expect("scan must finish using cached terrain");
            if update.is_finished {
                assert!(update.assumptions.is_some());
                assert_eq!(update.assumptions.as_ref().unwrap().backend, backend);
                return update.results[0].clone();
            }
        }
    };
    let legacy = run(Default::default(), 100.0, "cpu");
    assert_eq!(legacy.count_unavailable, 0);
    assert_eq!(legacy.count_good, (NUM_RAYS * (PROFILE_POINTS - 1)) as u32);
    let historical = evaluate_site_score_gpu_or_cpu_with_options(
        43.25, -78.75, 500.0, 915.0, &terrain, None, 10.0, 2.0, 33.0, 5.0, 2.0, 20.0, 10.0, 0.0,
        None, None, 1.0, false, 3000.0, None,
    );
    assert_eq!(legacy.score, historical.score);
    assert_eq!(legacy.count_good, historical.count_good as u32);
    let fast = run(Default::default(), 50.0, "fast_cpu_gpu_v1");
    assert_eq!(fast.count_unavailable, 0);
    let refined = run(Default::default(), 50.0, "cpu");
    assert_eq!(refined.score, legacy.score);
    assert_eq!(refined.resolution_m, 50.0);
    let mut asymmetric = SiteFinderRadioAssumptions::default();
    asymmetric.receiver.rx_sensitivity_dbm = -10.0;
    let changed = run(asymmetric, 50.0, "cpu");
    assert_eq!(changed.count_good, 0);
    assert_eq!(changed.count_none, legacy.count_good);
    assert_eq!(changed.evaluated_origin.unwrap().lat, 43.25);
    assert_eq!(changed.lat, 43.25);
}

#[test]
fn fast_candidate_scores_match_cpu_real_gpu_mixed_and_failed_devices() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_root, terrain, landcover) = flat_cached_sources();
    let _hardware = crate::engine::gpu::hardware_test_guard();
    let adapters: Vec<_> = GpuEngine::hardware_adapters()
        .into_iter()
        .filter_map(|(_, gpu)| gpu.map(Arc::new))
        .collect();
    let run = |devices: Vec<Arc<GpuEngine>>, cpu_lane, dispatch_failure| {
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut snapshot = crate::engine::site_assumptions::test_snapshot();
        snapshot.backend = SiteScanMode::Fast.backend_identity().into();
        snapshot.terrain_sources = serde_json::to_value(terrain.config()).unwrap();
        snapshot.cluster_radius = 0;
        snapshot.radio.receiver.rx_sensitivity_dbm = -85.0;
        snapshot.radio.transmitter.antenna_directional = true;
        snapshot.radio.receiver.antenna_directional = true;
        snapshot.radio.receiver.antenna_azimuth_deg = 180.0;
        snapshot.sampling = SiteSampleMode::HexHighestLandCover;
        snapshot.use_land_cover_clutter = true;
        snapshot.factor_in_noise = true;
        snapshot.land_cover.enabled = true;
        let noise = SiteNoiseModel::new(
            landcover.clone(),
            None,
            Default::default(),
            ReferenceReceiver::default(),
        );
        let mut publication = SiteScanPublication::new(Default::default(), 0, false);
        publication.fast_test_execution = Some(FastTestExecution {
            adapters: devices,
            cpu_lane,
            dispatch_failure,
        });
        let points: Vec<_> = (0..16)
            .map(|index| {
                (
                    43.25 + index as f64 * 0.0001,
                    -78.75 - index as f64 * 0.0001,
                )
            })
            .collect();
        let pool = Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(4)
                .build()
                .unwrap(),
        );
        run_site_finder(
            snapshot.bounds,
            Some(points),
            100.0,
            500.0,
            915.0,
            20.0,
            10.0,
            0.0,
            terrain.clone(),
            None,
            sender,
            Arc::new(AtomicU64::new(1)),
            1,
            None,
            landcover.clone(),
            snapshot.land_cover.clone(),
            true,
            snapshot.sampling,
            None,
            Some(noise),
            0.37,
            true,
            3000.0,
            crate::jobs::Wake::noop(),
            Some(pool),
            snapshot.radio.clone(),
            snapshot.propagation.clone(),
            Some(snapshot),
            Some(publication),
        );
        loop {
            let update = receiver.recv_timeout(Duration::from_secs(30)).unwrap();
            if update.is_finished {
                assert!(
                    update.phase.is_none(),
                    "Scan must finish without model switching"
                );
                let rows = update.snapshot.unwrap().iter().cloned().collect::<Vec<_>>();
                assert_eq!(rows.len(), 16);
                assert!(rows.iter().all(|row| row.count_unavailable == 0));
                return (rows, update.assumptions.unwrap());
            }
        }
    };
    let (cpu, _) = run(Vec::new(), true, None);
    assert!(cpu[0].count_good > 0 || cpu[0].count_fair > 0 || cpu[0].count_marg > 0);
    let device_sets: Vec<_> = adapters
        .iter()
        .map(|gpu| vec![gpu.clone()])
        .chain((adapters.len() > 1).then(|| adapters.clone()))
        .collect();
    for devices in device_sets {
        for (cpu_lane, failure) in [
            (false, None),
            (true, None),
            (false, Some(false)),
            (false, Some(true)),
        ] {
            let (actual, assumptions) = run(devices.clone(), cpu_lane, failure);
            for (expected, result) in cpu.iter().zip(actual) {
                assert_eq!(
                    (expected.lat, expected.lon, expected.evaluated_origin),
                    (result.lat, result.lon, result.evaluated_origin)
                );
                assert_eq!(
                    (
                        expected.count_good,
                        expected.count_fair,
                        expected.count_marg,
                        expected.count_none
                    ),
                    (
                        result.count_good,
                        result.count_fair,
                        result.count_marg,
                        result.count_none
                    )
                );
                assert_eq!(expected.base_score.to_bits(), result.base_score.to_bits());
                assert_eq!(expected.score.to_bits(), result.score.to_bits());
            }
            assert_eq!(assumptions.backend, SiteScanMode::Fast.backend_identity());
            if failure.is_some() {
                assert!(
                    assumptions
                        .data_availability
                        .contains("failed; identical CPU approximation retried")
                );
            }
        }
    }
    if adapters.is_empty() {
        eprintln!("GPU candidate parity unqualified: no initialized physical adapter");
    }
}

#[test]
fn full_scan_keeps_nonlegacy_itm_settings_and_never_adopts_supplied_gpu() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_root, terrain, landcover) = flat_cached_sources();
    let mut settings = crate::engine::propagation::PropagationSettings::default();
    settings.itm.climate = crate::engine::propagation::ItmClimate::MaritimeTemperateSea;
    settings.itm.confidence_percent = 90.0;
    settings.itm.reliability_percent = 99.0;
    let radio = SiteFinderRadioAssumptions::default();
    let _hardware = crate::engine::gpu::hardware_test_guard();
    let gpu = GpuEngine::hardware_adapters()
        .into_iter()
        .find_map(|(_, gpu)| gpu.map(Arc::new));
    for propagation in [
        crate::engine::propagation::PropagationSettings::default(),
        settings,
    ] {
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut snapshot = crate::engine::site_assumptions::test_snapshot();
        snapshot.propagation = propagation.clone();
        snapshot.radio = radio.clone();
        snapshot.terrain_sources = serde_json::to_value(terrain.config()).unwrap();
        snapshot.cluster_radius = 0;
        snapshot.range_m = 5_000.0;
        run_site_finder(
            snapshot.bounds,
            Some(vec![(43.25, -78.75)]),
            100.0,
            5_000.0,
            915.0,
            20.0,
            10.0,
            0.0,
            terrain.clone(),
            gpu.clone(),
            sender,
            Arc::new(AtomicU64::new(1)),
            1,
            None,
            landcover.clone(),
            Default::default(),
            false,
            SiteSampleMode::HexCenter,
            None,
            None,
            1.0,
            false,
            3000.0,
            crate::jobs::Wake::noop(),
            None,
            radio.clone(),
            propagation.clone(),
            Some(snapshot),
            None,
        );
        let finished = loop {
            let update = receiver.recv_timeout(Duration::from_secs(30)).unwrap();
            if update.is_finished {
                break update;
            }
        };
        assert_eq!(finished.assumptions.as_ref().unwrap().backend, "cpu");
        assert_eq!(
            finished.assumptions.as_ref().unwrap().propagation,
            propagation
        );
        let result = &finished.results[0];
        let filter = ExistingCoverageFilter::from_points(&[], 100.0, 0.0);
        let mut ctx = score_ctx_with_filter(&filter);
        ctx.eirp = radio.transmitter.eirp();
        ctx.ant_gain = radio.receiver.antenna_gain_dbi;
        ctx.sys_loss = radio.receiver.system_loss_db;
        let mut expected = Tally::default();
        for ring in 1..PROFILE_POINTS {
            let path = crate::engine::propagation::calculate_path_loss_with_settings(
                &propagation,
                915.0,
                radio.transmitter.antenna_height_agl,
                radio.receiver.antenna_height_agl,
                5_000.0 / (PROFILE_POINTS - 1) as f64,
                &vec![120.0; ring + 1],
            );
            ctx.tally_path_loss(
                path.path_loss_db,
                43.25,
                -78.75,
                1.0,
                1.0,
                radio.receiver.rx_sensitivity_dbm,
                &mut expected,
            );
        }
        assert_eq!(
            (
                result.count_good,
                result.count_fair,
                result.count_marg,
                result.count_none
            ),
            (
                expected.good * NUM_RAYS as u32,
                expected.fair * NUM_RAYS as u32,
                expected.marg * NUM_RAYS as u32,
                expected.none * NUM_RAYS as u32
            )
        );
        assert_eq!(result.count_unavailable, 0);
    }
}

#[test]
fn recorded_origins_preserve_center_average_highest_and_canopy_references() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_root, terrain, landcover) = flat_cached_sources();
    let config = crate::engine::landcover::LandCoverConfig::default();
    for mode in SiteSampleMode::ALL {
        let origin = sample_site_origin(
            mode, 43.25, -78.75, 100.0, 111_320.0, 80_000.0, &terrain, None, &landcover, None,
            None, &config, None, 0,
        );
        let published = origin.published(mode, &terrain, None).unwrap();
        match mode {
            SiteSampleMode::HexCenter => {
                assert_eq!((published.lat, published.lon), (43.25, -78.75));
                assert_eq!(published.reference, SiteOriginReference::Terrain);
            }
            SiteSampleMode::HexAverage => {
                assert_eq!((published.lat, published.lon), (43.25, -78.75));
                assert_eq!(published.reference, SiteOriginReference::AverageTerrain);
            }
            SiteSampleMode::HexHighest => {
                assert_eq!(published.reference, SiteOriginReference::Terrain)
            }
            SiteSampleMode::HexHighestLandCover => {
                assert_eq!(published.reference, SiteOriginReference::CanopyTop);
                assert_eq!(published.elevation_m, 120.0 + config.clutter_height(42));
            }
        }
        if mode != SiteSampleMode::HexHighestLandCover {
            assert_eq!(published.elevation_m, 120.0);
        }
    }
    assert!(
        !SiteFinderRadioAssumptions {
            transmitter: crate::graph::models::NodeProfile {
                antenna_height_reference: Some(crate::graph::models::HeightReference::Surface),
                ..Default::default()
            }
            .resolve(None),
            ..Default::default()
        }
        .supports_gpu()
    );
}

#[test]
fn recorded_score_uses_actual_water_and_population_terms() {
    let filter = ExistingCoverageFilter::from_points(&[], 100.0, 0.0);
    let ctx = score_ctx_with_filter(&filter);
    let mut tally = Tally::default();
    ctx.tally_path_loss(100.0, 0.0, 0.0, 100.0, 0.25, -100.0, &mut tally);
    ctx.tally_path_loss(200.0, 0.0, 0.0, 100.0, 0.0, -95.0, &mut tally);
    let geographic = tally.calculation.geographic_score(tally.none);
    assert!((tally.score - geographic).abs() < 1e-10);
    assert_eq!(tally.calculation.noise_floor_min_dbm, Some(-100.0));
    assert_eq!(tally.calculation.noise_floor_max_dbm, Some(-95.0));
    let mut calculation = tally.calculation;
    calculation.population = Some([12.0, 4.0, 3.0]);
    assert!((calculation.raw_score(tally.none) - (14.3 + 0.001 * geographic)).abs() < 1e-10);
    let result = tally.into_result(0.0, 0.0, 100.0);
    assert_eq!(
        result.calculation.unwrap().raw_score(result.count_none) as f32,
        result.base_score
    );
}

#[test]
fn recorded_diversity_math_matches_adjusted_score_and_resets() {
    let mut rows = vec![
        hex_result(0, 0, 100.0, 100.0),
        hex_result(1, 0, 100.0, 80.0),
    ];
    apply_cluster_suppression(&mut rows, 3, 0.7);
    let detail = rows[1].diversity.unwrap();
    assert_eq!(detail.neighbor_score, 100.0);
    assert_eq!(detail.distance, 1);
    let gap = (100.0 - 80.0) / 100.0;
    assert!((detail.contrast - (gap + 0.7 * (1.0 - gap))).abs() < 1e-6);
    assert_eq!(rows[1].score, rows[1].base_score * detail.factor);
    apply_cluster_suppression(&mut rows, 0, 0.7);
    assert!(rows[1].diversity.is_none());
    assert_eq!(rows[1].score, 80.0);
}

fn score_ctx_with_filter(filter: &ExistingCoverageFilter) -> ScoreCtx<'_> {
    ScoreCtx {
        legacy_clutter_penalty: crate::engine::propagation::uses_legacy_clutter_penalty(),
        snr_good: 20.0,
        snr_fair: 10.0,
        snr_marg: 0.0,
        eirp: 30.0,
        ant_gain: 2.0,
        sys_loss: 0.0,
        cov_filter: Some(filter),
        lcc: None,
        grade_by_population: false,
        water_weight: 1.0,
        coastline_attenuation: false,
        coastline_falloff_m: 0.0,
    }
}

#[test]
fn fast_boundary_canonicalization_keeps_candidate_bands_scores_and_frozen_penalties() {
    let filter = ExistingCoverageFilter::from_points(&[], 100.0, 0.0);
    let ctx = score_ctx_with_filter(&filter);
    let noise_floor = -96.75;
    let fixed_endpoint_penalty = 7.3;
    let frozen_directional_offset = -2.8;
    let adjustment = fixed_endpoint_penalty - frozen_directional_offset;
    let mut cpu_tally = Tally::default();
    let mut gpu_tally = Tally::default();
    for threshold in [ctx.snr_good, ctx.snr_fair, ctx.snr_marg] {
        for side in [-0.0001, 0.0, 0.0001] {
            let canonical =
                (ctx.eirp + ctx.ant_gain - ctx.sys_loss - noise_floor - threshold - adjustment
                    + side) as f32;
            for drift in [-0.006_f32, 0.006] {
                let approximate = canonical + drift;
                let snr = ctx.eirp - (approximate as f64 + adjustment) + ctx.ant_gain
                    - ctx.sys_loss
                    - noise_floor;
                let corrected = super::super::site_fast::stabilize_grade_loss(
                    approximate,
                    snr,
                    [ctx.snr_good, ctx.snr_fair, ctx.snr_marg],
                    || Some(canonical),
                )
                .unwrap();
                ctx.tally_path_loss(
                    canonical as f64 + adjustment,
                    47.0,
                    -122.0,
                    50.0,
                    0.37,
                    noise_floor,
                    &mut cpu_tally,
                );
                ctx.tally_path_loss(
                    corrected as f64 + adjustment,
                    47.0,
                    -122.0,
                    50.0,
                    0.37,
                    noise_floor,
                    &mut gpu_tally,
                );
            }
        }
    }
    assert_eq!(
        (
            cpu_tally.good,
            cpu_tally.fair,
            cpu_tally.marg,
            cpu_tally.none
        ),
        (
            gpu_tally.good,
            gpu_tally.fair,
            gpu_tally.marg,
            gpu_tally.none
        )
    );
    assert_eq!(cpu_tally.score.to_bits(), gpu_tally.score.to_bits());
    let calls = std::sync::atomic::AtomicUsize::new(0);
    assert_eq!(
        super::super::site_fast::stabilize_grade_loss(100.0, 35.0, [20.0, 10.0, 0.0], || {
            calls.fetch_add(1, Ordering::Relaxed);
            Some(90.0)
        }),
        Some(100.0)
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert!(
        super::super::site_fast::stabilize_grade_loss(100.0, 20.0, [20.0, 10.0, 0.0], || None)
            .is_none()
    );
}

/// Coverage is binned on the global grid, so lookups must use it too:
/// a scan's local longitude scale lands ~10^5 cells from the origin in a
/// different cell and silently disables the filter.
#[test]
fn existing_coverage_filter_matches_the_cells_it_was_built_from() {
    let res = 50.0;
    let (q, r) = latlon_to_hex_global(47.6, -122.3, res);
    let (lat, lon) = hex_to_latlon_global(q, r, res);
    let filter = ExistingCoverageFilter::from_points(&[(lat, lon, 12.0)], res, 10.0);
    let ctx = score_ctx_with_filter(&filter);

    assert!(ctx.is_covered(lat, lon));
    let (far_lat, far_lon) = hex_to_latlon_global(q + 3, r, res);
    assert!(!ctx.is_covered(far_lat, far_lon));
}

#[test]
fn existing_coverage_filter_keeps_the_strongest_sample_and_respects_the_cutoff() {
    let res = 50.0;
    let (lat, lon) = hex_to_latlon_global(-141_420, 70_295, res);
    let weak_then_strong = [(lat, lon, 4.0), (lat, lon, 15.0), (lat, lon, 8.0)];

    let fair = ExistingCoverageFilter::from_points(&weak_then_strong, res, 10.0);
    assert!(score_ctx_with_filter(&fair).is_covered(lat, lon));

    let good = ExistingCoverageFilter::from_points(&weak_then_strong, res, 20.0);
    assert!(!score_ctx_with_filter(&good).is_covered(lat, lon));
}

/// Distance in the grid's own projected plane, which is what "within one
/// cell" has to be measured in.
fn grid_distance_m(a: (f64, f64), b: (f64, f64)) -> f64 {
    let dy = (a.0 - b.0) * GRID_LAT_M_PER_DEG;
    let dx = (a.1 - b.1) * GRID_LON_M_PER_DEG;
    (dx * dx + dy * dy).sqrt()
}

#[test]
fn test_global_hex_coordinate_roundtrip() {
    let lats = [45.5231, 37.7749, 0.0, -33.8688];
    let lons = [-122.6765, -122.4194, 0.0, 151.2093];
    let res = 100.0;

    for (&lat, &lon) in lats.iter().zip(lons.iter()) {
        let (q, r) = latlon_to_hex_global(lat, lon, res);
        let center = hex_to_latlon_global(q, r, res);

        // Re-encoding reconstructed point should yield identical (q, r)
        assert_eq!((q, r), latlon_to_hex_global(center.0, center.1, res));
    }
}

/// A point must land in the cell whose center it is nearest to. A grid whose
/// forward and inverse maps disagree still round-trips, but reports centers
/// well outside the cell — which is what draws coverage hexes off their own
/// data and makes them jitter as a node moves.
#[test]
fn a_point_is_never_farther_than_one_cell_from_its_own_center() {
    for &res in &[25.0f64, 50.0, 100.0, 1000.0] {
        let mut worst = 0.0f64;
        for i in 0..120 {
            for j in 0..40 {
                let lat = 47.36 + i as f64 * 0.0004;
                let lon = -122.05 + j as f64 * 0.0006;
                let (q, r) = latlon_to_hex_global(lat, lon, res);
                worst = worst.max(grid_distance_m((lat, lon), hex_to_latlon_global(q, r, res)));
            }
        }
        assert!(
            worst <= res,
            "at {res} m resolution a point sat {worst:.1} m from its cell center"
        );
    }
}

/// Adjacent rows must be offset by exactly half a column. Anything else is
/// shear: the lattice stops tiling and the drawn cells walk sideways row by
/// row.
#[test]
fn rows_are_offset_by_exactly_half_a_column() {
    let res = 50.0;
    let expected_dx = 3.0f64.sqrt() / 2.0 * res;
    for r in 70_290..70_300 {
        let (_, lon_a) = hex_to_latlon_global(-141_420, r, res);
        let (_, lon_b) = hex_to_latlon_global(-141_420, r + 1, res);
        let dx = (lon_b - lon_a) * GRID_LON_M_PER_DEG;
        assert!(
            (dx - expected_dx).abs() < 1e-6,
            "row {r} to {} shears by {:.3} m",
            r + 1,
            dx - expected_dx
        );
    }
}

/// The drawn cell has to be the cell. Neighboring polygons must share their
/// corners exactly, or the map shows gaps and overlaps between hexes.
#[test]
fn neighboring_cell_polygons_share_their_corners() {
    let res = 50.0;
    let (q, r) = (-141_420, 70_295);
    let center = hex_cell_polygon(q, r, res);
    // East neighbour shares two corners with this cell.
    let east = hex_cell_polygon(q + 1, r, res);
    let shared = center
        .iter()
        .filter(|a| east.iter().any(|b| grid_distance_m(**a, *b) < 1e-6))
        .count();
    assert_eq!(shared, 2, "east neighbour shared {shared} corners, want 2");

    // Every corner must sit exactly one circumradius from its own center.
    let cell_center = hex_to_latlon_global(q, r, res);
    for corner in center {
        let radius = grid_distance_m(corner, cell_center);
        assert!(
            (radius - res).abs() < 1e-6,
            "corner sat {radius:.4} m from the center, want {res}"
        );
    }
}

#[test]
fn required_terrain_bounds_include_scan_range() {
    let bounds = required_terrain_bounds((-122.1, 47.3, -122.0, 47.4), None, 10_000.0);
    assert!(bounds.west < -122.2);
    assert!(bounds.east > -121.9);
    assert!(bounds.south < 47.22);
    assert!(bounds.north > 47.48);
}

#[test]
fn recursive_scan_terrain_bounds_follow_only_the_requested_points() {
    let points = [(47.35, -122.05), (47.36, -122.33)];
    let bounds = required_terrain_bounds((-125.0, 45.0, -120.0, 50.0), Some(&points), 1_000.0);
    // The bounds hug the two points (plus the 1 km range pad), rather than
    // the much wider scan box they were requested within.
    assert!(bounds.west < -122.33 && bounds.west > -122.4);
    assert!(bounds.east > -122.05 && bounds.east < -122.0);
    assert!(bounds.south > 47.3 && bounds.south < 47.35);
    assert!(bounds.north < 47.4 && bounds.north > 47.36);
}

/// Builds a result whose lat/lon land exactly on hex (q, r), near the
/// equator so the axial round-trip is exact.
fn hex_result(q: i32, r: i32, res_m: f64, score: f32) -> SiteFinderResult {
    let lat_to_m = 111320.0;
    let x = res_m * (3.0f64.sqrt() * q as f64 + 3.0f64.sqrt() / 2.0 * r as f64);
    let y = res_m * 1.5 * r as f64;
    let lat = y / lat_to_m;
    let lon = x / (111320.0 * lat.to_radians().cos().max(0.1));
    SiteFinderResult {
        explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
            calculation: None,
            target_points: None,
            diversity: None,
            evaluated_origin: None,
        }),
        lat,
        lon,
        score,
        base_score: score,
        count_good: 0,
        count_fair: 0,
        count_marg: 0,
        count_none: 0,
        count_unavailable: 0,
        resolution_m: res_m,
    }
}

#[test]
fn test_cluster_suppression_shape() {
    fn s(
        results: &[SiteFinderResult],
        idx: &std::collections::HashMap<(i32, i32), usize>,
        q: i32,
        r: i32,
    ) -> f32 {
        results[idx[&(q, r)]].score
    }

    let res_m = 100.0;
    let mut results = Vec::new();
    let mut idx = std::collections::HashMap::new();
    for q in -6..=6 {
        for r in -6..=6 {
            let score = match (q, r) {
                (0, 0) | (4, 0) => 100.0, // two peaks 4 steps apart
                (-3, 3) => 98.0,          // near-equal runner-up at distance 3
                _ => 10.0,
            };
            idx.insert((q, r), results.len());
            results.push(hex_result(q, r, res_m, score));
        }
    }

    // Jealousy 0: suppression proportional to the relative score gap.
    apply_cluster_suppression(&mut results, 3, 0.0);

    // Peaks keep their raw score.
    assert_eq!(s(&results, &idx, 0, 0), 100.0);
    assert_eq!(s(&results, &idx, 4, 0), 100.0);
    // Donut gradient: suppression eases smoothly with distance.
    assert!(s(&results, &idx, 0, -1) < s(&results, &idx, 0, -2));
    assert!(s(&results, &idx, 0, -2) < s(&results, &idx, 0, -3));
    assert!(s(&results, &idx, 0, -3) < 10.0);
    // No cliff: just past the radius the score is untouched.
    assert!((s(&results, &idx, 0, -4) - 10.0).abs() < 1e-6);
    // Between the two peaks the rings overlap and stay suppressed.
    assert!(s(&results, &idx, 2, 0) < 6.0);
    // A near-equal site is barely affected at low jealousy.
    assert!(s(&results, &idx, -3, 3) > 95.0);
    let near_equal_gentle = s(&results, &idx, -3, 3);
    let adjacent_gentle = s(&results, &idx, 0, -1);

    // Radius 0 restores raw scores without a rescan.
    apply_cluster_suppression(&mut results, 0, 0.0);
    assert_eq!(s(&results, &idx, 0, -1), 10.0);

    // Jealousy 1: winner-take-all. Peaks are still untouched (no better
    // neighbor at any jealousy), but everything else — including a
    // near-equal runner-up whose gap-proportional suppression was almost
    // nil — now takes the full distance falloff. This is what makes the
    // best site pop out of a plateau of nearly identical scores.
    apply_cluster_suppression(&mut results, 3, 1.0);
    assert_eq!(s(&results, &idx, 0, 0), 100.0);
    assert_eq!(s(&results, &idx, 4, 0), 100.0);
    assert!(s(&results, &idx, -3, 3) < 90.0);
    assert!(s(&results, &idx, -3, 3) < near_equal_gentle);
    assert!(s(&results, &idx, 0, -1) < adjacent_gentle);
    // Distance falloff still applies past the radius even at max jealousy.
    assert!((s(&results, &idx, 0, -4) - 10.0).abs() < 1e-6);
    // The two peaks are farther apart than the radius, so both survive
    // winner-take-all: the double donut is preserved.
    assert_eq!(s(&results, &idx, 0, 0), 100.0);
    assert_eq!(s(&results, &idx, 4, 0), 100.0);
}

#[test]
fn stale_site_score_request_stops_before_terrain_sampling() {
    let terrain = std::sync::Arc::new(TerrainManager::with_config_prepared(
        None,
        Default::default(),
    ));
    let generation = std::sync::atomic::AtomicU64::new(2);
    let score = evaluate_site_score_gpu_or_cpu_cancellable(
        47.61,
        -122.33,
        5_000.0,
        900.0,
        &terrain,
        None,
        10.0,
        2.0,
        33.0,
        5.0,
        2.0,
        20.0,
        10.0,
        0.0,
        None,
        &generation,
        1,
    );

    // A cancelled evaluation is `None`, not an all-zero "no coverage" breakdown.
    assert!(score.is_none());
}

#[test]
fn test_subdivide_hex_returns_nested_seven_cell_cluster() {
    let parent_res = 90.0;
    let child_res = parent_res * SUBDIVISION_RESOLUTION_RATIO;
    let children = subdivide_hex(0.0, 0.0, parent_res);
    assert_eq!(children.len(), 7);
    // The parent center is one of them.
    assert!(
        children
            .iter()
            .any(|&(la, lo)| la.abs() < 1e-9 && lo.abs() < 1e-9)
    );
    let actual: std::collections::HashSet<_> = children
        .iter()
        .map(|&(la, lo)| latlon_to_hex_global(la, lo, child_res))
        .collect();
    let expected = std::collections::HashSet::from([
        (0, 0),
        (1, 0),
        (1, -1),
        (0, -1),
        (-1, 0),
        (-1, 1),
        (0, 1),
    ]);
    assert_eq!(actual, expected);
}

#[test]
fn test_subdivide_hex_covers_entire_parent() {
    let parent_res = 90.0;
    let child_res = parent_res * SUBDIVISION_RESOLUTION_RATIO;
    let children = subdivide_hex(0.0, 0.0, parent_res);
    // Children live on the global lattice, so measure in its own projected plane.
    let lat_to_m = GRID_LAT_M_PER_DEG;
    let lon_to_m = GRID_LON_M_PER_DEG;

    let inside_hex = |x: f64, y: f64, radius: f64| {
        x.abs() <= 3.0f64.sqrt() * 0.5 * radius + 1e-9
            && x.abs() / 3.0f64.sqrt() + y.abs() <= radius + 1e-9
    };

    // Sample the whole parent, including its boundary. Every point must
    // lie in at least one child; overscan outside the parent is allowed.
    for row in 0..=40 {
        let y = -parent_res + 2.0 * parent_res * row as f64 / 40.0;
        for column in 0..=40 {
            let x = -3.0f64.sqrt() * 0.5 * parent_res
                + 3.0f64.sqrt() * parent_res * column as f64 / 40.0;
            if !inside_hex(x, y, parent_res) {
                continue;
            }
            assert!(children.iter().any(|&(child_lat, child_lon)| {
                let child_x = child_lon * lon_to_m;
                let child_y = child_lat * lat_to_m;
                inside_hex(x - child_x, y - child_y, child_res)
            }));
        }
    }
}

#[test]
fn test_is_water_sample_identifies_nlcd_open_water_and_sea_level() {
    // NLCD open water class 11 is water regardless of elevation
    assert!(is_water_sample(Some(11), 50.0));
    assert!(is_water_sample(Some(11), -10.0));

    // NLCD non-water classes (e.g., 42 = Evergreen Forest) are not water even if at sea level
    assert!(!is_water_sample(Some(42), 0.0));
    assert!(!is_water_sample(Some(42), 100.0));

    // Unclassified / no land cover falls back to elevation <= 0.0
    assert!(is_water_sample(None, 0.0));
    assert!(is_water_sample(None, -5.0));
    assert!(!is_water_sample(None, 1.0));
    assert!(is_water_sample(Some(0), 0.0));
    assert!(!is_water_sample(Some(0), 10.0));
}

#[test]
fn test_water_scoring_discounts_points() {
    let score_ctx = ScoreCtx {
        legacy_clutter_penalty: crate::engine::propagation::uses_legacy_clutter_penalty(),
        snr_good: 20.0,
        snr_fair: 10.0,
        snr_marg: 0.0,
        eirp: 33.0,
        ant_gain: 5.0,
        sys_loss: 2.0,
        cov_filter: None,
        lcc: None,
        grade_by_population: false,
        water_weight: 0.1,
        coastline_attenuation: false,
        coastline_falloff_m: 3000.0,
    };

    let mut land_tally = Tally::default();
    let mut water_tally = Tally::default();

    // Strong signal path loss (60 dB -> SNR = 33 - 60 + 5 - 2 - (-100) = 76 dB >= 20.0)
    let land_weight = score_ctx.sample_water_weight(false, 0.0);
    let water_weight = score_ctx.sample_water_weight(true, 0.0);
    score_ctx.tally_path_loss(
        60.0,
        45.0,
        -120.0,
        1.0,
        land_weight,
        BASELINE_NOISE_FLOOR_DBM,
        &mut land_tally,
    );
    score_ctx.tally_path_loss(
        60.0,
        45.0,
        -120.0,
        1.0,
        water_weight,
        BASELINE_NOISE_FLOOR_DBM,
        &mut water_tally,
    );

    assert!((land_tally.score - 1.0).abs() < 1e-6);
    assert!((water_tally.score - 0.1).abs() < 1e-6);
    assert_eq!(land_tally.good, 1);
    assert_eq!(water_tally.good, 1);
}

#[test]
fn test_compute_ray_coastline_distances() {
    // Construct a profile of 64 points, with step = 100m.
    // Let's place land at points 0..10 (0..1000m), water at points 10..20 (1000..2000m),
    // land at points 20..64.
    let mut profile = [0.0f64; PROFILE_POINTS];
    let mut classes = [0u8; PROFILE_POINTS];
    for i in 0..PROFILE_POINTS {
        if (10..20).contains(&i) {
            // Water: class 11
            classes[i] = 11;
            profile[i] = 0.0;
        } else {
            // Land: class 41 (deciduous forest)
            classes[i] = 41;
            profile[i] = 100.0;
        }
    }

    let step_m = 100.0;
    let mut distances = [0.0f64; PROFILE_POINTS];
    let has_water = compute_ray_coastline_distances(&profile, &classes, step_m, &mut distances);

    assert!(has_water);

    // Points outside 10..20 should have dist = 0.0
    assert_eq!(distances[0], 0.0);
    assert_eq!(distances[9], 0.0);
    assert_eq!(distances[20], 0.0);

    // Point 10 is adjacent to land at point 9: distance from shoreline is 1 step = 100m.
    assert_eq!(distances[10], 100.0);
    // Point 11 is 2 steps from point 9: 200m.
    assert_eq!(distances[11], 200.0);
    // Point 19 is adjacent to land at point 20: 100m.
    assert_eq!(distances[19], 100.0);
    // Point 18 is 2 steps from point 20: 200m.
    assert_eq!(distances[18], 200.0);
}

#[test]
fn test_water_coastline_attenuation() {
    let score_ctx = ScoreCtx {
        legacy_clutter_penalty: crate::engine::propagation::uses_legacy_clutter_penalty(),
        snr_good: 20.0,
        snr_fair: 10.0,
        snr_marg: 0.0,
        eirp: 33.0,
        ant_gain: 5.0,
        sys_loss: 2.0,
        cov_filter: None,
        lcc: None,
        grade_by_population: false,
        water_weight: 0.10,
        coastline_attenuation: true,
        coastline_falloff_m: 3000.0,
    };

    // Land is always 1.0
    assert_eq!(score_ctx.sample_water_weight(false, 5000.0), 1.0);

    // Water right at shoreline (dist <= 0) gets 1.0
    assert_eq!(score_ctx.sample_water_weight(true, 0.0), 1.0);

    // Water at 3000m (1 falloff distance) gets 0.10 + 0.90 * e^-1 ~ 0.10 + 0.90 * 0.367879 = 0.43109
    let weight_3km = score_ctx.sample_water_weight(true, 3000.0);
    let expected_3km = 0.10 + 0.90 * (-1.0f64).exp();
    assert!((weight_3km - expected_3km).abs() < 1e-4);

    // Deep ocean (dist -> inf) falls off to floor (0.10)
    let weight_far = score_ctx.sample_water_weight(true, 100_000.0);
    assert!((weight_far - 0.10).abs() < 1e-4);
}

#[test]
fn reference_receiver_sits_near_thermal_not_at_the_grade_threshold() {
    let receiver = ReferenceReceiver::default();
    assert!((receiver.resolved_noise_figure_db() - REFERENCE_NOISE_FIGURE_DB).abs() < 1e-9);

    // The trap this guards: deriving the figure from the sensitivity puts
    // the reference front end ~23 dB above thermal, and nothing the ambient
    // model can produce at UHF lifts a floor that high. A toggle that
    // promises to move the floor would then never move it.
    let derived = ReferenceReceiver {
        noise_figure_db: None,
        ..ReferenceReceiver::default()
    };
    assert!(derived.resolved_noise_figure_db() > 20.0);
}

#[test]
fn candidate_noise_floor_is_the_baseline_when_a_scan_is_canceled() {
    let cancel = AtomicU64::new(7);
    let model = SiteNoiseModel::new(
        Arc::new(crate::engine::landcover::LandCoverManager::new(None)),
        None,
        crate::engine::ambient_noise::AmbientNoiseConfig::default(),
        ReferenceReceiver::default(),
    );
    // A stale version makes the land-cover sampler return empty without
    // fetching anything, so this also pins that a canceled scan neither
    // downloads tiles nor invents a penalty from the empty result.
    let floor = model.noise_floor_dbm(37.5, -122.0, 915.0, Some(&cancel), 8);
    assert!((floor - BASELINE_NOISE_FLOOR_DBM).abs() < 1e-9);
    let mut selected = model;
    selected.receiver = ReferenceReceiver {
        sensitivity_dbm: -87.0,
        noise_equivalent_bandwidth_hz: 25_000.0,
        noise_figure_db: Some(3.0),
    };
    assert_eq!(
        selected.noise_floor_dbm(37.5, -122.0, 915.0, Some(&cancel), 8),
        -87.0
    );
}

#[test]
fn atmospheric_site_noise_uses_actual_receiver_and_compatible_measurements() {
    let root = tempfile::tempdir().unwrap();
    let cancel = AtomicU64::new(7);
    let mut model = SiteNoiseModel::new(
        Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
            root.path().into(),
        ))),
        None,
        crate::engine::ambient_noise::AmbientNoiseConfig::default(),
        ReferenceReceiver::default(),
    );
    let baseline = -92.125;
    assert_eq!(
        model
            .receiver_noise_floor_dbm((40.0, 165.0), 25.0, baseline, Some(&cancel), 8)
            .to_bits(),
        baseline.to_bits()
    );
    model.config.atmospheric =
        Some(crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(1, 0));
    let first = model.receiver_noise_floor_dbm((40.0, 165.0), 25.0, baseline, Some(&cancel), 8);
    let second = model.receiver_noise_floor_dbm((0.0, 0.0), 25.0, baseline, Some(&cancel), 8);
    assert!(first.is_finite() && second.is_finite());
    assert!(
        (first - second).abs() > 1e-6,
        "Different receiving locations must not reuse candidate-origin atmospheric noise"
    );
    assert!(
        model
            .receiver_noise_floor_dbm((40.0, 165.0), 915.0, baseline, Some(&cancel), 8)
            .is_nan()
    );
    let mut radio = crate::graph::models::NodeProfile::default().resolve(None);
    radio.equipment_configuration_id = "reference-radio".into();
    radio.measured_noise_floors.push(serde_json::from_value(serde_json::json!({"center_frequency_hz":25000000.0,"noise_equivalent_bandwidth_hz":radio.noise_equivalent_bandwidth_hz,"equipment_configuration_id":"reference-radio","value_dbm":-73.0})).unwrap());
    model.receiver_radio = Some(radio);
    assert_eq!(
        model.receiver_noise_floor_dbm((40.0, 165.0), 25.0, baseline, Some(&cancel), 8),
        -73.0
    );
    assert_eq!(
        model.receiver_noise_floor_dbm((0.0, 0.0), 25.0, baseline, Some(&cancel), 8),
        -73.0
    );
}

#[test]
fn scan_points_for_bounds_fills_all_quadrants_and_corners() {
    // A typical map viewport covering a non-square area
    let bounds = (-122.5, 47.3, -122.0, 47.7);
    let sf_res = 500.0;
    let points = scan_points_for_bounds(bounds, sf_res);
    assert!(!points.is_empty(), "Scan points must not be empty");

    let (min_lon, min_lat, max_lon, max_lat) = bounds;
    let mid_lat = (min_lat + max_lat) * 0.5;
    let mid_lon = (min_lon + max_lon) * 0.5;

    // All points must lie within the requested bounding box
    assert!(
        points.iter().all(|&(lat, lon)| lat >= min_lat
            && lat <= max_lat
            && lon >= min_lon
            && lon <= max_lon),
        "All generated scan points must be within bounds"
    );

    // Every quadrant must have points — a diagonal stripe bug would leave
    // the off-diagonal quadrants (NW and SE) completely empty.
    let sw_count = points
        .iter()
        .filter(|&&(lat, lon)| lat < mid_lat && lon < mid_lon)
        .count();
    let se_count = points
        .iter()
        .filter(|&&(lat, lon)| lat < mid_lat && lon > mid_lon)
        .count();
    let nw_count = points
        .iter()
        .filter(|&&(lat, lon)| lat > mid_lat && lon < mid_lon)
        .count();
    let ne_count = points
        .iter()
        .filter(|&&(lat, lon)| lat > mid_lat && lon > mid_lon)
        .count();

    assert!(
        sw_count > 10,
        "SW quadrant must have points, got {sw_count}"
    );
    assert!(
        se_count > 10,
        "SE quadrant must have points, got {se_count}"
    );
    assert!(
        nw_count > 10,
        "NW quadrant must have points, got {nw_count}"
    );
    assert!(
        ne_count > 10,
        "NE quadrant must have points, got {ne_count}"
    );

    // The distance from each corner of the bounding box to the nearest
    // generated candidate must be on the order of the grid spacing (not kilometers away).
    let corners = [
        (min_lat, min_lon),
        (min_lat, max_lon),
        (max_lat, min_lon),
        (max_lat, max_lon),
    ];
    for &(c_lat, c_lon) in &corners {
        let min_dist_m = points
            .iter()
            .map(|&(lat, lon)| crate::engine::terrain::haversine_distance_m(c_lat, c_lon, lat, lon))
            .fold(f64::INFINITY, f64::min);
        assert!(
            min_dist_m <= sf_res * 2.5,
            "Corner ({c_lat}, {c_lon}) was {min_dist_m:.1}m from nearest point (expected <= {}m)",
            sf_res * 2.5
        );
    }
}

/// Candidate centers must be exact global-lattice cell centers, so the global binning used by
/// coverage filtering and cluster suppression maps each one back to itself — at any latitude.
#[test]
fn scan_points_round_trip_through_the_global_lattice() {
    for &(bounds, res) in &[
        ((-122.5, 47.3, -122.0, 47.7), 500.0),
        ((-122.35, 47.55, -122.30, 47.58), 50.0),
        ((10.0, -33.9, 10.2, -33.7), 200.0),
        ((-0.05, -0.05, 0.05, 0.05), 100.0),
    ] {
        let points = scan_points_for_bounds(bounds, res);
        assert!(!points.is_empty());
        for &(lat, lon) in &points {
            let (q, r) = latlon_to_hex_global(lat, lon, res);
            assert_eq!(hex_to_latlon_global(q, r, res), (lat, lon));
        }
        // Deterministic: same inputs, same ordered output.
        assert_eq!(points, scan_points_for_bounds(bounds, res));
    }
}

#[test]
fn subdivided_children_land_on_the_global_child_lattice() {
    let parent_res = 90.0;
    let child_res = parent_res * SUBDIVISION_RESOLUTION_RATIO;
    let (q, r) = latlon_to_hex_global(47.6, -122.3, parent_res);
    let (lat, lon) = hex_to_latlon_global(q, r, parent_res);
    let children = subdivide_hex(lat, lon, parent_res);
    assert_eq!(children.len(), 7);
    for &(clat, clon) in &children {
        let (cq, cr) = latlon_to_hex_global(clat, clon, child_res);
        assert_eq!(hex_to_latlon_global(cq, cr, child_res), (clat, clon));
    }
    assert!(
        children.contains(&(lat, lon)) || {
            let (cq, cr) = latlon_to_hex_global(lat, lon, child_res);
            children.contains(&hex_to_latlon_global(cq, cr, child_res))
        }
    );
}

#[test]
fn scan_points_for_bounds_handles_degenerate_or_invalid_inputs() {
    assert!(scan_points_for_bounds((-122.0, 47.0, -122.0, 47.0), 100.0).is_empty());
    assert!(scan_points_for_bounds((-122.0, 47.0, -122.5, 47.5), 0.0).is_empty());
    assert!(scan_points_for_bounds((-122.0, 47.0, -122.5, 47.5), -50.0).is_empty());
    assert!(scan_points_for_bounds((f64::NAN, 47.0, -122.0, 47.5), 100.0).is_empty());
}

#[test]
fn narrow_scan_visits_only_its_fixed_lattice_centers() {
    // Under a tenth of a hex wide, but close to a pole-to-pole scan height.
    let bounds = (-0.00001, -80.0, 0.00001, 80.0);
    let points = scan_points_for_bounds(bounds, 75.0);
    assert_eq!(points.len() as u64, count_scan_points(bounds, 75.0));
    assert!(!points.is_empty());
    assert!(
        points
            .iter()
            .all(|&(lat, lon)| (-80.0..=80.0).contains(&lat) && lon.abs() <= 0.00001)
    );
    assert!(points.windows(2).all(|pair| {
        let cell = |(lat, lon)| latlon_to_hex_global(lat, lon, 75.0);
        cell(pair[0]) < cell(pair[1])
    }));
}

#[test]
fn boundary_centers_match_the_live_scan_when_inverse_arithmetic_rounds() {
    let resolution = 551.1099857273626;
    let (south, west) = hex_to_latlon_global(-665, -472, resolution);
    let (north, east) = hex_to_latlon_global(-657, -466, resolution);
    let bounds = (west, south, east, north);
    let points = scan_points_for_bounds(bounds, resolution);
    assert_eq!(count_scan_points(bounds, resolution), points.len() as u64);
}

#[test]
fn score_target_margins_covers_all_modes_and_close_in_trap() {
    let thresholds = [20.0, 10.0, 0.0];
    let close_in_trap = [75.0, -25.0];
    let balanced_site = [22.0, 22.0];

    // Balanced caps each target at Good (+0.01 above Good), so balanced_site beats close_in_trap.
    let trap_balanced =
        score_target_margins(&close_in_trap, TargetScoringMode::Balanced, thresholds);
    let good_balanced =
        score_target_margins(&balanced_site, TargetScoringMode::Balanced, thresholds);
    assert!(good_balanced > trap_balanced);
    assert!((trap_balanced - 20.55).abs() < 1e-9);
    assert!((good_balanced - 40.04).abs() < 1e-9);

    // Tie-breaking above Good still preserves higher margin preference.
    let stronger = score_target_margins(&[25.0, 25.0], TargetScoringMode::Balanced, thresholds);
    assert!(stronger > good_balanced);

    // Minimum picks the weakest target.
    assert_eq!(
        score_target_margins(&close_in_trap, TargetScoringMode::Minimum, thresholds),
        -25.0
    );
    assert_eq!(
        score_target_margins(&balanced_site, TargetScoringMode::Minimum, thresholds),
        22.0
    );

    // Mean averages raw fade margins.
    assert_eq!(
        score_target_margins(&close_in_trap, TargetScoringMode::Mean, thresholds),
        25.0
    );

    // UsableSum sums margin above Marginal, clamping unreached targets to 0.
    assert_eq!(
        score_target_margins(&close_in_trap, TargetScoringMode::UsableSum, thresholds),
        75.0
    );
    assert_eq!(
        score_target_margins(&balanced_site, TargetScoringMode::UsableSum, thresholds),
        44.0
    );
}

#[test]
fn required_terrain_bounds_for_targets_expands_to_include_distant_targets() {
    let bounds = required_terrain_bounds_for_targets(
        (-122.1, 47.3, -122.0, 47.4),
        None,
        &[(48.0, -121.0)],
        1_000.0,
    );
    assert!(bounds.north > 48.0);
    assert!(bounds.east > -121.0);
    assert!(bounds.south < 47.3);
    assert!(bounds.west < -122.1);
}

#[test]
fn missing_target_land_cover_deduplicates_acquisition_across_wrapped_paths() {
    use crate::engine::download_tracker::{self, TestOfflineScope};
    let _scope = TestOfflineScope::new();
    let flag = Arc::new(AtomicU64::new(42));
    let acquisition = TargetLandCoverAcquisition::new(
        flag.clone(),
        42,
        download_tracker::current_download_generation(),
    );
    assert!(!acquisition.fetch_degree((0.0, 179.95), || panic!("offline acquired a source")));
    download_tracker::set_offline(false);
    let requested = std::sync::Mutex::new(std::collections::BTreeSet::new());
    // The fixture holds the download test lock. Dedicated workers keep it
    // independent of other tests that are using Rayon's shared pool.
    std::thread::scope(|scope| {
        for lane in 0..4 {
            let acquisition = &acquisition;
            let requested = &requested;
            scope.spawn(move || {
                for index in (lane..101).step_by(4) {
                    let point = crate::engine::terrain::profile_point(
                        (0.0, 179.95),
                        (0.0, -179.95),
                        f64::from(index) / 100.0,
                    );
                    assert!(acquisition.fetch_degree(point, || {
                        assert!(requested.lock().unwrap().insert(point.1.floor() as i32));
                    }));
                }
            });
        }
    });
    assert_eq!(
        *requested.lock().unwrap(),
        std::collections::BTreeSet::from([-180, 179])
    );
    flag.store(43, Ordering::Relaxed);
    assert!(!acquisition.fetch_degree((0.0, 0.0), || panic!("canceled scan acquired a source")));
}

#[test]
fn target_land_cover_requests_stop_at_the_per_scan_limit() {
    use crate::engine::download_tracker::{self, TestOfflineScope};
    let _scope = TestOfflineScope::new();
    download_tracker::set_offline(false);
    let flag = Arc::new(AtomicU64::new(4));
    let acquisition =
        TargetLandCoverAcquisition::new(flag, 4, download_tracker::current_download_generation());
    let point = |index: usize| ((index / 360) as f64 + 0.5, (index % 360) as f64 - 179.5);
    for index in 0..MAX_TARGET_LAND_COVER_DEGREES {
        assert!(acquisition.fetch_degree(point(index), || {}));
    }
    assert!(
        !acquisition.fetch_degree(point(MAX_TARGET_LAND_COVER_DEGREES), || panic!(
            "request beyond limit"
        ))
    );
    assert!(acquisition.limit_reached.load(Ordering::Relaxed));
    assert!(acquisition.fetch_degree(point(0), || panic!("repeated a finished request")));
}

#[test]
fn target_points_scan_evaluates_direct_paths_and_enforces_min_margin() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_root, terrain, landcover) = flat_cached_sources();

    let run = |mode: TargetScoringMode, direction, min_margin: Option<f64>, backend: &str| {
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut snapshot = crate::engine::site_assumptions::test_snapshot();
        snapshot.backend = backend.into();
        snapshot.terrain_sources = serde_json::to_value(terrain.config()).unwrap();
        snapshot.cluster_radius = 0;
        snapshot.bounds = (-78.755, 43.245, -78.745, 43.255);
        let mut rx = SiteFinderRadioAssumptions::default().receiver;
        rx.tx_power_dbm = -80.0;
        snapshot.target_points = Some(TargetPointsAssumptions {
            mode,
            direction,
            min_fade_margin_db: min_margin,
            targets: vec![
                ResolvedSiteTarget {
                    label: "Near target".into(),
                    lat: 43.251,
                    lon: -78.749,
                    source_node_id: None,
                    uses_node_radio: false,
                    receiver: rx.clone(),
                },
                ResolvedSiteTarget {
                    label: "Node target".into(),
                    lat: 43.253,
                    lon: -78.747,
                    source_node_id: Some(7),
                    uses_node_radio: true,
                    receiver: rx,
                },
            ],
        });
        run_site_finder(
            snapshot.bounds,
            Some(vec![(43.25, -78.75)]),
            100.0,
            500.0,
            915.0,
            20.0,
            10.0,
            0.0,
            terrain.clone(),
            None,
            sender,
            Arc::new(AtomicU64::new(1)),
            1,
            None,
            landcover.clone(),
            Default::default(),
            false,
            SiteSampleMode::HexCenter,
            None,
            None,
            1.0,
            false,
            3000.0,
            crate::jobs::Wake::noop(),
            None,
            snapshot.radio.clone(),
            snapshot.propagation.clone(),
            Some(snapshot),
            None,
        );
        loop {
            let update = receiver
                .recv_timeout(Duration::from_secs(30))
                .expect("target scan must finish");
            if update.is_finished {
                return update;
            }
        }
    };

    // Fast mode is rejected cleanly.
    let fast = run(
        TargetScoringMode::Balanced,
        SiteTargetDirection::Downlink,
        None,
        SiteScanMode::Fast.backend_identity(),
    );
    assert!(matches!(fast.phase, Some(SiteFinderPhase::Failed(_))));

    // Full quality succeeds and records per-target margins.
    let ok = run(
        TargetScoringMode::Mean,
        SiteTargetDirection::Downlink,
        Some(0.0),
        "cpu",
    );
    assert!(ok.phase.is_none());
    assert_eq!(ok.results.len(), 1);
    let res = &ok.results[0];
    let calc = res
        .target_points
        .as_ref()
        .expect("target breakdown present");
    assert_eq!(calc.targets.len(), 2);
    assert!(calc.targets.iter().all(|t| t.fade_margin_db.is_some()));
    assert!((res.base_score - calc.raw_score as f32).abs() < 1e-4);

    // Very high min fade margin excludes the candidate.
    let two_way = run(
        TargetScoringMode::Mean,
        SiteTargetDirection::TwoWay,
        None,
        "cpu",
    );
    let calc = two_way.results[0].target_points.as_ref().unwrap();
    assert!(calc.targets.iter().all(|target| {
        target.downlink_margin_db.unwrap() > 0.0
            && target.uplink_margin_db.unwrap() < 0.0
            && target.fade_margin_db == target.uplink_margin_db
    }));
    let filtered = run(
        TargetScoringMode::Minimum,
        SiteTargetDirection::TwoWay,
        Some(0.0),
        "cpu",
    );
    assert!(filtered.phase.is_none());
    assert!(filtered.results.is_empty());
    assert!(
        filtered
            .assumptions
            .as_ref()
            .unwrap()
            .data_availability
            .contains("1 below minimum fade margin")
    );
}

#[test]
fn prepared_and_worker_profile_sampling_match_blocking_profiles() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_root, terrain, _landcover) = flat_cached_sources();
    let cancel = AtomicU64::new(1);
    let prepared =
        prepare_terrain_for_candidates(&terrain, &[(43.25, -78.75)], &[], 500.0, &cancel, 1)
            .expect("prepared terrain circle should succeed on cached flat fixture");

    let reference =
        terrain.generate_profile_samples(43.25, -78.75, 43.254, -78.745, 32, Some(&cancel), 1);
    let from_prepared = sample_profile_with_prepared(
        &terrain,
        Some(&prepared),
        43.25,
        -78.75,
        43.254,
        -78.745,
        32,
        &cancel,
        1,
    );
    let from_worker = sample_profile_with_prepared(
        &terrain, None, 43.25, -78.75, 43.254, -78.745, 32, &cancel, 1,
    );

    assert_eq!(reference.len(), 32);
    assert_eq!(from_prepared.len(), 32);
    assert_eq!(from_worker.len(), 32);
    for ((expected, got_prepared), got_worker) in
        reference.iter().zip(&from_prepared).zip(&from_worker)
    {
        assert_eq!(expected.source, got_prepared.source);
        assert_eq!(
            expected.elevation_m.to_bits(),
            got_prepared.elevation_m.to_bits()
        );
        assert_eq!(expected.source, got_worker.source);
        assert_eq!(
            expected.elevation_m.to_bits(),
            got_worker.elevation_m.to_bits()
        );
    }
}

#[test]
fn target_points_fspl_gate_and_hardest_first_order_preserve_target_records() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_root, terrain, landcover) = flat_cached_sources();

    let near = crate::engine::site_assumptions::ResolvedSiteTarget {
        label: "Near".into(),
        lat: 43.251,
        lon: -78.750,
        source_node_id: None,
        uses_node_radio: false,
        receiver: SiteFinderRadioAssumptions::legacy_default().receiver,
    };
    let mid = crate::engine::site_assumptions::ResolvedSiteTarget {
        label: "Mid".into(),
        lat: 43.260,
        lon: -78.745,
        source_node_id: None,
        uses_node_radio: false,
        receiver: SiteFinderRadioAssumptions::legacy_default().receiver,
    };

    let run = |min_margin: Option<f64>,
               propagation: crate::engine::propagation::PropagationSettings| {
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut snapshot = crate::engine::site_assumptions::test_snapshot();
        snapshot.backend = "cpu".into();
        snapshot.propagation = propagation;
        snapshot.terrain_sources = serde_json::to_value(terrain.config()).unwrap();
        snapshot.cluster_radius = 0;
        snapshot.bounds = (-78.8, 43.2, -78.7, 43.3);
        snapshot.target_points = Some(TargetPointsAssumptions {
            mode: TargetScoringMode::Balanced,
            direction: SiteTargetDirection::Downlink,
            min_fade_margin_db: min_margin,
            targets: vec![near.clone(), mid.clone()],
        });
        run_site_finder(
            snapshot.bounds,
            Some(vec![(43.250, -78.750)]),
            100.0,
            1500.0,
            915.0,
            20.0,
            10.0,
            0.0,
            terrain.clone(),
            None,
            sender,
            Arc::new(AtomicU64::new(1)),
            1,
            None,
            landcover.clone(),
            Default::default(),
            false,
            SiteSampleMode::HexCenter,
            None,
            None,
            1.0,
            false,
            3000.0,
            crate::jobs::Wake::noop(),
            None,
            snapshot.radio.clone(),
            snapshot.propagation.clone(),
            Some(snapshot),
            None,
        );
        loop {
            let update = receiver.recv_timeout(Duration::from_secs(30)).unwrap();
            if update.is_finished {
                return update;
            }
        }
    };

    // Qualifying candidate preserves exact [0, 1] target order even when re-ordered internally.
    let passed = run(Some(0.0), Default::default());
    assert_eq!(passed.results.len(), 1);
    let targets = &passed.results[0].target_points.as_ref().unwrap().targets;
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].target_index, 0);
    assert_eq!(targets[1].target_index, 1);
    assert!(targets[0].distance_m < targets[1].distance_m);

    // Candidate rejected by FSPL gate when min margin exceeds free-space ceiling.
    let gated = run(Some(180.0), Default::default());
    assert!(gated.results.is_empty());
    assert!(
        gated
            .assumptions
            .as_ref()
            .unwrap()
            .data_availability
            .contains("1 below minimum fade margin")
    );

    // Non-legacy ITM disables the optimistic FSPL gate, yet still enforces min_fade_margin_db.
    let mut custom_itm = crate::engine::propagation::PropagationSettings::default();
    custom_itm.itm.reliability_percent = 90.0;
    assert!(!custom_itm.supports_optimistic_fspl_gate());
    let custom = run(Some(180.0), custom_itm);
    assert!(custom.results.is_empty());
    assert!(
        custom
            .assumptions
            .as_ref()
            .unwrap()
            .data_availability
            .contains("1 below minimum fade margin")
    );
}

#[test]
fn placement_constraints_recheck() {
    use super::constraints::{PlacementInput, PlacementRules, PlacementSettings, SiteFacts};
    use crate::vector_layers::{VectorFeature, VectorGeometry, VectorOverlay};

    let square = |r: f64| vec![(-r, -r), (-r, r), (r, r), (r, -r), (-r, -r)];
    let layer = |hole| VectorOverlay {
        id: "area".to_string(),
        features: Arc::new(vec![VectorFeature {
            name: None,
            geometry: VectorGeometry::Polygon {
                exterior: square(1.0),
                interiors: vec![square(hole)],
            },
        }]),
        ..Default::default()
    };
    let capture = |hole| {
        PlacementInput::capture(
            &PlacementSettings {
                include: Some("area".into()),
                ..Default::default()
            },
            &[layer(hole)],
        )
        .unwrap()
    };
    let rules = PlacementRules::compile(&capture(0.2), &|| false).unwrap();
    let pin = SiteFacts::new(0.5, 0.0, 5.0);
    let eligible_before_move = rules.evaluate(&pin).accepted();
    let eligible_after_move = rules.evaluate(&SiteFacts::new(1.5, 0.0, 5.0)).accepted();
    assert!(eligible_before_move && !eligible_after_move);
    assert!(!rules.evaluate(&SiteFacts::new(0.0, 0.0, 5.0)).accepted());
    let relinked = PlacementRules::compile(&capture(0.7), &|| false).unwrap();
    assert_ne!(rules.digest(), relinked.digest());
    assert!(!relinked.evaluate(&pin).accepted());
}

#[test]
fn placement_constraints_recheck_scan_refinement_and_chain() {
    use super::constraints::{PlacementInput, PlacementSettings};
    use crate::repeater_path::{self, RepeaterCandidateMode, SuppliedRepeaterCandidate};
    use crate::vector_layers::{VectorFeature, VectorGeometry, VectorOverlay};
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (root, terrain, landcover) = flat_cached_sources();
    let mut base = crate::engine::site_assumptions::test_snapshot();
    base.backend = "cpu".into();
    base.cluster_radius = 0;
    base.exclude_fully_water = false;
    base.sampling = SiteSampleMode::HexCenter;
    base.bounds = (-78.752, 43.248, -78.748, 43.252);
    base.target_points = Some(TargetPointsAssumptions {
        mode: TargetScoringMode::Balanced,
        direction: SiteTargetDirection::Downlink,
        min_fade_margin_db: None,
        targets: vec![ResolvedSiteTarget::point(
            "Near".into(),
            43.2501,
            -78.7499,
            &base.radio.receiver,
        )],
    });
    let run =
        |snapshot: SiteScanAssumptions, points: Option<Vec<(f64, f64)>>, input: PlacementInput| {
            let (sender, receiver) = std::sync::mpsc::channel();
            let publication = SiteScanPublication::headless_with_cached_water(Default::default())
                .with_placement(input);
            run_site_finder(
                snapshot.bounds,
                points,
                100.,
                500.,
                915.,
                20.,
                10.,
                0.,
                terrain.clone(),
                None,
                sender,
                Arc::new(AtomicU64::new(1)),
                1,
                None,
                landcover.clone(),
                Default::default(),
                false,
                SiteSampleMode::HexCenter,
                None,
                None,
                1.,
                false,
                3000.,
                crate::jobs::Wake::noop(),
                None,
                snapshot.radio.clone(),
                snapshot.propagation.clone(),
                Some(snapshot),
                Some(publication),
            );
            loop {
                let update = receiver.recv_timeout(Duration::from_secs(30)).unwrap();
                if update.is_finished {
                    return update;
                }
            }
        };
    let incomplete = PlacementInput::capture(
        &PlacementSettings {
            require_permission: true,
            budget: Some(12.),
            max_access_m: Some(100.),
            ..Default::default()
        },
        &[],
    )
    .unwrap();
    let review = run(base.clone(), None, incomplete);
    let report = review.assumptions.unwrap().placement.unwrap();
    assert!(review.results.is_empty() && report.needs_review > 0);
    for reason in ["permission", "access", "cost"] {
        assert!(report.summary().contains(reason));
    }
    let free = run(base.clone(), None, Default::default());
    let top = top_site_results(&free.results, 2);
    assert_eq!(top.len(), 2);
    let (lat, lon) = (top[0].lat, top[0].lon);
    let slope = PlacementInput::capture(
        &PlacementSettings {
            max_slope_deg: Some(1.),
            ..Default::default()
        },
        &[],
    )
    .unwrap();
    let on_flat = run(base.clone(), None, slope.clone());
    let flat_saved = on_flat.assumptions.unwrap();
    assert!(!on_flat.results.is_empty());
    assert!(
        flat_saved
            .placement
            .as_ref()
            .unwrap()
            .terrain_current(&terrain)
    );
    terrain.local_source_store().replace(Vec::new()).unwrap();
    assert!(
        !flat_saved
            .placement
            .as_ref()
            .unwrap()
            .terrain_current(&terrain)
    );
    let stale = run(flat_saved, Some(vec![(lat, lon)]), slope);
    assert!(matches!(stale.phase, Some(SiteFinderPhase::Failed(_))));
    assert!(stale.results.is_empty());
    let ring = |d: f64| {
        vec![
            (lat - d, lon - d),
            (lat - d, lon + d),
            (lat + d, lon + d),
            (lat + d, lon - d),
        ]
    };
    let layer = VectorOverlay {
        id: "permitted".into(),
        features: Arc::new(vec![VectorFeature {
            name: None,
            geometry: VectorGeometry::Polygon {
                exterior: ring(0.02),
                interiors: vec![ring(0.0001)],
            },
        }]),
        ..Default::default()
    };
    let settings = PlacementSettings {
        include: Some(layer.id.clone()),
        ..Default::default()
    };
    let input = PlacementInput::capture(&settings, std::slice::from_ref(&layer)).unwrap();
    let coarse = run(base, None, input.clone());
    assert_eq!(coarse.results.len(), free.results.len() - 1);
    assert!(coarse.results.iter().all(|s| (s.lat, s.lon) != (lat, lon)));
    let saved = coarse.assumptions.unwrap();
    assert_eq!(saved.placement.as_ref().unwrap().rejected, 1);
    let restored: SiteScanAssumptions =
        serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
    restored.validate().unwrap();
    assert_eq!(
        restored.placement.as_ref().unwrap().digest,
        saved.placement.as_ref().unwrap().digest
    );
    assert!(restored.placement.unwrap().input.is_none());
    let children = Some(vec![(lat, lon), (top[1].lat, top[1].lon)]);
    let refined = run(saved.clone(), children.clone(), input.clone());
    assert_eq!(refined.results.len(), 1);
    assert_eq!(refined.results[0].lat, top[1].lat);
    assert_eq!(refined.results[0].lon, top[1].lon);
    let mut replacement = layer.clone();
    replacement.features = Arc::new(vec![VectorFeature {
        name: None,
        geometry: VectorGeometry::Polygon {
            exterior: ring(0.02),
            interiors: vec![ring(0.01)],
        },
    }]);
    assert!(!input.current(&settings, std::slice::from_ref(&replacement)));
    let changed = PlacementInput::capture(&settings, &[replacement]).unwrap();
    let stale = run(saved, children, changed);
    assert!(matches!(stale.phase, Some(SiteFinderPhase::Failed(_))));
    let source = crate::graph::models::NodeProfile {
        lat: lat - 0.01,
        lon,
        ..Default::default()
    };
    let target = crate::graph::models::NodeProfile {
        lat: lat + 0.01,
        lon,
        ..Default::default()
    };
    let request = repeater_path::SearchRequest {
        placement: input,
        source_rf: source.resolve(None),
        target_rf: target.resolve(None),
        template: source.resolve(None),
        source,
        target,
        candidate_mode: RepeaterCandidateMode::Supplied(vec![SuppliedRepeaterCandidate {
            id: "winner".into(),
            lat,
            lon,
            provenance: "fixture".into(),
        }]),
        exclusions: Vec::new(),
        frequency_mhz: 915.,
        max_hop_m: 1500.,
        minimum_margin_db: 0.,
        allowed_classes: [42].into_iter().collect(),
        land_cover_config: Default::default(),
        propagation_settings: Default::default(),
        ambient_noise_config: Default::default(),
        snr_marginal_db: 0.,
        source_system: None,
        target_system: None,
    };
    let population =
        crate::engine::population::PopulationManager::new(Some(root.path().to_path_buf()));
    let error = repeater_path::solve(
        request,
        &terrain,
        &landcover,
        &population,
        &AtomicU64::new(repeater_path::ACTIVE),
    )
    .err()
    .unwrap();
    assert!(
        error.contains("No feasible placement") && error.contains("hole"),
        "{error}"
    );
}

#[test]
fn placement_constraints_recheck_access_cost_permission_and_budget() {
    use super::constraints::*;
    use crate::vector_layers::{VectorFeature, VectorGeometry, VectorOverlay};
    let layer = VectorOverlay {
        id: "access".into(),
        features: Arc::new(vec![
            VectorFeature {
                name: None,
                geometry: VectorGeometry::Point {
                    lat: 80.,
                    lon: 180.,
                },
            },
            VectorFeature {
                name: None,
                geometry: VectorGeometry::LineString {
                    points: vec![(80., 179.99), (80., -179.99)],
                },
            },
            VectorFeature {
                name: None,
                geometry: VectorGeometry::Polygon {
                    exterior: vec![(79., 179.), (81., 179.), (81., -179.), (79., -179.)],
                    interiors: vec![],
                },
            },
        ]),
        ..Default::default()
    };
    let compile = |s| {
        PlacementRules::compile(
            &PlacementInput::capture(&s, std::slice::from_ref(&layer)).unwrap(),
            &|| false,
        )
        .unwrap()
    };
    let mut settings = PlacementSettings {
        require_permission: true,
        max_access_m: Some(30.),
        max_slope_deg: Some(10.),
        max_height_m: Some(8.),
        kits: Some(2),
        budget: Some(50.),
        ..Default::default()
    };
    let site = SiteFacts::new(80., 180., 5.);
    let pending = compile(settings.clone()).evaluate(&site);
    assert!(matches!(pending, PlacementDecision::NeedsReview(_)));
    for reason in ["access", "permission", "slope", "cost"] {
        assert!(pending.reason().contains(reason));
    }
    settings.roads = Some(layer.id.clone());
    settings.hosts = Some(layer.id.clone());
    settings.include = Some(layer.id.clone());
    settings.cost_per_site = Some(30.);
    let valid = SiteFacts {
        slope_deg: Some(9.),
        ..site
    };
    let rules = compile(settings.clone());
    assert!(rules.evaluate(&valid).accepted());
    assert!(
        !rules
            .evaluate(&SiteFacts {
                height_m: 10.,
                ..valid
            })
            .accepted()
    );
    assert!(
        !rules
            .evaluate(&SiteFacts {
                slope_deg: Some(11.),
                ..valid
            })
            .accepted()
    );
    assert!(
        rules
            .evaluate_group(&[valid, valid])
            .reason()
            .contains("budget")
    );
    assert!(rules.evaluate_group(&[valid; 3]).reason().contains("Kit"));
    settings.exclude = Some(layer.id.clone());
    assert!(
        compile(settings)
            .evaluate(&valid)
            .reason()
            .contains("Excluded")
    );
    assert!(PlacementRules::compile(&Default::default(), &|| true).is_err());
}

#[test]
fn placement_constraints_recheck_cancellation_and_limits() {
    use super::constraints::{PlacementInput, PlacementRules, PlacementSettings};
    use crate::vector_layers::{VectorFeature, VectorGeometry, VectorOverlay};
    use std::cell::Cell;
    use std::time::Instant;
    let source = |count| VectorOverlay {
        id: "hosts".into(),
        features: Arc::new(
            (0..count)
                .map(|i| VectorFeature {
                    name: None,
                    geometry: VectorGeometry::Point {
                        lat: 0.,
                        lon: f64::from(i) * 0.001,
                    },
                })
                .collect(),
        ),
        ..Default::default()
    };
    let settings = PlacementSettings {
        hosts: Some("hosts".into()),
        ..Default::default()
    };
    let input = PlacementInput::capture(&settings, &[source(4096)]).unwrap();
    let checks = Cell::new(0);
    let stopped = Cell::new(None);
    let result = PlacementRules::compile(&input, &|| {
        checks.set(checks.get() + 1);
        if checks.get() == 2048 {
            stopped.set(Some(Instant::now()));
            return true;
        }
        false
    });
    let latency = stopped.get().unwrap().elapsed();
    assert!(result.is_err());
    assert_eq!(checks.get(), 2048);
    let started = Instant::now();
    let rules = PlacementRules::compile(&input, &|| false).unwrap();
    eprintln!(
        "4,096 hosts compiled in {:?}, cancellation returned in {latency:?}",
        started.elapsed()
    );
    assert_eq!(rules.hosts().len(), 4096);
    let oversized = PlacementInput::capture(&settings, &[source(4097)]).unwrap();
    assert!(PlacementRules::compile(&oversized, &|| false).is_err());
}

#[test]
fn placement_fix1_decimal_cost_equality_and_excess() {
    use super::constraints::*;
    let price = |cost| {
        let input = PlacementInput::capture(
            &PlacementSettings {
                cost_per_site: Some(cost),
                budget: Some(0.30),
                ..Default::default()
            },
            &[],
        )
        .unwrap();
        let rules = PlacementRules::compile(&input, &|| false).unwrap();
        rules.evaluate_group(&[SiteFacts::new(0., 0., 6.); 3])
    };
    assert!(price(0.10).accepted());
    assert!(!price(0.100_000_001).accepted());
    assert!(!price(0.11).accepted());
}

#[test]
fn placement_fix2_invalid_cost_needs_review_unless_known_costs_exceed_budget() {
    use super::constraints::*;
    let rules = |budget| {
        let input = PlacementInput::capture(
            &PlacementSettings {
                cost_per_site: Some(0.15),
                budget: Some(budget),
                ..Default::default()
            },
            &[],
        )
        .unwrap();
        PlacementRules::compile(&input, &|| false).unwrap()
    };
    let site = |cost| SiteFacts {
        installation_cost: Some(cost),
        ..SiteFacts::new(0., 0., 6.)
    };
    let limited = rules(0.30);
    let missing = PlacementDecision::NeedsReview(vec!["installation cost unavailable"]);
    let exceeded = PlacementDecision::Rejected("Combined installation budget exceeded");
    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.] {
        let unknown = site(invalid);
        assert_eq!(limited.evaluate(&unknown), missing);
        assert_eq!(limited.evaluate_group(&[site(0.30), unknown]), missing);
        assert_eq!(
            limited.evaluate_group(&[site(0.20), unknown, site(0.20)]),
            exceeded
        );
    }
    assert_eq!(
        rules(f64::MAX).evaluate_group(&[site(f64::MAX); 2]),
        exceeded
    );
}

#[test]
fn placement_fix1_actual_hosts_admitted_instead_of_grid() {
    use super::constraints::*;
    use crate::vector_layers::{VectorFeature, VectorGeometry, VectorOverlay};
    let bounds = crate::headless::session::Bounds::around(43.25, -78.75, 10_000.);
    let mut search = crate::headless::SiteSearch::new(bounds, 915.);
    search.resolution_m = 10.;
    assert!(search.estimated_cells() > 400_000);
    let point = |lat| VectorFeature {
        name: None,
        geometry: VectorGeometry::Point { lat, lon: -78.75 },
    };
    search.placement = PlacementInput::capture(
        &PlacementSettings {
            hosts: Some("hosts".into()),
            ..Default::default()
        },
        &[VectorOverlay {
            id: "hosts".into(),
            features: Arc::new(vec![point(43.25), point(43.25), point(47.)]),
            ..Default::default()
        }],
    )
    .unwrap();
    assert!(search.validate().is_ok());
    assert_eq!(search.estimated_cells(), 1);
    let mut candidates = None;
    let mut assumptions = Some(crate::engine::site_assumptions::test_snapshot());
    super::filters::screen_centers(
        &search.placement,
        &mut assumptions,
        &mut candidates,
        bounds.as_engine_tuple(),
        10.,
        6.,
        &|| false,
    )
    .unwrap();
    assert_eq!(candidates.unwrap(), vec![(43.25, -78.75)]);
}
