//! Publication, persisted support, and incomplete-generation recovery.

use super::*;

#[test]
fn surface_manifest_preserves_selection_identity_at_fractional_resolutions() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture_with_span(0.0001);
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert_eq!(
        prepared.overlays.len(),
        1,
        "{:?}",
        prepared.preparation_failures
    );
    let directory = cache::Store::Surfaces
        .path()
        .unwrap()
        .join(surface_key_for(&fixture.plan.requests[0]));
    let mut manifest: SurfaceManifest =
        serde_json::from_slice(&std::fs::read(directory.join("surface.json")).unwrap()).unwrap();
    for index in 0..100 {
        let spacing = 0.9 + index as f64 * 0.025;
        manifest.resolution_m = spacing;
        for detail in &mut manifest.source_details {
            detail.requested_grid_spacing_m = spacing;
        }
        manifest.product_identity = manifest.selection_identity();
        let restored: SurfaceManifest =
            serde_json::from_slice(&serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
        assert_eq!(
            restored.product_identity,
            restored.selection_identity(),
            "stored selection identity changed at resolution {spacing:?}"
        );
        assert_eq!(
            restored.resolution_m.to_bits(),
            spacing.to_bits(),
            "manifest spacing lost a float bit"
        );
    }
}

#[test]
fn canceled_manifest_last_publication_preserves_the_previous_generation() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let original = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let directory = cache::Store::Surfaces
        .path()
        .unwrap()
        .join(surface_key_for(&fixture.plan.requests[0]));
    let previous = std::fs::read(directory.join("surface.json")).unwrap();
    let old = load_surface(&directory).unwrap();
    let stage = |prefix: &str| {
        let temporary = tempfile::tempdir_in(fixture._scratch.path()).unwrap();
        let mut manifest: SurfaceManifest = serde_json::from_slice(&previous).unwrap();
        for files in [
            &mut manifest.obstruction_files,
            &mut manifest.ground_files,
            &mut manifest.density_files,
            &mut manifest.support_files,
        ] {
            for file in files {
                let new = format!("{prefix}-{file}");
                std::fs::copy(directory.join(&*file), temporary.path().join(&new)).unwrap();
                *file = new;
            }
        }
        manifest.lidar_coverage_fraction = Some(0.5);
        manifest.preparation_report.acquisitions[0]
            .nodes
            .cache_corruptions = 1;
        manifest.preparation_report.acquisitions[0]
            .nodes
            .recovered_nodes = 1;
        let checkpoints = manifest.files().count() + 2;
        std::fs::write(
            temporary.path().join("surface.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        (temporary, checkpoints)
    };
    let (temporary, checkpoints) = stage("canceled");
    let seen = std::sync::atomic::AtomicUsize::new(0);
    let result = publish_surface(
        temporary.path(),
        &directory,
        &AtomicBool::new(false),
        &|| {
            if seen.fetch_add(1, Ordering::Relaxed) + 1 == checkpoints {
                Err(SurfaceError::canceled())
            } else {
                Ok(())
            }
        },
    );
    assert_eq!(result.unwrap_err().code, SurfaceErrorCode::Canceled);
    assert_eq!(
        std::fs::read(directory.join("surface.json")).unwrap(),
        previous
    );
    assert_eq!(
        load_surface(&directory).unwrap().cache_fingerprint(),
        old.cache_fingerprint()
    );
    assert!(!std::fs::read_dir(&directory).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("canceled-")
    }));
    let (temporary, _) = stage("committed");
    let refreshed = publish_surface(
        temporary.path(),
        &directory,
        &AtomicBool::new(false),
        &|| Ok(()),
    )
    .unwrap();
    assert!(refreshed.catalog_complete);
    assert!(load_surface(&directory).unwrap().catalog_complete);
    assert_eq!(refreshed.catalog_footprint_fraction, Some(0.5));
    assert_ne!(refreshed.cache_fingerprint(), old.cache_fingerprint());
    let point = (fixture.source.lat, fixture.source.lon);
    assert_eq!(
        sample_overlays(original.overlays(), point.0, point.1),
        SurfaceSample::Measured(6.0)
    );
}

