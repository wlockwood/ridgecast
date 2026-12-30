//! Captured source and propagation settings across calculation entry points.

use super::*;

#[test]
fn cold_individual_preparation_builds_local_las_then_evaluates_warm_without_acquisition() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let NativeProfileFixture {
        _scratch,
        _root,
        _catalog,
        source,
        target,
        settings,
        land_cover,
        terrain,
        land_cover_config,
        cancel,
        plan,
        path,
        _surface,
        _offline,
    } = native_profile_fixture();
    let input = crate::link_eval::ProfileInput {
        source: source.clone(),
        target: target.clone(),
        frequency_mhz: 915.0,
        land_cover: land_cover_config.clone(),
        propagation: settings.clone(),
    };
    let mut job = crate::link_eval::ProfilePreparation::start(
        input.clone(),
        terrain.clone(),
        land_cover.clone(),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let first = loop {
        if let Some(result) = job.poll(&input) {
            break result.expect("cold async profile");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "cold preparation timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    };
    assert_eq!(first.surface_status.cache_misses, 1);
    let cold = plan.prepare(&cancel, false).unwrap();
    assert!(
        !cold.overlays().is_empty(),
        "the real local LAS preparation did not create a surface"
    );
    assert_eq!(
        first.terrain_profile,
        vec![100.0; 10],
        "DSM replaced authoritative DEM"
    );
    assert_eq!(first.clutter_profile, vec![6.0; 10]);
    std::fs::remove_file(&path).unwrap();
    let warm = plan.prepare(&cancel, true).unwrap();
    let second = crate::link_eval::evaluate_with_context(
        &source,
        &target,
        915.0,
        &terrain,
        &land_cover,
        &land_cover_config,
        &warm,
        &cancel,
    )
    .unwrap();
    assert_eq!(second.surface_status.cache_misses, 0);
    assert_eq!(first.clutter_profile, second.clutter_profile);
    assert_eq!(first.path_loss_db, second.path_loss_db);
    cancel.store(true, Ordering::Relaxed);
    assert!(plan.prepare(&cancel, true).is_none());
    assert!(
        crate::link_eval::evaluate_with_context(
            &source,
            &target,
            915.0,
            &terrain,
            &land_cover,
            &land_cover_config,
            &cold,
            &cancel
        )
        .is_none()
    );
    assert!(!_catalog.fixture_loaded_catalog());
}

#[test]
fn joint_source_reports_follow_native_fallback_once_without_supplied_evidence() {
    use crate::engine::local_raster::{
        LocalRaster, LocalRasterSource, LocalSurfacePair, RasterRole, SURFACE_RASTERS,
        TestSurfaceStoreRestore,
    };
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _rasters = TestSurfaceStoreRestore::isolate();
    let fixture = native_profile_fixture();
    assert_eq!(
        crate::engine::download_tracker::control_state(),
        crate::engine::download_tracker::DownloadControlState::Offline
    );
    write_class_tile(&fixture, 41);
    let request = &fixture.plan.requests[0];
    let key = cache::catalog_key(request);
    let mut catalog = cache::load_catalog(&key).unwrap();
    let mut missing = catalog.acquisitions[0].clone();
    missing.id = "missing-western-survey".into();
    missing.year += 1;
    missing.ept_url = fixture
        ._scratch
        .path()
        .join("missing.las")
        .to_string_lossy()
        .into_owned();
    missing.rings = vec![fixture_rectangle(&fixture.source, &fixture.target, true)];
    catalog.acquisitions.insert(0, missing);
    cache::store_catalog(&key, &catalog);
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let native = Arc::clone(&prepared.overlays()[0]);
    assert_eq!(native.preparation_report.failed_acquisitions(), 1);
    let bounds = crate::engine::terrain::RasterBounds {
        west: fixture.source.lon - 0.00001,
        east: fixture.target.lon + 0.00001,
        south: fixture.source.lat - 0.00001,
        north: fixture.source.lat + 0.00001,
    };
    let raster = LocalRaster {
        source: LocalRasterSource {
            sha256: "joint-source-height".into(),
            name: "joint-source-height".into(),
            original_path: PathBuf::new(),
            cached_path: PathBuf::new(),
            role: RasterRole::ObstructionHeight,
            bounds,
            width: 2,
            height: 2,
            vertical_units: "metres".into(),
            vertical_datum: "fixture".into(),
            vertical_offset_m: 0.0,
            enabled: true,
        },
        tile: Arc::new(crate::engine::terrain::TerrainTile {
            bounds,
            width: 2,
            height: 2,
            storage: crate::engine::terrain::TerrainStorage::Dense(vec![
                3.0,
                f32::NAN,
                3.0,
                f32::NAN,
            ]),
        }),
    };
    let mut settings = fixture.settings.clone();
    settings.itm_dsm.local_surfaces = vec![LocalSurfacePair {
        dsm: raster.source.clone(),
        dtm: raster.source.clone(),
        enabled: true,
        derived: Some(raster.source.clone()),
    }];
    SURFACE_RASTERS.replace(vec![raster]).unwrap();
    let plan = SurfacePlan::new(
        &[],
        &[PlannedLink {
            a: Site::new(&fixture.source),
            b: Site::new(&fixture.target),
            obstructable_spans: vec![(0.0, 1.0)],
        }],
        &fixture.land_cover,
        &settings,
        &fixture.cancel,
    );
    let mut context = plan.prepare(&fixture.cancel, false).unwrap();
    let wrapper = context
        .overlays
        .iter()
        .find(|surface| !surface.local_surfaces.is_empty())
        .unwrap();
    assert!(Arc::ptr_eq(
        wrapper.public_fallback.as_ref().unwrap(),
        &native
    ));
    let mut wrapper = (**wrapper).clone();
    wrapper.frame =
        geometry::LocalFrame::centered(fixture.source.lat + 1.0, fixture.source.lon + 1.0);
    let wrapper = Arc::new(wrapper.with_ordering_digest());
    // A context may retain its native Arc only through a supplied wrapper.
    context.overlays = vec![Arc::clone(&wrapper)];
    let from = (fixture.source.lat, fixture.source.lon);
    let to = (fixture.target.lat, fixture.target.lon);
    let status = context.status(from, to, 9);
    assert_eq!(
        status.failed_acquisitions, 1,
        "wrapped native provenance disappeared"
    );
    assert_eq!(status.source_reports.len(), 1);
    assert_eq!(status.source_reports[0].origin_lat, native.frame.origin_lat);
    assert_eq!(status.source_reports[0].origin_lon, native.frame.origin_lon);
    assert_eq!(
        status.source_reports[0].bearing_rad,
        native.frame.bearing_rad
    );
    assert_eq!(status.policy_usable_probes, 9);
    assert!(status.registered_raster_probes > 0 && status.registered_raster_probes < 9);
    assert_eq!(
        status.registered_raster_probes
            + status.observed_ground_probes
            + status.interpolated_ground_probes,
        9
    );
    assert_eq!(
        status.failed_source_probes, 0,
        "independent usable acquisition must remain valid"
    );
    let second = Arc::new((*wrapper).clone());
    context.overlays.extend([second, Arc::clone(&native)]);
    let shared = context.status(from, to, 9);
    assert_eq!(
        shared.failed_acquisitions, 1,
        "shared fallback counted more than once"
    );
    assert_eq!(shared.source_reports.len(), 1);
    let mut supplied_only = (*wrapper).clone();
    supplied_only.public_fallback = None;
    context.overlays = vec![Arc::new(supplied_only)];
    let supplied = context.status(from, from, 1);
    assert_eq!(supplied.registered_raster_probes, 1);
    assert_eq!(supplied.policy_usable_probes, 1);
    assert_eq!(supplied.catalog_incomplete_surfaces, 0);
    assert_eq!(
        supplied.failed_acquisitions + supplied.failed_nodes + supplied.failed_source_probes,
        0
    );
    assert_eq!(
        supplied.observed_ground_probes
            + supplied.interpolated_ground_probes
            + supplied.estimated_ground_probes
            + supplied.missing_ground_probes,
        0
    );
    assert!(supplied.source_reports.is_empty());
    assert_eq!(
        fixture.land_cover.download_attempts.load(Ordering::Relaxed),
        0
    );
    assert!(!fixture._catalog.fixture_loaded_catalog());
}

#[test]
fn joint_diagnostics_select_engine_local_priority_and_provided_origin() {
    use crate::engine::local_raster::{
        LocalRaster, LocalRasterSource, LocalSurfacePair, RasterRole, SURFACE_RASTERS,
        TestSurfaceStoreRestore,
    };
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _rasters = TestSurfaceStoreRestore::isolate();
    let _propagation = RestorePropagation(crate::engine::propagation::settings());
    let fixture = native_profile_fixture();
    write_class_tile(&fixture, 41);
    replace_fixture_with_roof_only(&fixture);
    fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let bounds = crate::engine::terrain::RasterBounds {
        west: fixture.source.lon - 0.00001,
        east: fixture.target.lon + 0.00001,
        south: fixture.source.lat - 0.00001,
        north: fixture.source.lat + 0.00001,
    };
    let raster = |name: &str, role, height| LocalRaster {
        source: LocalRasterSource {
            sha256: name.into(),
            name: name.into(),
            original_path: PathBuf::new(),
            cached_path: PathBuf::new(),
            role,
            bounds,
            width: 2,
            height: 2,
            vertical_units: "metres".into(),
            vertical_datum: "fixture".into(),
            vertical_offset_m: 0.0,
            enabled: true,
        },
        tile: Arc::new(crate::engine::terrain::TerrainTile {
            bounds,
            width: 2,
            height: 2,
            storage: crate::engine::terrain::TerrainStorage::Dense(vec![height; 4]),
        }),
    };
    let ground = raster("joint-ground", RasterRole::SurfaceDtm, 100.0);
    let first = raster("joint-a", RasterRole::ObstructionHeight, 3.0);
    let second = raster("joint-b", RasterRole::ObstructionHeight, 9.0);
    let pair = |height: &LocalRaster| LocalSurfacePair {
        dsm: height.source.clone(),
        dtm: ground.source.clone(),
        enabled: true,
        derived: Some(height.source.clone()),
    };
    let a = pair(&first);
    let b = pair(&second);
    for policy in GroundPolicy::ALL {
        SURFACE_RASTERS
            .replace(vec![first.clone(), second.clone(), ground.clone()])
            .unwrap();
        let mut settings_a = fixture.settings.clone();
        settings_a.itm_dsm.local_surfaces = vec![a.clone(), b.clone()];
        settings_a.itm_dsm.ground_policy = policy;
        let mut settings_b = settings_a.clone();
        settings_b.itm_dsm.local_surfaces.reverse();
        // Prepared components avoid nesting the global guard held above.
        let engine = |settings| {
            crate::headless::engine::Engine::for_profile_tests(
                fixture._scratch.path(),
                fixture.terrain.clone(),
                fixture.land_cover.clone(),
                settings,
                fixture.land_cover_config.clone(),
            )
        };
        let engine_a = engine(settings_a.clone());
        let engine_b = engine(settings_b.clone());
        engine_b.with_propagation(settings_b.clone(), || {});
        let query = |engine: &crate::headless::Engine| {
            crate::headless::query::point_report(
                engine,
                fixture.source.lat,
                fixture.source.lon,
                1.0,
            )
            .unwrap()
        };
        let report_a = query(&engine_a);
        assert_eq!(
            report_a.measured_obstruction_height_m,
            Some(3.0),
            "Engine A must not borrow Engine B's registered pair priority"
        );
        assert_eq!(report_a.surface_elevation_m, Some(103.0));
        assert_eq!(
            report_a.lidar_surface.unwrap().origin,
            SurfaceOrigin::SuppliedRaster
        );
        assert!(report_a.lidar_surface.unwrap().support.is_none());
        assert!(report_a.lidar_support.is_none());
        assert_eq!(query(&engine_b).measured_obstruction_height_m, Some(9.0));
        let _other_job = crate::engine::propagation::enter_settings_snapshot(settings_b);
        assert_eq!(query(&engine_a).measured_obstruction_height_m, Some(3.0));
        crate::engine::propagation::configure(fixture.settings.clone());
        assert_eq!(query(&engine_a).measured_obstruction_height_m, Some(3.0));

        // This is the same explicit, memory-only selector used by the map
        // Details at Point control, with app settings opposed to TLS.
        ORDERING_PAYLOAD_READS.with(|reads| reads.set(0));
        for _ in 0..4 {
            let sample = cached_surface_at_with_settings(
                fixture.source.lat,
                fixture.source.lon,
                &settings_a,
            )
            .unwrap();
            assert_eq!(sample.obstruction_height_m, 3.0);
            assert_eq!(sample.origin, SurfaceOrigin::SuppliedRaster);
            assert!(
                cached_support_at_with_settings(
                    fixture.source.lat,
                    fixture.source.lon,
                    &settings_a,
                )
                .is_none()
            );
        }
        assert_eq!(ORDERING_PAYLOAD_READS.with(|reads| reads.get()), 0);

        let plan = SurfacePlan::cached(
            &[],
            &[PlannedLink {
                a: Site::new(&fixture.source),
                b: Site::new(&fixture.target),
                obstructable_spans: vec![(0.0, 1.0)],
            }],
            &fixture.land_cover,
            &settings_a,
            &fixture.cancel,
        );
        let frozen = plan.prepare(&fixture.cancel, false).unwrap();
        let point = (fixture.source.lat, fixture.source.lon);
        assert_eq!(
            sample_overlays_with_policy(frozen.overlays(), point.0, point.1, policy),
            SurfaceSample::Measured(3.0)
        );
        let status = frozen.status(point, point, 1);
        assert_eq!(status.registered_raster_probes, 1);
        assert_eq!(status.policy_usable_probes, 1);
        assert_eq!(
            status.observed_ground_probes
                + status.interpolated_ground_probes
                + status.estimated_ground_probes
                + status.missing_ground_probes,
            0
        );
        assert_eq!(
            status.observed_surface_probes
                + status.inferred_surface_probes
                + status.missing_surface_probes,
            0
        );
        let frozen_revision = frozen.surface_revision();

        let mut missing_a = first.clone();
        missing_a.tile = Arc::new(crate::engine::terrain::TerrainTile {
            bounds,
            width: 2,
            height: 2,
            storage: crate::engine::terrain::TerrainStorage::Dense(vec![f32::NAN; 4]),
        });
        SURFACE_RASTERS.insert(missing_a).unwrap();
        assert_eq!(query(&engine_a).measured_obstruction_height_m, Some(9.0));
        let mut missing_b = second.clone();
        missing_b.tile = Arc::new(crate::engine::terrain::TerrainTile {
            bounds,
            width: 2,
            height: 2,
            storage: crate::engine::terrain::TerrainStorage::Dense(vec![f32::NAN; 4]),
        });
        SURFACE_RASTERS.insert(missing_b).unwrap();
        let native = query(&engine_a);
        assert_eq!(
            native.lidar_surface.unwrap().origin,
            SurfaceOrigin::NativeLidar
        );
        assert_eq!(native.lidar_surface.unwrap().obstruction_height_m, 0.0);
        assert_eq!(
            native.lidar_support.unwrap().ground_method,
            geometry::GroundMethod::MinimumReturnObserved
        );
        assert_eq!(
            native.measured_obstruction_height_m,
            (policy == GroundPolicy::LegacyMinimumReturnV1).then_some(0.0)
        );
        let fresh = plan.prepare(&fixture.cancel, false).unwrap();
        let sample = sample_overlays_with_policy(fresh.overlays(), point.0, point.1, policy);
        assert_eq!(
            sample,
            if policy == GroundPolicy::ConservativeV1 {
                SurfaceSample::MissingData
            } else {
                SurfaceSample::Measured(0.0)
            }
        );
        assert_eq!(fresh.status(point, point, 1).registered_raster_probes, 0);
        assert_eq!(
            sample_overlays_with_policy(frozen.overlays(), point.0, point.1, policy),
            SurfaceSample::Measured(3.0)
        );
        assert_eq!(frozen.surface_revision(), frozen_revision);
        assert_ne!(fresh.surface_revision(), frozen_revision);
        assert!(!fixture._catalog.fixture_loaded_catalog());
    }
}

#[test]
fn combined_registered_surveys_freeze_pixels_priority_fallback_and_cheap_hover() {
    use crate::engine::local_raster::{
        LocalRaster, LocalRasterSource, LocalSurfacePair, RasterRole, SURFACE_RASTERS,
        TestSurfaceStoreRestore,
    };
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _rasters = TestSurfaceStoreRestore::isolate();
    let _propagation = RestorePropagation(crate::engine::propagation::settings());
    let fixture = native_profile_fixture();
    fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let bounds = crate::engine::terrain::RasterBounds {
        west: fixture.source.lon - 0.00001,
        east: fixture.target.lon + 0.00001,
        south: fixture.source.lat - 0.00001,
        north: fixture.source.lat + 0.00001,
    };
    let raster = |name: &str, role, data: Vec<f32>| LocalRaster {
        source: LocalRasterSource {
            sha256: name.into(),
            name: name.into(),
            original_path: PathBuf::new(),
            cached_path: PathBuf::new(),
            role,
            bounds,
            width: 2,
            height: 2,
            vertical_units: "metres".into(),
            vertical_datum: "fixture".into(),
            vertical_offset_m: 0.0,
            enabled: true,
        },
        tile: Arc::new(crate::engine::terrain::TerrainTile {
            bounds,
            width: 2,
            height: 2,
            storage: crate::engine::terrain::TerrainStorage::Dense(data),
        }),
    };
    let ground = raster("ground", RasterRole::SurfaceDtm, vec![100.0; 4]);
    let first = raster(
        "first",
        RasterRole::ObstructionHeight,
        vec![3.0, f32::NAN, 3.0, f32::NAN],
    );
    let second = raster(
        "second",
        RasterRole::ObstructionHeight,
        vec![9.0, f32::NAN, 9.0, f32::NAN],
    );
    let pair = |height: &LocalRaster| LocalSurfacePair {
        dsm: height.source.clone(),
        dtm: ground.source.clone(),
        enabled: true,
        derived: Some(height.source.clone()),
    };
    let mut settings = fixture.settings.clone();
    settings.itm_dsm.local_surfaces = vec![pair(&first), pair(&second)];
    SURFACE_RASTERS
        .replace(vec![first.clone(), second, ground])
        .unwrap();
    // Only the explicit settings contain local sources.
    crate::engine::propagation::configure(fixture.settings.clone());
    let plan = SurfacePlan::cached(
        &[],
        &[PlannedLink {
            a: Site::new(&fixture.source),
            b: Site::new(&fixture.target),
            obstructable_spans: vec![(0.0, 1.0)],
        }],
        &fixture.land_cover,
        &settings,
        &fixture.cancel,
    );
    let frozen = plan.prepare(&fixture.cancel, false).unwrap();
    assert_eq!(
        sample_overlays(frozen.overlays(), fixture.source.lat, fixture.source.lon),
        SurfaceSample::Measured(3.0)
    );
    assert_eq!(
        sample_overlays(frozen.overlays(), fixture.target.lat, fixture.target.lon),
        SurfaceSample::Measured(6.0),
        "registered NoData must keep cached native fallback"
    );
    let status = frozen.status(
        (fixture.source.lat, fixture.source.lon),
        (fixture.target.lat, fixture.target.lon),
        10,
    );
    assert_eq!(status.measured_probes, 10);
    assert_eq!(status.registered_raster_probes, 5);
    assert!(status.to_string().contains("supplied DSM/DTM"));
    let before_revision = frozen.surface_revision();
    let mut replaced = first;
    replaced.tile = Arc::new(crate::engine::terrain::TerrainTile {
        bounds,
        width: 2,
        height: 2,
        storage: crate::engine::terrain::TerrainStorage::Dense(vec![99.0; 4]),
    });
    SURFACE_RASTERS.insert(replaced).unwrap();
    assert_eq!(
        sample_overlays(frozen.overlays(), fixture.source.lat, fixture.source.lon),
        SurfaceSample::Measured(3.0)
    );
    assert_eq!(frozen.surface_revision(), before_revision);
    let fresh = plan.prepare(&fixture.cancel, false).unwrap();
    assert_eq!(
        sample_overlays(fresh.overlays(), fixture.source.lat, fixture.source.lon),
        SurfaceSample::Measured(99.0)
    );
    assert_ne!(
        fresh.surface_revision(),
        before_revision,
        "same source ID with different decoded pixels must change identity"
    );
    crate::engine::propagation::configure(settings);
    ORDERING_PAYLOAD_READS.with(|reads| reads.set(0));
    for _ in 0..4 {
        assert_eq!(
            cached_surface_at(fixture.source.lat, fixture.source.lon)
                .unwrap()
                .obstruction_height_m,
            99.0
        );
    }
    ORDERING_PAYLOAD_READS.with(|reads| assert_eq!(reads.get(), 0, "hover hashed payloads"));
}

#[test]
fn combined_configured_itm_profile_height_and_prefix_keep_captured_environment() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _restore = RestorePropagation(crate::engine::propagation::settings());
    let fixture = native_profile_fixture_with_span(0.005);
    write_class_tile(&fixture, 42);
    fixture
        .land_cover
        .load_cached_tile_for_point(fixture.source.lat, fixture.source.lon);
    let mut captured = fixture.settings.clone();
    captured.itm.confidence_percent = 90.0;
    captured.itm.reliability_percent = 90.0;
    captured.itm.surface_refractivity_n = 340.0;
    let lcc = crate::engine::landcover::LandCoverConfig::default();
    let plan = SurfacePlan::cached(
        &[],
        &[PlannedLink {
            a: Site::new(&fixture.source),
            b: Site::new(&fixture.target),
            obstructable_spans: vec![(0.0, 1.0)],
        }],
        &fixture.land_cover,
        &captured,
        &fixture.cancel,
    );
    let context = plan.prepare(&fixture.cancel, true).unwrap();
    let evaluate = || {
        crate::link_eval::evaluate_with_context(
            &fixture.source,
            &fixture.target,
            915.0,
            &fixture.terrain,
            &fixture.land_cover,
            &lcc,
            &context,
            &fixture.cancel,
        )
        .unwrap()
    };
    crate::engine::propagation::configure(captured.clone());
    let expected = evaluate();
    let engine = crate::headless::engine::Engine::for_profile_tests(
        fixture._scratch.path(),
        fixture.terrain.clone(),
        fixture.land_cover.clone(),
        captured.clone(),
        lcc.clone(),
    );
    let expected_link = crate::headless::link::evaluate_link_cached(
        &engine,
        &fixture.source,
        &fixture.target,
        915.0,
        crate::headless::link::ReferenceLevel::Sensitivity,
        &Default::default(),
        &|| false,
    )
    .unwrap();
    let mesh = crate::graph::routing::MeshNetwork::new();
    let prefix = || {
        crate::link_path::evaluate_link_along_path(
            &mesh,
            &fixture.terrain,
            &fixture.land_cover,
            &lcc,
            &fixture.source,
            &fixture.target,
            &captured,
        )
    };
    let expected_prefix = prefix();
    let pairs = vec![(4.0, 7.0); 32];
    let heights = || {
        crate::solve_height::batch_calculate_margins(
            &expected,
            &fixture.source,
            &fixture.target,
            &pairs,
            -105.0,
            &lcc,
        )
    };
    let expected_heights = heights();
    crate::engine::propagation::configure(
        crate::engine::propagation::PropagationSettings::default(),
    );
    let actual = evaluate();
    assert_eq!(actual.path_loss_db, expected.path_loss_db);
    assert_eq!(actual.landcover_loss_db, expected.landcover_loss_db);
    assert_eq!(actual.provenance.itm.as_ref(), Some(&captured.itm));
    assert_eq!(actual.propagation, captured);
    assert_eq!(heights(), expected_heights);
    assert_eq!(prefix(), expected_prefix);
    assert!(expected_prefix.iter().all(|(_, snr)| snr.is_finite()));
    let actual_link = engine.with_propagation(captured.clone(), || {
        crate::headless::link::evaluate_link_cached(
            &engine,
            &fixture.source,
            &fixture.target,
            915.0,
            crate::headless::link::ReferenceLevel::Sensitivity,
            &Default::default(),
            &|| false,
        )
        .unwrap()
    });
    assert_eq!(
        actual_link.forward.path_loss_db,
        expected_link.forward.path_loss_db
    );
    assert!(actual_link.prediction_method.contains("90"));
    assert!(!actual_link.surface_status.acquisition_requested);
    assert_eq!(
        crate::headless::link::evaluate_link_cached(
            &engine,
            &fixture.source,
            &fixture.target,
            915.0,
            crate::headless::link::ReferenceLevel::Sensitivity,
            &Default::default(),
            &|| true
        )
        .unwrap_err(),
        "link evaluation canceled"
    );
    let mut legacy = captured.clone();
    legacy.itm = Default::default();
    let legacy_context = SurfacePlan::cached(
        &[],
        &[PlannedLink {
            a: Site::new(&fixture.source),
            b: Site::new(&fixture.target),
            obstructable_spans: vec![(0.0, 1.0)],
        }],
        &fixture.land_cover,
        &legacy,
        &fixture.cancel,
    )
    .prepare(&fixture.cancel, false)
    .unwrap();
    let legacy_eval = crate::link_eval::evaluate_with_context(
        &fixture.source,
        &fixture.target,
        915.0,
        &fixture.terrain,
        &fixture.land_cover,
        &lcc,
        &legacy_context,
        &fixture.cancel,
    )
    .unwrap();
    assert!(
        (legacy_eval.path_loss_db - expected.path_loss_db).abs() > 0.01,
        "fixture must distinguish configured ITM from its legacy defaults"
    );
}

#[test]
fn headless_cold_water_classes_match_warm_profile_and_keep_categorical_height() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let _restore = RestorePropagation(crate::engine::propagation::settings());
    let mut settings = fixture.settings.clone();
    settings.itm_dsm.land_cover_blobs = true;
    crate::engine::propagation::configure(settings.clone());
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert_eq!(
        sample_overlays(prepared.overlays(), fixture.source.lat, fixture.source.lon),
        SurfaceSample::Measured(6.0)
    );
    write_class_tile(&fixture, 11);
    assert!(
        fixture
            .land_cover
            .loaded_tile_for_point(fixture.source.lat, fixture.source.lon)
            .is_none()
    );
    let engine = crate::headless::engine::Engine::for_profile_tests(
        fixture._scratch.path(),
        fixture.terrain.clone(),
        fixture.land_cover.clone(),
        settings,
        crate::engine::landcover::LandCoverConfig::default(),
    );
    let from = (fixture.source.lat, fixture.source.lon);
    let to = (fixture.target.lat, fixture.target.lon);
    // The Engine owns this profile's settings even if another job changes the process defaults.
    crate::engine::propagation::configure(crate::engine::propagation::PropagationSettings {
        model: crate::engine::propagation::PropagationModel::ItuRP1812,
        ..Default::default()
    });
    let cold = crate::headless::query::terrain_profile(&engine, from, to, Some(10)).unwrap();
    let warm = crate::headless::query::terrain_profile(&engine, from, to, Some(10)).unwrap();
    for (cold, warm) in cold.points.iter().zip(&warm.points) {
        assert_eq!(
            cold.class_code, 11,
            "cold profile sampled classes before preparation"
        );
        assert_eq!(cold.class_code, warm.class_code);
        assert_eq!(
            cold.clutter_m, 0.0,
            "water must retain its categorical height"
        );
        assert_eq!(cold.clutter_m, warm.clutter_m);
        assert_eq!(cold.ground_m, 100.0);
    }
    assert!(!fixture._catalog.fixture_loaded_catalog());
}

