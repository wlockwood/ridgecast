//! Coverage context isolation and cache preflight.

use super::*;

#[test]
fn narrow_cached_corridor_is_discoverable_after_coverage_and_context_stays_frozen() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    cache::configure(scratch.path());
    let a = Site {
        id: 81011,
        name: "A".into(),
        lat: 18.123,
        lon: 12.345,
    };
    let b = Site {
        id: 81012,
        name: "B".into(),
        lat: 18.123,
        lon: 12.346,
    };
    let settings = crate::engine::propagation::PropagationSettings {
        itm_dsm: crate::engine::propagation::ItmDsmSettings {
            catalog_source_id: None,
            link_corridors: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let land_cover =
        crate::engine::landcover::LandCoverManager::new(Some(scratch.path().join("land-cover")));
    let cancel = Arc::new(AtomicBool::new(false));
    let plan = SurfacePlan::new(
        &[],
        &[PlannedLink {
            a: a.clone(),
            b: b.clone(),
            obstructable_spans: vec![(0.0, 0.2)],
        }],
        &land_cover,
        &settings,
        &cancel,
    );
    let request = &plan.requests[0];
    let key = surface_key_for(request);
    let mut overlay = (*grid_overlay(41, 41, vec![6.0; 41 * 41])).clone();
    overlay.frame = geometry::LocalFrame::centered(a.lat, a.lon);
    overlay.dsm_source = Some(settings.itm_dsm.dsm_source);
    overlay.bounds = GeoBounds {
        west: a.lon - 0.0002,
        east: a.lon + 0.0002,
        south: a.lat - 0.0002,
        north: a.lat + 0.0002,
    };
    overlay.request_kind = Some(SurfaceRequestKind::Link);
    SURFACES
        .lock()
        .unwrap()
        .insert(key.clone(), Arc::new(overlay.clone()));
    let frozen = plan.prepare(&cancel, false).unwrap();
    assert_eq!(
        sample_overlays(frozen.overlays(), a.lat, a.lon),
        SurfaceSample::Measured(6.0)
    );

    let coverage = SurfacePlan::new(&[], &[], &land_cover, &settings, &cancel);
    assert!(coverage.plan(&cancel).is_none());
    let individual = SurfacePlan::new(
        &[],
        &[PlannedLink {
            a: b.clone(),
            b: a.clone(),
            obstructable_spans: vec![(0.0, 1.0)],
        }],
        &land_cover,
        &settings,
        &cancel,
    )
    .prepare(&cancel, false)
    .unwrap();
    assert_eq!(
        sample_overlays(individual.overlays(), a.lat, a.lon),
        SurfaceSample::Measured(6.0)
    );
    assert_eq!(
        individual
            .status((a.lat, a.lon), (b.lat, b.lon), 10)
            .use_kind,
        SurfaceUse::Partial
    );

    overlay.obstruction[0]
        .levels
        .fill(geometry::quantize_obstruction(12.0));
    SURFACES
        .lock()
        .unwrap()
        .insert(key.clone(), Arc::new(overlay));
    assert_eq!(
        sample_overlays(frozen.overlays(), a.lat, a.lon),
        SurfaceSample::Measured(6.0),
        "cache refresh mutated a running job"
    );
    assert!(!frozen.accepts_link((a.lat, a.lon), (b.lat, b.lon + 0.01)));
    assert!(frozen.accepts_link((b.lat, b.lon), (a.lat, a.lon)));
    remove_test_surface(&key);
}

#[test]
fn missing_footprint_warns_for_its_site_in_any_region() {
    let mut context = admission_context(Vec::new());
    let missing = Site {
        id: 1,
        name: "Tokyo".into(),
        lat: 35.5,
        lon: 139.5,
    };
    let known = Site {
        id: 2,
        name: "London".into(),
        lat: 51.5,
        lon: -0.1,
    };
    context.plan.footprint_inputs_complete = false;
    context
        .plan
        .incomplete_footprint_sites
        .push((missing.lat, missing.lon));
    assert!(context.node_needs_surface(&missing));
    assert!(!context.node_needs_surface(&known));
    assert!(!context.plan.for_node(&missing).footprint_inputs_complete);
    assert!(context.plan.for_node(&known).footprint_inputs_complete);
}

#[test]
fn missing_blob_footprint_inputs_prevent_persistent_result_cache() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let cover = crate::engine::landcover::LandCoverManager::new(Some(root.path().to_path_buf()));
    let mut settings = crate::engine::propagation::PropagationSettings::default();
    settings.itm_dsm.land_cover_blobs = true;
    let site = Site::new(&crate::headless::link::default_receiver());
    let cancel = Arc::new(AtomicBool::new(false));
    let plan = SurfacePlan::cached(&[site], &[], &cover, &settings, &cancel);
    let prepared = plan.prepare(&cancel, false).unwrap();
    assert!(
        !prepared.persistent_cache_eligible(),
        "no footprint request is not evidence of complete preparation"
    );
}