#[test]
fn partial_source_report_and_failure_support_survive_real_disk_reload() {
    use crate::engine::lidar::report::{FailedNode, FailureStage};
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let original = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let key = surface_key_for(&fixture.plan.requests[0]);
    let directory = cache::Store::Surfaces.path().unwrap().join(&key);
    let path = directory.join("surface.json");
    let mut manifest: SurfaceManifest =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut summary = SupportSummary::default();
    for (file, obstruction) in manifest
        .support_files
        .iter()
        .zip(&original.overlays()[0].obstruction)
    {
        let mut support =
            geometry::read_support_raster(&directory.join(file), obstruction).unwrap();
        for cell in &mut support.cells {
            cell.mark_failed_source();
        }
        geometry::write_support_raster(&directory.join(file), &support).unwrap();
        summary.add_raster(&support, obstruction);
    }
    manifest.support_summary = summary;
    manifest.catalog_complete = false;
    let nodes = &mut manifest.preparation_report.acquisitions[0].nodes;
    nodes.selected_nodes += 1;
    nodes.failed_nodes.push(FailedNode {
        key: "0-0-0-0".into(),
        bounds: [-500.0, 500.0, -500.0, 500.0],
        stage: FailureStage::Decode,
        error: SurfaceError::new(SurfaceErrorCode::PdalFailed, "truncated synthetic node"),
        cached_candidate: true,
        attempts: 2,
    });
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    remove_test_surface(&key);
    INDEX.lock().unwrap().scanned = false;
    let reopened = fixture.plan.prepare(&fixture.cancel, false).unwrap();
    let from = (fixture.source.lat, fixture.source.lon);
    let to = (fixture.target.lat, fixture.target.lon);
    let status = reopened.status(from, to, 5);
    assert_eq!(status.policy_usable_probes, 0);
    assert_eq!(status.failed_source_probes, 5);
    assert_eq!(status.failed_nodes, 1);
    assert_eq!(status.catalog_incomplete_surfaces, 1);
    assert_eq!(
        status.source_reports[0].preparation.acquisitions[0]
            .nodes
            .failed_nodes[0]
            .key,
        "0-0-0-0"
    );
    for policy in GroundPolicy::ALL {
        assert_eq!(
            compose_clutter_profile_with_policy(
                &[20.0; 5],
                &[41; 5],
                from,
                to,
                reopened.overlays(),
                policy
            ),
            vec![20.0; 5]
        );
    }
    assert_eq!(
        load_surface(&directory).unwrap().preparation_report,
        manifest.preparation_report
    );
    // Published contexts own their original evidence and remain immutable.
    assert_eq!(
        sample_overlays(original.overlays(), from.0, from.1),
        SurfaceSample::Measured(6.0)
    );
}

#[test]
fn unavailable_acquisition_is_reported_when_no_surface_can_be_prepared() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    std::fs::remove_file(&fixture.path).unwrap();
    let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(context.overlays().is_empty());
    let status = context.status(
        (fixture.source.lat, fixture.source.lon),
        (fixture.target.lat, fixture.target.lon),
        3,
    );
    assert_eq!(
        status.failed_acquisitions, 1,
        "a failed acquisition disappeared from the result"
    );
    assert!(!status.source_reports.is_empty());
}

