//! Native and supplied surface evidence under captured ground policies.

use super::*;

#[test]
fn ground_policy_new_defaults_are_explicit_and_conservative() {
    let settings = crate::engine::propagation::PropagationSettings::default();
    let json = serde_json::to_value(settings).unwrap();
    assert_eq!(json["itm_dsm"]["ground_policy"], "conservative_v1");
}

#[test]
fn offline_task_measured_row_checks_policy_on_restored_corridor() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _rasters = crate::engine::local_raster::TestSurfaceStoreRestore::isolate();
    let fixture = native_profile_fixture();
    replace_fixture_with_roof_only(&fixture);
    let surface = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(!surface.overlays().is_empty());
    drop(surface);
    remove_test_surface(&surface_key_for(&fixture.plan.requests[0]));
    std::fs::remove_file(&fixture.path).unwrap();
    use crate::offline_task::{Geometry, Point, Requirements, Status};
    let request = Requirements {
        geometry: Geometry::Links {
            pairs: vec![[
                Point {
                    lat: fixture.source.lat,
                    lon: fixture.source.lon,
                },
                Point {
                    lat: fixture.target.lat,
                    lon: fixture.target.lon,
                },
            ]],
            spacing_m: 100.,
        },
        measured_surfaces: true,
        land_cover: false,
        ..Default::default()
    };
    let population = crate::engine::population::PopulationManager::new(Some(
        fixture._scratch.path().join("population"),
    ));
    for (policy, expected) in [
        (GroundPolicy::ConservativeV1, Status::Missing),
        (GroundPolicy::LegacyMinimumReturnV1, Status::Ready),
    ] {
        let mut settings = fixture.settings.clone();
        settings.itm_dsm.ground_policy = policy;
        let _settings = crate::engine::propagation::enter_settings_snapshot(settings);
        let report = crate::offline_task::check(
            &request,
            &fixture.terrain,
            &fixture.land_cover,
            &population,
            &Default::default(),
        )
        .unwrap();
        let row = report
            .rows
            .iter()
            .find(|row| row.dataset == "measured_surfaces")
            .unwrap();
        assert_eq!(row.status, expected);
        if expected == Status::Ready {
            use crate::engine::itm_dsm::{cached_link, restore_cached_link};
            let req = &fixture.plan.requests[0];
            let key = surface_key_for(req);
            let directory = cache::Store::Surfaces.path().unwrap().join(&key);
            let manifest = directory.join("surface.json");
            let files = &report.verification.unwrap().expected_files;
            assert!(
                files
                    .iter()
                    .filter(|f| f.layer == "measured_surfaces")
                    .count()
                    >= 4
            );
            let warm =
                restore_cached_link(&Site::new(&fixture.source), &Site::new(&fixture.target))
                    .unwrap();
            let mut narrow = req.clone();
            narrow.corridor_spans = vec![(0.2, 0.8)];
            narrow.corridor_half_width_m *= 0.5;
            let cold_covering = || {
                crate::offline_verification::read_only(&Default::default(), || {
                    covering_surface(&narrow, ReusePolicy::Partial)
                })
            };
            assert!(cold_covering().is_some());
            let metadata: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
            std::fs::remove_file(directory.join(metadata["support_files"][0].as_str().unwrap()))
                .unwrap();
            assert!(covering_surface(&narrow, ReusePolicy::Partial).is_some());
            assert!(cold_covering().is_none());
            assert!(
                cached_link(&Site::new(&fixture.source), &Site::new(&fixture.target)).is_some()
            );
            let missing = crate::offline_task::check(
                &request,
                &fixture.terrain,
                &fixture.land_cover,
                &population,
                &Default::default(),
            )
            .unwrap();
            assert_eq!(
                missing
                    .rows
                    .iter()
                    .find(|r| r.dataset == "measured_surfaces")
                    .unwrap()
                    .status,
                Status::Missing
            );
            drop(warm);
            remove_test_surface(&key);
        }
    }
}