#[test]
fn along_path_worker_keeps_captured_settings_after_global_model_changes() {
    use crate::engine::propagation::{self, PropagationModel};
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let _restore = RestorePropagation(propagation::settings());
    write_class_tile(&fixture, 42);
    fixture
        .land_cover
        .load_cached_tile_for_point(fixture.source.lat, fixture.source.lon);
    let mut source = fixture.source.clone();
    let mut target = fixture.target.clone();
    source.antenna_height_agl = 1.5;
    target.antenna_height_agl = 1.5;
    target.lon = source.lon + 0.005;
    let mut mesh = crate::graph::routing::MeshNetwork::new();
    mesh.frequency_mhz = 915.0;
    let land_cover_config = crate::engine::landcover::LandCoverConfig::default();
    let mut baselines = Vec::new();
    for (model, changed_model) in [
        (
            PropagationModel::ItmLongleyRice,
            PropagationModel::ItuRP1812,
        ),
        (
            PropagationModel::ItuRP1812,
            PropagationModel::ItmLongleyRice,
        ),
    ] {
        let mut captured = fixture.settings.clone();
        captured.model = model;
        let evaluate = || {
            crate::link_path::evaluate_link_along_path(
                &mesh,
                &fixture.terrain,
                &fixture.land_cover,
                &land_cover_config,
                &source,
                &target,
                &captured,
            )
        };
        propagation::configure(captured.clone());
        let expected = evaluate();
        assert!(expected.len() > 10);
        assert!(expected.iter().all(|(_, snr)| snr.is_finite()));
        let mut changed = captured.clone();
        changed.model = changed_model;
        propagation::configure(changed);
        assert_eq!(
            evaluate(),
            expected,
            "a displayed path escaped its captured model"
        );
        baselines.push(expected);
    }
    assert!(
        baselines[0]
            .iter()
            .zip(&baselines[1])
            .any(|(itm, p1812)| (itm.1 - p1812.1).abs() > 0.1)
    );
    assert!(!fixture._catalog.fixture_loaded_catalog());
}