#[test]
fn incomplete_catalog_surface_refreshes_through_real_memory_and_disk_paths() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let initial = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(!initial.overlays().is_empty());
    let request = &fixture.plan.requests[0];
    let key = surface_key_for(request);
    let directory = cache::Store::Surfaces.path().unwrap().join(&key);
    let manifest_path = directory.join("surface.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    manifest["catalog_complete"] = serde_json::json!(false);
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    remove_test_surface(&key);
    INDEX.lock().unwrap().scanned = false;
    // Offline lookup loads the incomplete disk product into real decoded memory.
    assert!(lookup_with_policy(request, ReusePolicy::online()).is_some());
    rewrite_fixture_returns(&fixture, |point| {
        point.classification == las::point::Classification::Ground
    });
    crate::engine::download_tracker::set_offline(false);
    assert!(
        lookup_with_policy(request, ReusePolicy::online()).is_none(),
        "online lookup accepted incomplete memory/disk/index metadata"
    );
    let mut narrower = request.clone();
    narrower.corridor_spans = vec![(0.2, 0.8)];
    narrower.corridor_half_width_m *= 0.5;
    assert!(covering_surface(&narrower, ReusePolicy::Complete).is_none());
    assert!(covering_surface(&narrower, ReusePolicy::Partial).is_some());
    let (partial, _) = cached_request_overlays(request);
    assert!(
        !partial.is_empty(),
        "explicit partial fallback remains discoverable"
    );
    // Direct build-directory lookup cannot bypass the same predicate.
    let direct = load_or_build(
        request,
        &key,
        &fixture.cancel,
        crate::engine::download_tracker::cancel_all_generation(),
    )
    .unwrap();
    assert!(direct.catalog_complete);
    assert_eq!(
        direct.obstruction_height_m(fixture.source.lat, fixture.source.lon),
        Some(0.0)
    );
    let recovered = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let from = (fixture.source.lat, fixture.source.lon);
    assert_eq!(
        sample_overlays(recovered.overlays(), from.0, from.1),
        SurfaceSample::Measured(0.0)
    );
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    assert_eq!(saved["catalog_complete"], true);
    // Complete discovery with genuine footprint gaps stays reusable.
    let mut saved = saved;
    saved["lidar_coverage_fraction"] = serde_json::json!(0.55);
    std::fs::write(&manifest_path, serde_json::to_vec(&saved).unwrap()).unwrap();
    remove_test_surface(&key);
    std::fs::remove_file(&fixture.path).unwrap();
    let complete_partial = lookup_with_policy(request, ReusePolicy::online()).unwrap();
    assert_eq!(complete_partial.catalog_footprint_fraction(), Some(0.55));
    assert!(complete_partial.catalog_complete());
}