#[test]
fn replaced_or_evicted_native_surface_prevents_persistent_result_cache() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("surface.json");
    std::fs::write(&path, b"original generation").unwrap();
    let mut overlay = overlay_of(obstruction_raster(1, 1, 0.0, 0.0, &[5.0]));
    overlay.dsm_source = Some(DsmSource::Usgs3dep);
    overlay.catalog_complete = true;
    overlay.disk_identity = Some((
        root.path().to_path_buf(),
        crate::engine::link_cache::metadata_inventory(root.path(), &|| true).unwrap(),
    ));
    let context = admission_context(vec![Arc::new(overlay)]);
    assert!(context.persistent_cache_eligible());
    std::fs::write(&path, b"replacement generation with different bytes").unwrap();
    assert!(
        !context.persistent_cache_eligible(),
        "a resident surface cannot be labeled as the replacement disk generation"
    );
    std::fs::remove_file(path).unwrap();
    assert!(!context.persistent_cache_eligible());
}

#[test]
fn a_node_is_only_as_ready_as_its_least_complete_ground() {
    // One node with a blob that has arrived and a corridor that has not.
    // Reporting it as half done would be generous; it cannot be calculated
    // until both are in hand.
    use crate::engine::lidar::plan::{RequestTiles, TilePlan};
    let plan = NetworkPlan {
        tiles: TilePlan {
            per_request: vec![
                RequestTiles {
                    cached: 4,
                    missing: Vec::new(),
                },
                RequestTiles {
                    cached: 0,
                    missing: vec!["x".into(), "y".into()],
                },
            ],
            ..Default::default()
        },
        owners: vec![vec![1], vec![1, 2]],
    };

    let nothing = std::collections::HashSet::new();
    let fractions = plan.node_fractions(&nothing);
    assert_eq!(fractions[&1], 0.0, "the corridor holds node 1 back");
    assert_eq!(fractions[&2], 0.0);

    let mut half: std::collections::HashSet<String> = std::collections::HashSet::new();
    half.insert("x".into());
    let fractions = plan.node_fractions(&half);
    assert_eq!(fractions[&1], 0.5);

    half.insert("y".into());
    let fractions = plan.node_fractions(&half);
    assert_eq!(fractions[&1], 1.0, "both ends of its ground have arrived");
    assert_eq!(fractions[&2], 1.0);
}

#[test]
fn a_node_whose_ground_is_all_cached_never_shows_as_waiting() {
    use crate::engine::lidar::plan::{RequestTiles, TilePlan};
    let plan = NetworkPlan {
        tiles: TilePlan {
            per_request: vec![RequestTiles {
                cached: 9,
                missing: Vec::new(),
            }],
            ..Default::default()
        },
        owners: vec![vec![7]],
    };
    assert_eq!(
        plan.node_fractions(&std::collections::HashSet::new())[&7],
        1.0
    );
}