#[test]
fn along_path_cold_water_matches_warm_categorical_snr_with_cached_lidar() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture_with_span(0.005);
    let _restore = RestorePropagation(crate::engine::propagation::settings());
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert_eq!(
        sample_overlays(prepared.overlays(), fixture.source.lat, fixture.source.lon),
        SurfaceSample::Measured(6.0)
    );
    write_class_tile(&fixture, 11);
    assert!(
        fixture
            .land_cover
            .loaded_tile_for_point(fixture.source.lat, fixture.source.lon)
            .is_none()
    );
    let mut settings = fixture.settings.clone();
    settings.itm_dsm.land_cover_blobs = true;
    crate::engine::propagation::configure(settings.clone());
    let mut source = fixture.source.clone();
    let mut target = fixture.target.clone();
    source.antenna_height_agl = 1.0;
    target.antenna_height_agl = 1.0;
    source.antenna_height_reference = crate::graph::models::HeightReference::Surface;
    target.antenna_height_reference = crate::graph::models::HeightReference::Surface;
    let mut mesh = crate::graph::routing::MeshNetwork::new();
    mesh.frequency_mhz = 915.0;
    let land_cover_config = crate::engine::landcover::LandCoverConfig::default();
    let evaluate = |settings: &crate::engine::propagation::PropagationSettings| {
        crate::link_path::evaluate_link_along_path(
            &mesh,
            &fixture.terrain,
            &fixture.land_cover,
            &land_cover_config,
            &source,
            &target,
            settings,
        )
    };
    let before = BUILDS.load(Ordering::Relaxed);
    let cold = evaluate(&settings);
    let warm = evaluate(&settings);
    assert!(cold.len() > 10);
    assert_eq!(
        fixture
            .land_cover
            .generate_class_profile(source.lat, source.lon, target.lat, target.lon, 10, None, 0),
        vec![11; 10]
    );
    assert_eq!(
        cold, warm,
        "cold SNR prefixes used classes sampled before preparation"
    );
    settings.itm_dsm.link_corridors = false;
    settings.itm_dsm.land_cover_blobs = false;
    crate::engine::propagation::configure(settings.clone());
    assert_eq!(
        cold,
        evaluate(&settings),
        "water should keep categorical zero-height clutter"
    );
    assert_eq!(
        BUILDS.load(Ordering::Relaxed),
        before,
        "map SNR diagnostics must remain cache-only"
    );
    assert!(!fixture._catalog.fixture_loaded_catalog());
}