#[test]
fn incomplete_refresh_with_catalog_only_failure_keeps_generation_and_context_provenance() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture_with_span(0.001);
    let request = &fixture.plan.requests[0];
    let mut context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let directory = cache::Store::Surfaces
        .path()
        .unwrap()
        .join(surface_key_for(request));
    let previous = std::fs::read(directory.join("surface.json")).unwrap();
    let frame = geometry::LocalFrame::for_pair(request);
    rewrite_fixture_returns(&fixture, |point| frame.forward(point.y, point.x).1 < -10.0);
    // Native decoding and all four persistent planes are real. This fixture
    // supplies only discovery's completeness bit, without a provider call.
    let candidate_key = "catalog-subset-fixture";
    let candidate = load_or_build(
        request,
        candidate_key,
        &fixture.cancel,
        fixture.plan.download_generation,
    )
    .unwrap();
    assert!(candidate.preparation_report.complete());
    let point = (fixture.target.lat, fixture.target.lon);
    assert_eq!(
        candidate.sample_obstruction_height(point.0, point.1),
        SurfaceSample::MissingData
    );
    let staged = cache::Store::Surfaces.path().unwrap().join(candidate_key);
    let mut manifest: SurfaceManifest =
        serde_json::from_slice(&std::fs::read(staged.join("surface.json")).unwrap()).unwrap();
    manifest.catalog_complete = false;
    std::fs::write(
        staged.join("surface.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let checkpoints = std::sync::atomic::AtomicUsize::new(0);
    let canceled = publish_surface(&staged, &directory, &AtomicBool::new(false), &|| {
        if checkpoints.fetch_add(1, Ordering::Relaxed) + 1 == 2 {
            Err(SurfaceError::canceled())
        } else {
            Ok(())
        }
    })
    .unwrap_err();
    assert_eq!(canceled.code, SurfaceErrorCode::Canceled);
    let failure =
        publish_surface(&staged, &directory, &AtomicBool::new(false), &|| Ok(())).unwrap_err();
    assert_eq!(failure.code, SurfaceErrorCode::SurfaceIncomplete);
    assert!(!failure.source.as_ref().unwrap().catalog_complete);
    assert!(failure.source.as_ref().unwrap().preparation.complete());
    assert_eq!(
        std::fs::read(directory.join("surface.json")).unwrap(),
        previous
    );
    // Feed the actual publication failure into the frozen context, exactly
    // as prepare does when a replacement cannot be published.
    context.preparation_failures.push(failure);
    let status = context.status((fixture.source.lat, fixture.source.lon), point, 9);
    assert_eq!(status.policy_usable_probes, 9);
    assert_eq!(status.catalog_incomplete_surfaces, 1);
    assert_eq!(status.failed_nodes, 0);
    assert_eq!(status.failed_acquisitions, 0);
    assert_eq!(status.preparation_errors.len(), 1);
    assert_eq!(status.source_reports.len(), 1);
    assert!(!status.source_reports[0].catalog_complete);
    // With no previous useful generation, this same partial candidate is
    // still publishable and reloadable, preserving useful first results.
    let first_directory = fixture._scratch.path().join("first-partial");
    let first = publish_surface(&staged, &first_directory, &AtomicBool::new(false), &|| {
        Ok(())
    })
    .unwrap();
    assert!(!first.catalog_complete);
    assert!(load_surface(&first_directory).is_some());
}

#[test]
fn incomplete_refresh_preserves_useful_warm_and_disk_only_generations() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for disk_only in [false, true] {
        let fixture = native_profile_fixture_with_span(0.001);
        let request = &fixture.plan.requests[0];
        let catalog_key = cache::catalog_key(request);
        let complete_catalog = cache::load_catalog(&catalog_key).unwrap();
        let mut partial_catalog = complete_catalog.clone();
        let mut missing = partial_catalog.acquisitions[0].clone();
        missing.id = "missing-western-survey".into();
        missing.year += 1;
        missing.ept_url = fixture
            ._scratch
            .path()
            .join("missing.las")
            .to_string_lossy()
            .into_owned();
        missing.rings = vec![fixture_rectangle(&fixture.source, &fixture.target, true)];
        partial_catalog.acquisitions.insert(0, missing);
        cache::store_catalog(&catalog_key, &partial_catalog);
        let original = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let old = Arc::clone(&original.overlays()[0]);
        assert!(!old.preparation_report.complete());
        let from = (fixture.source.lat, fixture.source.lon);
        let to = (fixture.target.lat, fixture.target.lon);
        assert_eq!(original.status(from, to, 9).policy_usable_probes, 9);
        let key = surface_key_for(request);
        let directory = cache::Store::Surfaces.path().unwrap().join(&key);
        let previous = std::fs::read(directory.join("surface.json")).unwrap();
        let manifest: SurfaceManifest = serde_json::from_slice(&previous).unwrap();
        let previous_planes: Vec<_> = manifest
            .files()
            .map(|file| {
                (
                    file.to_string(),
                    std::fs::read(directory.join(file)).unwrap(),
                )
            })
            .collect();
        let native_bytes = std::fs::read(&fixture.path).unwrap();
        let frame = geometry::LocalFrame::for_pair(request);
        rewrite_fixture_returns(&fixture, |point| frame.forward(point.y, point.x).1 < -10.0);
        if disk_only {
            remove_test_surface(&key);
            INDEX.lock().unwrap().scanned = false;
        }
        // A complete cached catalog prevents provider calls; its ordinary
        // missing acquisition keeps this refreshed extraction incomplete.
        crate::engine::download_tracker::set_offline(false);
        let refreshed = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert_eq!(
            std::fs::read(directory.join("surface.json")).unwrap(),
            previous,
            "an incomplete refresh replaced the previous useful generation"
        );
        for (file, bytes) in &previous_planes {
            assert_eq!(std::fs::read(directory.join(file)).unwrap(), *bytes);
        }
        assert_eq!(refreshed.status(from, to, 9).policy_usable_probes, 9);
        assert_eq!(
            refreshed.overlays()[0].cache_fingerprint(),
            old.cache_fingerprint()
        );
        assert_eq!(Arc::ptr_eq(&refreshed.overlays()[0], &old), !disk_only);
        let attempted = refreshed.preparation_failures[0].source.as_ref().unwrap();
        assert_eq!(attempted.preparation.failed_acquisitions(), 1);
        assert!(
            attempted
                .preparation
                .acquisitions
                .iter()
                .map(|a| a.nodes.accepted_points)
                .sum::<u64>()
                < old
                    .preparation_report
                    .acquisitions
                    .iter()
                    .map(|a| a.nodes.accepted_points)
                    .sum::<u64>()
        );
        assert_eq!(refreshed.status(from, to, 9).preparation_errors.len(), 1);
        assert_eq!(refreshed.status(from, to, 9).failed_acquisitions, 2);
        // Failed refreshes are retryable. A complete recovery may replace
        // the old partial generation and retire its obsolete disk planes.
        std::fs::write(&fixture.path, native_bytes).unwrap();
        cache::store_catalog(&catalog_key, &complete_catalog);
        let recovered = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert!(recovered.preparation_failures.is_empty());
        assert!(recovered.overlays()[0].preparation_report.complete());
        assert_eq!(recovered.status(from, to, 9).policy_usable_probes, 9);
        assert_ne!(
            std::fs::read(directory.join("surface.json")).unwrap(),
            previous
        );
        assert_eq!(
            sample_overlays(original.overlays(), from.0, from.1),
            SurfaceSample::Measured(6.0)
        );
    }
}