/// Coverage for one node must survive preparing a different node's ground.
/// The previous cache policy invalidated every node whenever any LiDAR
/// surface was added, making the common A -> B -> A selection sequence
/// re-request terrain for A.
#[test]
fn coverage_for_a_survives_preparing_b() {
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let scratch = std::env::temp_dir().join(format!(
        "ridgecast-recover-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).expect("scratch directory");
    crate::engine::lidar::cache::configure(&scratch);

    let surface = overlay_of(obstruction_raster(3, 3, -1.0, 1.0, &[0.0; 9]));
    let directory = scratch.join("surfaces").join("node-blob");
    let cache = crate::engine::coverage_cache::CoverageCache::new(&scratch);

    // Select A and store its result.
    index_surface("node-a-blob", &directory, &surface);
    cache.write_cache([1; 32], &[12.0, -3.5, 40.0]);

    // Select B. Its previously unseen ground advances the global surface
    // index, but that must not evict A's independent coverage grid.
    index_surface("node-b-blob", &directory, &surface);
    cache.write_cache([2; 32], &[7.0]);

    // Re-select A: it should be served directly from disk/memory and no
    // terrain preparation is required.
    assert!(cache.has_cache([1; 32]), "A was evicted after preparing B");
    assert_eq!(cache.read_cache([1; 32]), Some(vec![12.0, -3.5, 40.0]));

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn coverage_cache_hits_keep_their_preflight_surfaces_when_new_nodes_prepare() {
    use crate::coverage_run::{BEST_UNIT_PALETTE, CoverageRun, CoverageRunPolicy};
    use crate::engine::coverage_cache::CoverageCache;
    use crate::jobs::{CoverageAlgorithm, CoverageMergeMode, CoverageMode, Wake};
    use std::sync::atomic::AtomicU64;
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let scratch = tempfile::tempdir().unwrap();
    let _root = cache::TestRootRestore::replace(scratch.path());
    let terrain = Arc::new(
        crate::engine::terrain::TerrainManager::with_config_prepared(
            Some(scratch.path().to_path_buf()),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        ),
    );
    let land_cover = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
        scratch.path().join("landcover"),
    )));
    let mut encoder = tiff::encoder::TiffEncoder::new(
        std::fs::File::create(terrain.cache_dir().join("3dep13/USGS_13_n44w079.tif")).unwrap(),
    )
    .unwrap();
    encoder
        .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
        .unwrap()
        .write_data(&[100.0; 4])
        .unwrap();
    drop(encoder);
    let mut encoder = tiff::encoder::TiffEncoder::new(
        std::fs::File::create(land_cover.cache_dir().join("nlcd_n43_w079.tif")).unwrap(),
    )
    .unwrap();
    encoder
        .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
        .unwrap()
        .write_data(&[41; 4])
        .unwrap();
    drop(encoder);
    let bounds = GeoBounds {
        west: -78.501,
        east: -78.499,
        south: 43.499,
        north: 43.501,
    };
    let make_overlay = |height| {
        let mut overlay = overlay_of(obstruction_raster(3, 3, -1.0, 1.0, &[height; 9]));
        overlay.frame = geometry::LocalFrame::aligned(43.5, -78.5, 0.0);
        overlay.bounds = bounds;
        overlay.dsm_source = Some(DsmSource::Usgs3dep);
        overlay.with_ordering_digest()
    };
    let old_key = "coverage-hit-old";
    let new_key = "coverage-hit-new";
    let _old_cleanup = TestSurfaceCleanup(old_key.into());
    let _new_cleanup = TestSurfaceCleanup(new_key.into());
    let directory = scratch.path().join("surfaces");
    let old_surface = Arc::new(make_overlay(6.0));
    index_surface(old_key, &directory, &old_surface);
    SURFACES.lock().unwrap().insert(old_key.into(), old_surface);
    let mut propagation = crate::engine::propagation::PropagationSettings::default();
    propagation.itm_dsm.catalog_source_id = None;
    propagation.itm_dsm.land_cover_blobs = true;
    let cache = Arc::new(Mutex::new(CoverageCache::new(scratch.path())));
    for count in [5, 7] {
        let run = CoverageRun {
            shared_surface_context: Default::default(),
            nodes: (1..=count)
                .map(|id| {
                    crate::graph::models::NodeProfile {
                        id,
                        lat: 43.5,
                        lon: -78.5,
                        antenna_height_agl: Some(10.0 + id as f64),
                        ..Default::default()
                    }
                    .resolve(None)
                })
                .collect(),
            is_preview: false,
            target_nodes: None,
            policy: CoverageRunPolicy::Normal,
            test_node: crate::graph::models::NodeProfile::default().resolve(None),
            mode: CoverageMode::TxCoverage,
            merge_mode: CoverageMergeMode::MaxFadeMargin,
            algorithm: CoverageAlgorithm::VertexGrid,
            frequency_mhz: 146.0,
            snr_threshold: -1000.0,
            best_unit_threshold: -1000.0,
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marginal: -1000.0,
            smooth_coverage_colors: false,
            hex_resolution_m: 250.0,
            range_m: 1000.0,
            angular_resolution_deg: 10.0,
            visible_bounds: None,
            best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
            land_cover_config: crate::engine::landcover::LandCoverConfig::default(),
            propagation: propagation.clone(),
            ambient_noise: crate::engine::ambient_noise::AmbientNoiseConfig::default(),
            terrain: terrain.clone(),
            land_cover: land_cover.clone(),
            cache: cache.clone(),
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
        // With two misses and a rendezvous channel, the second Queued send
        // blocks preparation until the receiver publishes the new crop.
        let (tx, rx) = std::sync::mpsc::sync_channel(0);
        let worker = std::thread::spawn(move || run.run(tx, Wake::noop()));
        let mut solved = std::collections::BTreeSet::new();
        let mut published = false;
        let mut finished = false;
        while let Ok(update) = rx.recv_timeout(std::time::Duration::from_secs(30)) {
            if let Some((id, stage, _)) = update.node_progress {
                if count == 7 && stage == crate::node_work::NodeWorkStage::Queued && !published {
                    assert_eq!(id, 6, "the five completed nodes must be preflight hits");
                    let new_surface = Arc::new(make_overlay(12.0));
                    index_surface(new_key, &directory, &new_surface);
                    SURFACES.lock().unwrap().insert(new_key.into(), new_surface);
                    published = true;
                }
                if stage == crate::node_work::NodeWorkStage::Solving {
                    solved.insert(id);
                }
            }
            assert!(update.hexes.iter().all(|cell| !cell.unavailable_offline));
            finished |= update.is_finished;
        }
        worker.join().unwrap();
        assert!(finished);
        let expected = if count == 5 {
            vec![1, 2, 3, 4, 5]
        } else {
            vec![6, 7]
        };
        assert_eq!(solved.into_iter().collect::<Vec<_>>(), expected);
        if count == 7 {
            assert!(published);
        }
    }
}

#[test]
fn cached_node_surface_stopped_cold_scan_does_not_publish_partial_index() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let _residency = TestSurfaceResidencyRestore::isolate();
    let fixture = native_profile_fixture();
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(!prepared.overlays().is_empty());
    let key = surface_key_for(&fixture.plan.requests[0]);
    *INDEX.lock().unwrap() = SurfaceIndex::default();
    let polls = std::cell::Cell::new(0);
    super::super::surface_cache::ensure_surface_index_if(&|| {
        polls.set(polls.get() + 1);
        polls.get() < 3
    });
    assert!(polls.get() >= 3);
    assert!(!INDEX.lock().unwrap().scanned);
    ensure_surface_index();
    let index = INDEX.lock().unwrap();
    assert!(index.scanned);
    assert!(index.entries.iter().any(|entry| entry.key == key));
}