#[test]
fn signal_candidate_diagnostic_does_not_build_local_lidar() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let _restore = RestorePropagation(crate::engine::propagation::settings());
    crate::engine::propagation::configure(fixture.settings.clone());
    // Noise-floor evaluation has a real cached class tile and no enabled population sources.
    write_class_tile(&fixture, 11);
    let engine = crate::headless::engine::Engine::for_profile_tests(
        fixture._scratch.path(),
        fixture.terrain.clone(),
        fixture.land_cover.clone(),
        fixture.settings.clone(),
        fixture.land_cover_config.clone(),
    );
    let mut mesh = crate::graph::routing::MeshNetwork::new();
    mesh.add_node(crate::graph::models::NodeProfile {
        id: fixture.source.id,
        name: "Source".into(),
        lat: fixture.source.lat,
        lon: fixture.source.lon,
        ..Default::default()
    });
    let before = BUILDS.load(Ordering::Relaxed);
    let result = crate::headless::link::signal_at_point(
        &engine,
        &mesh,
        fixture.target.lat,
        fixture.target.lon,
        &fixture.target,
        &|| false,
    )
    .unwrap();
    assert_eq!(result.serving_nodes.len() + result.rejected_nodes.len(), 1);
    assert_eq!(
        BUILDS.load(Ordering::Relaxed),
        before,
        "candidate scoring acquired a local LAS surface"
    );
    assert!(
        fixture
            .plan
            .prepare(&fixture.cancel, false)
            .unwrap()
            .overlays()
            .is_empty()
    );
    let status = result
        .serving_nodes
        .first()
        .map(|node| &node.surface_status)
        .or_else(|| {
            result
                .rejected_nodes
                .first()
                .and_then(|node| node.surface_status.as_ref())
        })
        .expect("evaluated candidates retain surface provenance even when they do not close");
    assert!(!status.acquisition_requested);
    assert_eq!(status.use_kind, SurfaceUse::Categorical);
    assert!(status.cache_misses > 0);
    let json = serde_json::to_value(&result).unwrap();
    assert!(json.to_string().contains("surface_status"));

    let calls = std::cell::Cell::new(0);
    let error = crate::headless::link::signal_at_point(
        &engine,
        &mesh,
        fixture.target.lat,
        fixture.target.lon,
        &fixture.target,
        &|| {
            calls.set(calls.get() + 1);
            calls.get() > 2
        },
    )
    .unwrap_err();
    assert!(error.contains("cancel"));
    assert_eq!(BUILDS.load(Ordering::Relaxed), before);

    fixture.plan.prepare(&fixture.cancel, true).unwrap();
    std::fs::remove_file(&fixture.path).unwrap();
    let warm = crate::headless::link::signal_at_point(
        &engine,
        &mesh,
        fixture.target.lat,
        fixture.target.lon,
        &fixture.target,
        &|| false,
    )
    .unwrap();
    let status = warm
        .serving_nodes
        .first()
        .map(|node| &node.surface_status)
        .or_else(|| {
            warm.rejected_nodes
                .first()
                .and_then(|node| node.surface_status.as_ref())
        })
        .unwrap();
    assert!(!status.acquisition_requested);
    assert_eq!(status.use_kind, SurfaceUse::Measured);
    assert_eq!(status.cache_misses, 0);
    assert!(!fixture._catalog.fixture_loaded_catalog());
}