#[test]
fn a_failed_acquisition_preserves_an_independent_useful_acquisition() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let request = &fixture.plan.requests[0];
    let key = cache::catalog_key(request);
    let mut catalog = cache::load_catalog(&key).unwrap();
    let mut broken = catalog.acquisitions[0].clone();
    broken.id = "missing-western-survey".into();
    broken.year += 1;
    broken.ept_url = fixture
        ._scratch
        .path()
        .join("missing.las")
        .to_string_lossy()
        .into_owned();
    broken.rings = vec![fixture_rectangle(&fixture.source, &fixture.target, true)];
    catalog.acquisitions.insert(0, broken);
    cache::store_catalog(&key, &catalog);
    let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(!context.overlays().is_empty());
    let from = (fixture.source.lat, fixture.source.lon);
    let to = (fixture.target.lat, fixture.target.lon);
    let status = context.status(from, to, 5);
    assert_eq!(status.failed_acquisitions, 1);
    assert_eq!(status.policy_usable_probes, 5);
    assert_eq!(
        compose_clutter_profile_with_policy(
            &[20.0; 5],
            &[41; 5],
            from,
            to,
            context.overlays(),
            GroundPolicy::ConservativeV1
        ),
        vec![6.0; 5]
    );
    let directory = cache::Store::Surfaces
        .path()
        .unwrap()
        .join(surface_key_for(request));
    let reloaded = load_surface(&directory).unwrap();
    assert_eq!(reloaded.preparation_report.failed_acquisitions(), 1);
    assert_eq!(
        reloaded.preparation_report.acquisitions[0].acquisition_id,
        "missing-western-survey"
    );
}