#[test]
fn ground_policy_native_roof_zero_keeps_categorical_at_terminals_and_interior() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    replace_fixture_with_roof_only(&fixture);
    let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(!context.overlays().is_empty());
    let profile = compose_clutter_profile(
        &[20.0; 10],
        &[41; 10],
        (fixture.source.lat, fixture.source.lon),
        (fixture.target.lat, fixture.target.lon),
        context.overlays(),
    );
    assert_eq!(profile, vec![20.0; 10]);
    let from = (fixture.source.lat, fixture.source.lon);
    let to = (fixture.target.lat, fixture.target.lon);
    assert_eq!(
        compose_clutter_profile_with_policy(
            &[20.0; 10],
            &[41; 10],
            from,
            to,
            context.overlays(),
            GroundPolicy::LegacyMinimumReturnV1
        ),
        vec![0.0; 10]
    );
    let status = context.status(from, to, 10);
    assert_eq!(status.policy_usable_probes, 0);
    assert_eq!(status.estimated_ground_probes, 10);
    assert_eq!(status.rejected_probes, 10);
    let raw = cached_surface_at_with_policy(from.0, from.1, GroundPolicy::ConservativeV1).unwrap();
    assert_eq!(raw.obstruction_height_m, 0.0);
    assert_eq!(
        raw.support.unwrap().ground_method,
        geometry::GroundMethod::MinimumReturnObserved
    );
    assert_eq!(
        raw.support.unwrap().rejection,
        Some(SupportRejection::UnclassifiedGround)
    );
    // Reopen through the production loader, proving evidence survives disk.
    let key = surface_key_for(&fixture.plan.requests[0]);
    remove_test_surface(&key);
    std::fs::remove_file(&fixture.path).unwrap();
    let warm = fixture.plan.prepare(&fixture.cancel, false).unwrap();
    assert_eq!(warm.status(from, to, 10).estimated_ground_probes, 10);
    assert_eq!(
        compose_clutter_profile_with_policy(
            &[20.0; 10],
            &[41; 10],
            from,
            to,
            warm.overlays(),
            GroundPolicy::LegacyMinimumReturnV1
        ),
        vec![0.0; 10]
    );
}

#[test]
fn ground_policy_native_cache_requires_support_and_current_format() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(!context.overlays().is_empty());
    let directory = cache::Store::Surfaces
        .path()
        .unwrap()
        .join(surface_key_for(&fixture.plan.requests[0]));
    let path = directory.join("surface.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(manifest["format"], SURFACE_FORMAT);
    assert!(
        manifest["support_files"]
            .as_array()
            .is_some_and(|files| !files.is_empty())
    );
    let reopened = load_surface(&directory).unwrap();
    assert!(reopened.support_summary.conservative_usable_cells > 0);
    let saved = manifest.clone();
    for version in 1..SURFACE_FORMAT {
        manifest["format"] = serde_json::json!(version);
        std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(load_surface(&directory).is_none());
        INDEX.lock().unwrap().scanned = false;
        ensure_surface_index();
        assert!(INDEX.lock().unwrap().entries.is_empty());
    }
    manifest = saved.clone();
    manifest["support_files"] = serde_json::json!([]);
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(load_surface(&directory).is_none());
    std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    let support_path = directory.join(saved["support_files"][0].as_str().unwrap());
    let original = std::fs::read(&support_path).unwrap();
    std::fs::write(&support_path, b"corrupt").unwrap();
    assert!(load_surface(&directory).is_none());
    std::fs::write(&support_path, &original).unwrap();
    assert!(load_surface(&directory).is_some());
    std::fs::remove_file(&support_path).unwrap();
    assert!(load_surface(&directory).is_none());
    // Invalid derived data rebuilds from the retained native input offline.
    let rebuilt = load_or_build(
        &fixture.plan.requests[0],
        &surface_key_for(&fixture.plan.requests[0]),
        &fixture.cancel,
        crate::engine::download_tracker::cancel_all_generation(),
    )
    .unwrap();
    assert_eq!(rebuilt.support_summary, reopened.support_summary);
    assert!(fixture.path.exists());
}