#[test]
fn cached_node_surface_cancelled_fallback_skips_disk_decode() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let _residency = TestSurfaceResidencyRestore::isolate();
    let fixture = native_profile_fixture_with_span(0.0005);
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(!prepared.overlays().is_empty());
    drop(prepared);
    SURFACES.lock().unwrap().entries.clear();

    // A stop between planning and cache-only preparation must prevent disk reads.
    let stopped = Arc::new(AtomicBool::new(true));
    assert!(fixture.plan.prepare(&stopped, false).is_none());
    assert!(SURFACES.lock().unwrap().entries.is_empty());
    let retry = fixture.plan.prepare(&fixture.cancel, false).unwrap();
    assert!(!retry.overlays().is_empty());
}

#[test]
fn cached_node_surface_revision_matches_prepare_without_decoding_persisted_rasters() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _residency = TestSurfaceResidencyRestore::isolate();
    let fixture = native_profile_fixture_with_span(0.0005);

    let mut encoder = tiff::encoder::TiffEncoder::new(
        std::fs::File::create(fixture.land_cover.cache_dir().join("nlcd_n43_w079.tif")).unwrap(),
    )
    .unwrap();
    encoder
        .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
        .unwrap()
        .write_data(&[41; 4])
        .unwrap();
    drop(encoder);

    let mut blob_settings = fixture.settings.clone();
    blob_settings.itm_dsm.land_cover_blobs = true;
    let site = Site::new(&fixture.source);
    let blob_req = {
        let _settings = crate::engine::propagation::enter_settings_snapshot(blob_settings.clone());
        blob_request(&site, &fixture.land_cover)
            .expect("land-cover clutter around source yields a blob request")
    };
    let _blob_cleanup = TestSurfaceCleanup(surface_key_for(&blob_req));

    // Build and persist the link corridor surface (via fixture.plan, which uses
    // the isolated LAS catalog) so its on-disk manifest records ordering_digest
    // and fingerprint via publish_surface_inner.
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(!prepared.overlays().is_empty());
    let primary_key = surface_key_for(&fixture.plan.requests[0]);
    let primary_dir = cache::Store::Surfaces.path().unwrap().join(&primary_key);
    let manifest_bytes = std::fs::read(primary_dir.join("surface.json")).unwrap();
    let written_manifest: SurfaceManifest = serde_json::from_slice(&manifest_bytes).unwrap();
    assert!(written_manifest.ordering_digest.is_some());
    assert!(written_manifest.fingerprint.is_some());
    drop(prepared);

    // Create a second overlapping persisted directory so overlay ordering among
    // multiple cached surfaces is exercised too.
    let secondary_key = format!("itm-v{ALGORITHM_VERSION}-cached-node-rev-overlap-secondary");
    let _secondary_cleanup = TestSurfaceCleanup(secondary_key.clone());
    let secondary_dir = cache::Store::Surfaces.path().unwrap().join(secondary_key);
    std::fs::create_dir_all(&secondary_dir).unwrap();
    for file in written_manifest.files() {
        std::fs::copy(primary_dir.join(file), secondary_dir.join(file)).unwrap();
    }
    let mut secondary_manifest: SurfaceManifest = serde_json::from_slice(&manifest_bytes).unwrap();
    secondary_manifest.request_kind = Some(SurfaceRequestKind::Blob);
    secondary_manifest.bearing_rad += 0.1;
    secondary_manifest.product_identity = secondary_manifest.selection_identity();
    secondary_manifest.payload_identity = secondary_manifest.payload_file_identity(&secondary_dir);
    write_surface_manifest(&secondary_dir, &secondary_manifest).unwrap();
    let secondary = load_surface(&secondary_dir).expect("valid overlapping surface");
    secondary_manifest.ordering_digest = Some(secondary.ordering_digest);
    secondary_manifest.fingerprint = Some(secondary.cache_fingerprint());
    write_surface_manifest(&secondary_dir, &secondary_manifest).unwrap();
    drop(secondary);

    SURFACES.lock().unwrap().entries.clear();
    *INDEX.lock().unwrap() = SurfaceIndex::default();
    let disk_hits_before = DISK_HITS.load(Ordering::Relaxed);
    FINGERPRINT_PAYLOAD_READS.with(|reads| reads.set(0));

    let fast_revision =
        cached_node_surface_revision(&site, &fixture.land_cover, &blob_settings, &fixture.cancel);
    assert_ne!(fast_revision, 0);
    assert_eq!(
        DISK_HITS.load(Ordering::Relaxed),
        disk_hits_before,
        "persisted manifest metadata must not decode surface rasters from disk"
    );
    assert_eq!(
        FINGERPRINT_PAYLOAD_READS.with(|reads| reads.get()),
        0,
        "persisted manifest metadata must not hash raster payloads"
    );

    let exact_revision =
        node_surface_revision_with_settings(&site, &fixture.land_cover, &blob_settings);
    assert_eq!(
        fast_revision, exact_revision,
        "metadata-only revision must match full SurfacePlan::cached prepare()"
    );

    // An indexed generation cannot keep serving its fingerprint after
    // the raster and its decoded Arc disappear.
    let removed = primary_dir.join(written_manifest.obstruction_files.first().unwrap());
    let original = std::fs::read(&removed).unwrap();
    std::fs::remove_file(&removed).unwrap();
    SURFACES.lock().unwrap().entries.clear();
    let missing_revision =
        cached_node_surface_revision(&site, &fixture.land_cover, &blob_settings, &fixture.cancel);
    assert_ne!(missing_revision, exact_revision);
    assert_eq!(
        missing_revision,
        node_surface_revision_with_settings(&site, &fixture.land_cover, &blob_settings)
    );
    std::fs::write(&removed, original).unwrap();

    // Older manifests may have the content digest but lack a publication receipt.
    // They fall back to decoding and produce the same revision.
    let mut legacy_manifest = written_manifest;
    legacy_manifest.payload_identity = None;
    write_surface_manifest(&primary_dir, &legacy_manifest).unwrap();
    SURFACES.lock().unwrap().entries.clear();
    *INDEX.lock().unwrap() = SurfaceIndex::default();

    let fallback_revision =
        cached_node_surface_revision(&site, &fixture.land_cover, &blob_settings, &fixture.cancel);
    assert_eq!(fallback_revision, exact_revision);
}