#[test]
fn hybrid_coverage_is_labelled_explicitly() {
    assert_eq!(
        hybrid_coverage_label(0.55),
        "catalog footprints cover approximately 55% of request probes; 45% outside catalog footprints"
    );
    assert_eq!(
        hybrid_coverage_label(1.0),
        "catalog footprints cover approximately 100% of request probes"
    );
}

#[test]
fn stored_bytes_are_attributed_to_link_blob_and_context_area() {
    let bytes = attributed_disk_bytes(
        100,
        CoverageAttribution {
            link_area_m2: 10.0,
            blob_area_m2: 20.0,
            context_area_m2: 70.0,
        },
    );
    assert_eq!(bytes, (10, 20, 70, 0));
    assert_eq!(
        attributed_disk_bytes(100, CoverageAttribution::default()),
        (0, 0, 0, 100)
    );
}

#[test]
fn link_manifest_attribution_has_no_context_area() {
    let settings = crate::engine::propagation::ItmDsmSettings::default();
    let request = request(
        ("a".to_string(), 47.0, -122.0),
        ("b".to_string(), 47.01, -121.99),
        settings.link_half_width_m,
        Vec::new(),
        &settings,
    );
    let frame = geometry::LocalFrame::for_pair(&request);
    let rings = geometry::surface_rings(&request, &frame);
    let (kind, attribution) = surface_attribution(&request, &rings, &frame);
    assert_eq!(kind, SurfaceRequestKind::Link);
    assert!(attribution.link_area_m2 > 0.0);
    assert_eq!(attribution.context_area_m2, 0.0);
    assert_eq!(attribution.blob_area_m2, 0.0);
}

#[test]
fn blob_manifest_attribution_separates_footprint_from_context() {
    let settings = crate::engine::propagation::ItmDsmSettings::default();
    let footprint = vec![
        (-122.001, 47.001),
        (-122.000, 47.001),
        (-122.000, 47.002),
        (-122.001, 47.002),
        (-122.001, 47.001),
    ];
    let request = request(
        ("blob".to_string(), 47.0, -122.0),
        ("edge".to_string(), 47.0, -121.99999),
        1.0,
        vec![footprint],
        &settings,
    );
    let frame = geometry::LocalFrame::for_pair(&request);
    let rings = geometry::surface_rings(&request, &frame);
    let (kind, attribution) = surface_attribution(&request, &rings, &frame);
    assert_eq!(kind, SurfaceRequestKind::Blob);
    assert!(attribution.blob_area_m2 > 0.0);
    assert!(attribution.context_area_m2 > attribution.blob_area_m2);
    assert_eq!(attribution.link_area_m2, 0.0);
}

#[test]
fn identical_incomplete_refresh_preserves_disk_surface_identity() {
    use crate::engine::lidar::plan::RequestPlan;
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture_with_span(0.0005);
    let request = &fixture.plan.requests[0];
    let mut selected = RequestPlan::resolve(&expanded_for_miss(request), &fixture.cancel)
        .expect("fixture plan resolves");
    selected.coverage.catalog_complete = false;
    let key = surface_key_for(request);
    let generation = crate::engine::download_tracker::cancel_all_generation();

    let prior = load_or_build_planned_once(
        request,
        &key,
        &fixture.cancel,
        generation,
        Some(&selected),
        false,
    )
    .unwrap();
    assert!(prior.disk_identity.is_some());
    let manifest_path = cache::Store::Surfaces
        .path()
        .unwrap()
        .join(&key)
        .join("surface.json");
    let prior_manifest = std::fs::read(&manifest_path).unwrap();

    remove_test_surface(&key);
    let refreshed =
        load_or_build_planned(request, &key, &fixture.cancel, generation, Some(&selected)).unwrap();
    assert!(
        refreshed.disk_identity.is_some(),
        "identical incomplete refresh must preserve disk identity"
    );
    assert_eq!(refreshed.cache_fingerprint(), prior.cache_fingerprint());
    assert_eq!(std::fs::read(&manifest_path).unwrap(), prior_manifest);
}