#[test]
fn ground_policy_native_classified_zero_and_bounded_building_inference_are_usable() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    {
        let fixture = native_profile_fixture();
        rewrite_fixture_returns(&fixture, |point| {
            point.classification == las::point::Classification::Ground
        });
        let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let from = (fixture.source.lat, fixture.source.lon);
        let to = (fixture.target.lat, fixture.target.lon);
        for policy in GroundPolicy::ALL {
            assert_eq!(
                compose_clutter_profile_with_policy(
                    &[20.0; 10],
                    &[41; 10],
                    from,
                    to,
                    context.overlays(),
                    policy
                ),
                vec![0.0; 10]
            );
        }
        assert_eq!(context.status(from, to, 10).observed_ground_probes, 10);
    }
    let fixture = native_profile_fixture_with_span(0.0008);
    let frame = geometry::LocalFrame::for_pair(&fixture.plan.requests[0]);
    rewrite_fixture_returns(&fixture, |point| {
        point.classification != las::point::Classification::Ground
            || frame.forward(point.y, point.x).1.abs() > 25.0
    });
    let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let from = (fixture.source.lat, fixture.source.lon);
    let to = (fixture.target.lat, fixture.target.lon);
    let center = frame.inverse(0.0, 0.0);
    let sample = cached_surface_at(center.0, center.1).unwrap();
    assert_eq!(
        sample.support.unwrap().ground_method,
        geometry::GroundMethod::ClassifiedBracketed
    );
    assert_eq!(sample.support.unwrap().direct_ground_returns, 0);
    assert!(sample.support.unwrap().ground_source_distance_m.unwrap() < 300.0);
    assert!(sample.support.unwrap().rejection.is_none());
    assert_eq!(sample.obstruction_height_m, 6.0);
    assert_eq!(
        compose_clutter_profile(&[20.0; 10], &[41; 10], from, to, context.overlays()),
        vec![6.0; 10]
    );
    assert!(context.status(from, to, 10).interpolated_ground_probes > 0);
}

#[test]
fn ground_policy_native_open_ground_gap_remains_missing_with_visible_support() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture_with_span(0.0008);
    let frame = geometry::LocalFrame::for_pair(&fixture.plan.requests[0]);
    rewrite_fixture_returns(&fixture, |point| {
        point.classification != las::point::Classification::Ground
            || frame.forward(point.y, point.x).1 < -35.0
    });
    let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let from = (fixture.source.lat, fixture.source.lon);
    let to = (fixture.target.lat, fixture.target.lon);
    assert!(cached_surface_at(to.0, to.1).is_none());
    let support = cached_support_at_with_policy(to.0, to.1, GroundPolicy::ConservativeV1).unwrap();
    assert_eq!(support.ground_method, geometry::GroundMethod::Missing);
    assert_eq!(support.surface_method, geometry::SurfaceMethod::Observed);
    assert!(support.direct_surface_returns > 0);
    assert_eq!(support.direct_ground_returns, 0);
    assert_eq!(support.ground_source_distance_m, None);
    assert_eq!(support.rejection, Some(SupportRejection::MissingGround));
    assert_eq!(
        context.status(to, to, 1).observed_surface_probes,
        1,
        "missing DTM must not erase observed DSM evidence from diagnostics"
    );
    for policy in GroundPolicy::ALL {
        let profile = compose_clutter_profile_with_policy(
            &[20.0; 10],
            &[41; 10],
            from,
            to,
            context.overlays(),
            policy,
        );
        assert_eq!(profile.last(), Some(&20.0));
    }
    assert!(context.status(from, to, 10).missing_probes > 0);
}