#[test]
fn cached_node_surface_status_classifies_fallback_and_uncovered_states() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _residency = TestSurfaceResidencyRestore::isolate();
    clear_uncovered_surfaces();
    let fixture = native_profile_fixture_with_span(0.0005);

    let site = Site::new(&fixture.source);
    let mut settings = fixture.settings.clone();
    settings.itm_dsm.land_cover_blobs = false;
    assert_eq!(
        cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
        CachedNodeSurfaceStatus::NoSurfaceNeeded
    );

    settings.itm_dsm.land_cover_blobs = true;
    let alaska = Site {
        id: 99,
        name: "Alaska".into(),
        lat: 61.5,
        lon: -148.5,
    };
    assert_eq!(
        cached_node_surface_status(&alaska, &fixture.land_cover, &settings, &fixture.cancel),
        CachedNodeSurfaceStatus::NeedsPreparation
    );

    assert_eq!(
        cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
        CachedNodeSurfaceStatus::NeedsPreparation,
        "missing CONUS NLCD tile can still be fetched"
    );

    let mut encoder = tiff::encoder::TiffEncoder::new(
        std::fs::File::create(fixture.land_cover.cache_dir().join("nlcd_n43_w079.tif")).unwrap(),
    )
    .unwrap();
    encoder
        .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
        .unwrap()
        .write_data(&[41; 4])
        .unwrap();
    drop(encoder);

    assert_eq!(
        cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
        CachedNodeSurfaceStatus::NeedsPreparation
    );

    let blob_req = {
        let _settings = crate::engine::propagation::enter_settings_snapshot(settings.clone());
        blob_request(&site, &fixture.land_cover).expect("blob request for loaded CONUS tile")
    };
    let _blob_cleanup = TestSurfaceCleanup(surface_key_for(&blob_req));
    record_uncovered_surface(&blob_req);
    assert_eq!(
        cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
        CachedNodeSurfaceStatus::ConfirmedUncovered
    );

    // Clearing only in-memory LRU simulates an app restart: persisted record on disk remains usable.
    clear_uncovered_surfaces_memory_only();
    assert_eq!(
        cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
        CachedNodeSurfaceStatus::ConfirmedUncovered
    );

    clear_uncovered_surfaces();
    assert_eq!(
        cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
        CachedNodeSurfaceStatus::NeedsPreparation
    );

    record_uncovered_surface(&blob_req);
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(!prepared.overlays().is_empty());
    assert!(
        !is_confirmed_uncovered(&blob_req),
        "indexing a covering surface clears stale negative entries"
    );
    assert!(matches!(
        cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
        CachedNodeSurfaceStatus::Measured(rev) if rev != 0
    ));
    clear_uncovered_surfaces();
}