#[test]
fn network_worker_uses_its_captured_model_and_reports_the_actual_method() {
    use crate::engine::propagation::{self, PropagationModel, PropagationSettings};
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let _restore = RestorePropagation(propagation::settings());
    write_class_tile(&fixture, 11);
    for model in PropagationModel::ALL {
        let propagation = PropagationSettings {
            model,
            ..Default::default()
        };
        let mut source = fixture.source.clone();
        let mut target = fixture.target.clone();
        source.node_type = crate::graph::models::NodeType::Repeater;
        target.node_type = crate::graph::models::NodeType::Repeater;
        let run = crate::link_solve::LinkSolve {
            cache: None,
            nodes: vec![source.clone(), target.clone()],
            target: None,
            frequency_mhz: 915.0,
            snr_marginal_db: -1_000.0,
            ambient_noise: Default::default(),
            land_cover_config: fixture.land_cover_config.clone(),
            terrain: fixture.terrain.clone(),
            land_cover: fixture.land_cover.clone(),
            population: Arc::new(crate::engine::population::PopulationManager::with_sources(
                Some(fixture._scratch.path().join("population")),
                Vec::new(),
            )),
            lidar_storage: Default::default(),
            population_data_revision: 0,
            propagation_status: "Frozen model regression".into(),
            propagation: propagation.clone(),
            cancel: None,
            saved_links: None,
        };
        propagation::configure(PropagationSettings {
            model: if model == PropagationModel::ItmLongleyRice {
                PropagationModel::ItuRP1812
            } else {
                PropagationModel::ItmLongleyRice
            },
            ..Default::default()
        });
        let distance = crate::engine::terrain::haversine_distance_m(
            source.lat, source.lon, target.lat, target.lon,
        );
        let expected = propagation::calculate_path_loss_with_settings(
            &propagation,
            915.0,
            source.antenna_height_agl,
            target.antenna_height_agl,
            distance / 9.0,
            &[100.0; 10],
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        run.run(sender, crate::jobs::Wake::noop());
        let links: Vec<_> = receiver
            .try_iter()
            .flat_map(|message| match message {
                crate::jobs::CalcMessage::PartialResult(links) => links,
                _ => Vec::new(),
            })
            .collect();
        if model == PropagationModel::ItuRP1812Complete {
            assert!(
                links.is_empty(),
                "Complete P.1812 must reject this fixture's fallback-only terrain"
            );
            continue;
        }
        assert_eq!(links.len(), 2);
        for link in links {
            assert_eq!(link.path_loss_db, expected.path_loss_db);
            assert_eq!(link.provenance.method, model.profile_method());
        }
    }
    assert!(!fixture._catalog.fixture_loaded_catalog());
}