#[test]
fn ground_policy_native_network_profiles_use_the_workers_captured_policy() {
    use crate::engine::propagation;
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _restore = RestorePropagation(propagation::settings());
    let fixture = native_profile_fixture_with_span(0.001);
    replace_fixture_with_roof_only(&fixture);
    write_class_tile(&fixture, 41);
    fixture
        .land_cover
        .load_cached_tile_for_point(fixture.source.lat, fixture.source.lon);
    fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let mut results = Vec::new();
    for policy in GroundPolicy::ALL {
        let mut settings = fixture.settings.clone();
        settings.itm_dsm.ground_policy = policy;
        let mut source = fixture.source.clone();
        let mut target = fixture.target.clone();
        source.node_type = crate::graph::models::NodeType::Repeater;
        target.node_type = crate::graph::models::NodeType::Repeater;
        source.antenna_height_agl = 1.5;
        target.antenna_height_agl = 1.5;
        let run = crate::link_solve::LinkSolve {
            cache: None,
            nodes: vec![source, target],
            target: None,
            frequency_mhz: 915.0,
            snr_marginal_db: -1000.0,
            ambient_noise: Default::default(),
            land_cover_config: Default::default(),
            terrain: fixture.terrain.clone(),
            land_cover: fixture.land_cover.clone(),
            population: Arc::new(crate::engine::population::PopulationManager::with_sources(
                Some(fixture._scratch.path().join("population")),
                Vec::new(),
            )),
            lidar_storage: Default::default(),
            population_data_revision: 0,
            propagation_status: "Captured ground policy".into(),
            propagation: settings.clone(),
            cancel: None,
            saved_links: None,
        };
        settings.itm_dsm.ground_policy = if policy == GroundPolicy::ConservativeV1 {
            GroundPolicy::LegacyMinimumReturnV1
        } else {
            GroundPolicy::ConservativeV1
        };
        propagation::configure(settings);
        let (sender, receiver) = std::sync::mpsc::channel();
        run.run(sender, crate::jobs::Wake::noop());
        let links: Vec<_> = receiver
            .try_iter()
            .flat_map(|message| match message {
                crate::jobs::CalcMessage::PartialResult(links) => links,
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(links.len(), 2);
        results.push(links[0].path_loss_db);
    }
    assert!(
        (results[0] - results[1]).abs() > 0.1,
        "network profiles must use their captured policy rather than the opposing global default"
    );
    // The expected direction guards against consistently using the globals.
    assert!(
        results[0] > results[1],
        "conservative categorical canopy must exceed legacy roof-only zero loss in this fixture"
    );
    assert!(!fixture._catalog.fixture_loaded_catalog());
}

#[test]
fn ground_policy_rejected_acquisitions_continue_without_mixing_ground_or_losing_zero() {
    let mut newest = (*grid_overlay(41, 41, vec![0.0; 41 * 41])).clone();
    newest.request_kind = Some(SurfaceRequestKind::Link);
    for cell in &mut newest.support[0].cells {
        cell.clear_ground();
        cell.observe_ground(false);
    }
    let mut older = (*grid_overlay(41, 41, vec![12.0; 41 * 41])).clone();
    older.request_kind = Some(SurfaceRequestKind::Blob);
    older.ground[0].values.fill(100.0);
    let mut combined = newest.clone();
    combined.obstruction.extend(older.obstruction.clone());
    combined.support.extend(older.support.clone());
    combined.ground.extend(older.ground.clone());
    for overlays in [
        vec![Arc::new(newest.clone()), Arc::new(older.clone())],
        vec![Arc::new(combined)],
    ] {
        let from = (0.0, -0.00005);
        let to = (0.0, 0.00005);
        assert_eq!(
            compose_clutter_profile_with_policy(
                &[20.0; 3],
                &[41; 3],
                from,
                to,
                &overlays,
                GroundPolicy::ConservativeV1
            ),
            vec![12.0; 3]
        );
        assert_eq!(
            compose_clutter_profile_with_policy(
                &[20.0; 3],
                &[41; 3],
                from,
                to,
                &overlays,
                GroundPolicy::LegacyMinimumReturnV1
            ),
            vec![0.0; 3]
        );
        let sample = overlays
            .iter()
            .find_map(|overlay| overlay.diagnostic_at(0.0, 0.0, GroundPolicy::ConservativeV1, true))
            .unwrap();
        assert_eq!(sample.dsm_elevation_m, Some(112.0));
    }
    for cell in &mut newest.support[0].cells {
        cell.mark_failed_source();
    }
    let overlays = [Arc::new(newest), Arc::new(older)];
    for policy in GroundPolicy::ALL {
        assert_eq!(
            sample_overlays_with_policy(&overlays, 0.0, 0.0, policy),
            SurfaceSample::Measured(12.0)
        );
        assert_eq!(
            sample_overlays_with_policy(&overlays[..1], 0.0, 0.0, policy),
            SurfaceSample::MissingData
        );
    }
}

#[test]
fn ground_policy_frozen_link_headless_point_profile_and_map_prefix_use_captured_policy() {
    use crate::engine::propagation;
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _restore = RestorePropagation(propagation::settings());
    let fixture = native_profile_fixture_with_span(0.001);
    replace_fixture_with_roof_only(&fixture);
    write_class_tile(&fixture, 41);
    fixture
        .land_cover
        .load_cached_tile_for_point(fixture.source.lat, fixture.source.lon);
    let categorical = crate::engine::landcover::LandCoverConfig::default();
    let mut source = fixture.source.clone();
    let mut target = fixture.target.clone();
    source.antenna_height_agl = 1.5;
    target.antenna_height_agl = 1.5;
    fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let mut profiles = Vec::new();
    let mut prefixes = Vec::new();
    for (policy, expected) in [
        (GroundPolicy::ConservativeV1, 20.0),
        (GroundPolicy::LegacyMinimumReturnV1, 0.0),
    ] {
        let mut settings = fixture.settings.clone();
        settings.itm_dsm.ground_policy = policy;
        let plan = SurfacePlan::cached(
            &[],
            &[PlannedLink {
                a: Site::new(&source),
                b: Site::new(&target),
                obstructable_spans: vec![(0.0, 1.0)],
            }],
            &fixture.land_cover,
            &settings,
            &fixture.cancel,
        );
        let context = plan.prepare(&fixture.cancel, false).unwrap();
        assert_eq!(
            surface_key_for(&plan.requests[0]),
            surface_key_for(&fixture.plan.requests[0]),
            "policy must reuse stored data"
        );
        let mut changed = settings.clone();
        changed.itm_dsm.ground_policy = if expected == 20.0 {
            GroundPolicy::LegacyMinimumReturnV1
        } else {
            GroundPolicy::ConservativeV1
        };
        propagation::configure(changed);
        for reference in [
            crate::graph::models::HeightReference::Ground,
            crate::graph::models::HeightReference::Surface,
        ] {
            source.antenna_height_reference = reference;
            target.antenna_height_reference = reference;
            let evaluated = crate::link_eval::evaluate_with_context(
                &source,
                &target,
                915.0,
                &fixture.terrain,
                &fixture.land_cover,
                &categorical,
                &context,
                &fixture.cancel,
            )
            .unwrap();
            assert_eq!(evaluated.clutter_profile, vec![expected; 10]);
            assert_eq!(evaluated.terrain_profile, vec![100.0; 10]);
            assert_eq!(evaluated.surface_status.ground_policy, policy);
            profiles.push(evaluated.path_loss_db);
        }
        source.antenna_height_reference = crate::graph::models::HeightReference::Ground;
        target.antenna_height_reference = crate::graph::models::HeightReference::Ground;
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.frequency_mhz = 915.0;
        prefixes.push(crate::link_path::evaluate_link_along_path(
            &mesh,
            &fixture.terrain,
            &fixture.land_cover,
            &categorical,
            &source,
            &target,
            &settings,
        ));
        let engine = crate::headless::engine::Engine::for_profile_tests(
            fixture._scratch.path(),
            fixture.terrain.clone(),
            fixture.land_cover.clone(),
            settings,
            categorical.clone(),
        );
        let point =
            crate::headless::query::point_report(&engine, source.lat, source.lon, 1.0).unwrap();
        assert_eq!(point.lidar_surface.unwrap().obstruction_height_m, 0.0);
        assert_eq!(
            point.measured_obstruction_height_m,
            if expected == 0.0 { Some(0.0) } else { None }
        );
        assert_eq!(point.lidar_support.unwrap().policy, policy);
        let profile = crate::headless::query::terrain_profile(
            &engine,
            (source.lat, source.lon),
            (target.lat, target.lon),
            Some(10),
        )
        .unwrap();
        assert!(
            profile
                .points
                .iter()
                .all(|point| point.clutter_m == expected && point.ground_m == 100.0)
        );
        assert_eq!(profile.surface_status.ground_policy, policy);
        let link = crate::headless::link::evaluate_link(
            &engine,
            &source,
            &target,
            915.0,
            crate::headless::link::ReferenceLevel::Sensitivity,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(link.surface_status.ground_policy, policy);
        assert_eq!(link.forward.path_loss_db, profiles[profiles.len() - 2]);
        let mut request = crate::headless::heights::HeightSolveRequest::new(
            crate::headless::heights::HeightGoal::Fresnel60,
        );
        request.max_height_m = 2.0;
        request.reference = crate::headless::link::ReferenceLevel::Sensitivity;
        let height = crate::headless::heights::solve(
            &engine,
            &source,
            &target,
            915.0,
            &request,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(height.surface_status.ground_policy, policy);
        assert_eq!(
            height.surface_status.policy_usable_probes,
            if expected == 0.0 { 10 } else { 0 }
        );
    }
    assert!(
        (profiles[0] - profiles[2]).abs() > 0.1,
        "fixture must distinguish policy effects on RF"
    );
    assert_eq!(
        prefixes[0].len(),
        9,
        "100 m path has ten profile vertices and nine evaluated prefixes"
    );
    assert!(
        prefixes[0]
            .iter()
            .zip(&prefixes[1])
            .any(|(a, b)| (a.1 - b.1).abs() > 0.1)
    );
    assert!(!fixture._catalog.fixture_loaded_catalog());
}

#[test]
fn ground_policy_support_changes_worker_identity_and_decoded_cost() {
    let original = (*grid_overlay(3, 3, vec![0.0; 9])).clone();
    let mut estimated = original.clone();
    for cell in &mut estimated.support[0].cells {
        cell.clear_ground();
        cell.observe_ground(false);
    }
    let estimated = estimated.with_ordering_digest();
    assert_ne!(original.ordering_digest, estimated.ordering_digest);
    assert_ne!(original.cache_fingerprint(), estimated.cache_fingerprint());
    let mut without_support = original.clone();
    without_support.support = Vec::new();
    assert_eq!(
        original.decoded_bytes() - without_support.decoded_bytes(),
        (std::mem::size_of::<geometry::SupportRaster>() + 9 * 8) as u64
    );
    let mut other_acquisition = original.clone();
    other_acquisition.acquisition_ids = vec!["another-survey".into()];
    assert_ne!(
        original.ordering_digest,
        other_acquisition.with_ordering_digest().ordering_digest
    );
}

#[test]
fn ground_policy_native_coverage_workers_keep_policy_after_global_changes() {
    use crate::engine::propagation;
    use crate::jobs::{CoverageAlgorithm, CoverageMergeMode, CoverageMode};
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _restore = RestorePropagation(propagation::settings());
    let fixture = native_profile_fixture_with_span(0.001);
    replace_fixture_with_roof_only(&fixture);
    write_class_tile(&fixture, 41);
    fixture
        .land_cover
        .load_cached_tile_for_point(fixture.source.lat, fixture.source.lon);
    fixture.plan.prepare(&fixture.cancel, true).unwrap();
    // Real flat DEM, kept separate from the 20 m native LAS elevations.
    let terrain_root = fixture._scratch.path().join("coverage-terrain");
    std::fs::create_dir_all(terrain_root.join("glo30")).unwrap();
    let mut encoder = tiff::encoder::TiffEncoder::new(
        std::fs::File::create(terrain_root.join(format!(
            "glo30/Copernicus_DSM_COG_10_{}{:02}_00_{}{:03}_00_DEM.tif",
            if fixture.source.lat >= 0.0 { 'N' } else { 'S' },
            (fixture.source.lat.floor() as i32).abs(),
            if fixture.source.lon >= 0.0 { 'E' } else { 'W' },
            (fixture.source.lon.floor() as i32).abs(),
        )))
        .unwrap(),
    )
    .unwrap();
    encoder
        .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
        .unwrap()
        .write_data(&[100.0; 4])
        .unwrap();
    drop(encoder);
    let terrain = Arc::new(
        crate::engine::terrain::TerrainManager::with_config_prepared(
            Some(terrain_root),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: true,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        ),
    );
    assert_eq!(
        terrain
            .get_elevation_sample_blocking(fixture.source.lat, fixture.source.lon)
            .source,
        crate::engine::terrain::ElevationSource::Glo30
    );
    let mut source = fixture.source.clone();
    source.antenna_height_agl = 1.5;
    source.coverage_resolution_m = 10.0;
    for algorithm in [
        CoverageAlgorithm::VertexGrid,
        CoverageAlgorithm::RadialSweep,
    ] {
        let mut by_policy = Vec::new();
        for policy in GroundPolicy::ALL {
            let mut by_global = Vec::new();
            for global in GroundPolicy::ALL {
                let mut captured = fixture.settings.clone();
                captured.itm_dsm.ground_policy = policy;
                captured.itm_dsm.land_cover_blobs = true;
                captured.itm_dsm.link_corridors = false;
                captured.itm_dsm.blob_max_range_m = 30.0;
                captured.itm_dsm.surface_context_m = 25.0;
                let plan = SurfacePlan::cached(
                    &[Site::new(&source)],
                    &[],
                    &fixture.land_cover,
                    &captured,
                    &fixture.cancel,
                );
                let context = plan.prepare(&fixture.cancel, false).unwrap();
                assert!(!context.overlays_for_node(&Site::new(&source)).is_empty());
                let (sender, receiver) = std::sync::mpsc::sync_channel(4);
                let run = crate::coverage_run::CoverageRun {
                    shared_surface_context: Default::default(),
                    nodes: vec![source.clone()],
                    is_preview: false,
                    target_nodes: None,
                    policy: crate::coverage_run::CoverageRunPolicy::Recompute,
                    test_node: fixture.target.clone(),
                    mode: CoverageMode::TxCoverage,
                    merge_mode: CoverageMergeMode::MaxFadeMargin,
                    algorithm,
                    frequency_mhz: 915.0,
                    snr_threshold: -1000.0,
                    best_unit_threshold: -1000.0,
                    snr_good: 20.0,
                    snr_fair: 10.0,
                    snr_marginal: -1000.0,
                    smooth_coverage_colors: false,
                    hex_resolution_m: 10.0,
                    range_m: 30.0,
                    angular_resolution_deg: 30.0,
                    visible_bounds: None,
                    best_unit_palette: crate::coverage_run::BEST_UNIT_PALETTE.to_vec(),
                    land_cover_config: Default::default(),
                    propagation: captured.clone(),
                    ambient_noise: Default::default(),
                    terrain: terrain.clone(),
                    land_cover: fixture.land_cover.clone(),
                    cache: Arc::new(Mutex::new(
                        crate::engine::coverage_cache::CoverageCache::new(fixture._scratch.path()),
                    )),
                    gpu: None,
                    use_gpu_acceleration: false,
                    lidar_storage: Default::default(),
                    cancel_flag: Arc::new(AtomicU64::new(1)),
                    version: 1,
                    is_height_study: false,
                    study_budget: None,
                    on_budget_exceeded: None,
                    on_missing_terrain: None,
                };
                captured.itm_dsm.ground_policy = global;
                propagation::configure(captured);
                let worker = std::thread::spawn(move || run.run(sender, crate::jobs::Wake::noop()));
                let mut cells = Vec::new();
                let mut finished = false;
                let mut unavailable = false;
                while let Ok(update) = receiver.recv_timeout(std::time::Duration::from_secs(30)) {
                    finished |= update.is_finished;
                    cells.extend(update.hexes.into_iter().map(|cell| {
                        unavailable |= cell.unavailable_offline;
                        let (lat, lon) = cell.center();
                        (lat.to_bits(), lon.to_bits(), cell.snr_db)
                    }));
                }
                worker.join().unwrap();
                assert!(!unavailable, "synthetic DEM must cover every cell");
                assert!(finished);
                assert!(!cells.is_empty());
                cells.sort_by_key(|cell| (cell.0, cell.1));
                by_global.push(cells);
            }
            assert_eq!(
                by_global[0], by_global[1],
                "{algorithm:?} escaped captured {policy:?}"
            );
            by_policy.push(by_global.remove(0));
        }
        assert_ne!(
            by_policy[0], by_policy[1],
            "{algorithm:?} must exercise actual LiDAR policy"
        );
    }
    let stored_predictions = std::fs::read_dir(fixture._scratch.path().join("coverage"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "rcov")
        })
        .count();
    assert_eq!(
        stored_predictions, 4,
        "two policies and two algorithms need distinct prediction identities; globals do not"
    );
    assert!(!fixture._catalog.fixture_loaded_catalog());
}