#[test]
fn cached_multi_node_run_with_measured_blobs_skips_surface_decode_and_solving() {
    use crate::calc_phases::CalcPhase;
    use crate::coverage_run::{BEST_UNIT_PALETTE, CoverageRun, CoverageRunPolicy};
    use crate::engine::coverage_cache::CoverageCache;
    use crate::jobs::{CoverageAlgorithm, CoverageMergeMode, CoverageMode, Wake};
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _residency = TestSurfaceResidencyRestore::isolate();
    let fixture = native_profile_fixture_with_span(0.0005);
    let mut terrain_cfg = fixture.terrain.config();
    terrain_cfg.enable_3dep_s3_mirror = true;
    terrain_cfg.downloads_offline = true;
    fixture.terrain.update_config(terrain_cfg);

    let dir_3dep = fixture.terrain.cache_dir().join("3dep13");
    std::fs::create_dir_all(&dir_3dep).unwrap();
    let mut encoder = tiff::encoder::TiffEncoder::new(
        std::fs::File::create(dir_3dep.join("USGS_13_n44w079.tif")).unwrap(),
    )
    .unwrap();
    encoder
        .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
        .unwrap()
        .write_data(&[100.0; 4])
        .unwrap();
    drop(encoder);
    let mut encoder = tiff::encoder::TiffEncoder::new(
        std::fs::File::create(fixture.land_cover.cache_dir().join("nlcd_n43_w079.tif")).unwrap(),
    )
    .unwrap();
    encoder
        .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
        .unwrap()
        .write_data(&[41; 4])
        .unwrap();
    drop(encoder);

    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(!prepared.overlays().is_empty());
    drop(prepared);

    let mut blob_settings = fixture.settings.clone();
    blob_settings.itm_dsm.land_cover_blobs = true;
    let nodes: Vec<_> = (1..=4)
        .map(|id| {
            crate::graph::models::NodeProfile {
                id,
                lat: fixture.source.lat,
                lon: fixture.source.lon,
                antenna_height_agl: Some(10.0 + id as f64),
                ..Default::default()
            }
            .resolve(None)
        })
        .collect();
    let cache = Arc::new(Mutex::new(CoverageCache::new(fixture._scratch.path())));
    let make_run = || CoverageRun {
        shared_surface_context: Default::default(),
        nodes: nodes.clone(),
        is_preview: false,
        target_nodes: None,
        policy: CoverageRunPolicy::Normal,
        test_node: crate::graph::models::NodeProfile::default().resolve(None),
        mode: CoverageMode::TxCoverage,
        merge_mode: CoverageMergeMode::MaxFadeMargin,
        algorithm: CoverageAlgorithm::VertexGrid,
        frequency_mhz: 915.0,
        snr_threshold: -1000.0,
        best_unit_threshold: -1000.0,
        snr_good: 20.0,
        snr_fair: 10.0,
        snr_marginal: -1000.0,
        smooth_coverage_colors: false,
        hex_resolution_m: 250.0,
        range_m: 500.0,
        angular_resolution_deg: 10.0,
        visible_bounds: None,
        best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
        land_cover_config: crate::engine::landcover::LandCoverConfig::default(),
        propagation: blob_settings.clone(),
        ambient_noise: crate::engine::ambient_noise::AmbientNoiseConfig::default(),
        terrain: fixture.terrain.clone(),
        land_cover: fixture.land_cover.clone(),
        cache: cache.clone(),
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

    // First run populates the coverage cache.
    let (tx1, rx1) = std::sync::mpsc::sync_channel(64);
    let worker1 = std::thread::spawn({
        let run = make_run();
        move || run.run(tx1, Wake::noop())
    });
    let mut first_finished = false;
    while let Ok(update) = rx1.recv_timeout(std::time::Duration::from_secs(30)) {
        first_finished |= update.is_finished;
    }
    worker1.join().unwrap();
    assert!(first_finished);

    // Evict decoded surfaces and reset the index so the second run exercises
    // a cold-process cached-coverage run with land_cover_blobs enabled.
    SURFACES.lock().unwrap().entries.clear();
    *INDEX.lock().unwrap() = SurfaceIndex::default();
    let disk_hits_before = DISK_HITS.load(Ordering::Relaxed);
    FINGERPRINT_PAYLOAD_READS.with(|reads| reads.set(0));

    let (tx2, rx2) = std::sync::mpsc::sync_channel(64);
    let worker2 = std::thread::spawn({
        let run = make_run();
        move || run.run(tx2, Wake::noop())
    });
    let mut second_finished = false;
    let mut second_solved_new = true;
    let mut second_stages = Vec::new();
    let mut skipped_phases = Vec::new();
    while let Ok(update) = rx2.recv_timeout(std::time::Duration::from_secs(30)) {
        if let Some((_, stage, _)) = update.node_progress {
            second_stages.push(stage);
        }
        for phase in update.phases {
            if phase.is_skipped() {
                skipped_phases.push(phase.phase);
            }
        }
        if update.is_finished {
            second_finished = true;
            second_solved_new = update.solved_new_coverage;
        }
    }
    worker2.join().unwrap();
    assert!(second_finished);
    assert!(
        !second_solved_new,
        "all-cached run must not solve new nodes"
    );
    assert!(
        second_stages.is_empty(),
        "all-cached run must not report solve stages: {second_stages:?}"
    );
    assert!(skipped_phases.contains(&CalcPhase::BuildingSurfaces));
    assert!(skipped_phases.contains(&CalcPhase::SamplingTerrain));
    assert!(skipped_phases.contains(&CalcPhase::SolvingCoverage));
    assert_eq!(
        DISK_HITS.load(Ordering::Relaxed),
        disk_hits_before,
        "all-cached run must not decode surface rasters from disk"
    );
    assert_eq!(FINGERPRINT_PAYLOAD_READS.with(|reads| reads.get()), 0);
}
