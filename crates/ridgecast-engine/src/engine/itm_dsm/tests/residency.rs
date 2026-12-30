//! Decoded cache accounting, surface revisions, and context budgets.

use super::*;

#[test]
fn surface_verification_interrupted_directory_walk_preserves_the_accepted_descriptor() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let _residency = TestSurfaceResidencyRestore::isolate();
    let fixture = native_profile_fixture_with_span(0.0005);
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let key = surface_key_for(&fixture.plan.requests[0]);
    let descriptor = INDEX
        .lock()
        .unwrap()
        .entries
        .iter()
        .find(|d| d.key == key)
        .unwrap()
        .clone();
    drop(prepared);
    remove_test_surface(&key);
    let hits = DISK_HITS.load(Ordering::Relaxed);
    let revision = data_revision();
    for i in 0..16 {
        std::fs::write(descriptor.directory.join(format!("extra-{i}")), [1]).unwrap();
    }

    // Let the disk read finish, then stop partway through sizing the directory.
    FINGERPRINT_PAYLOAD_READS.with(|reads| reads.set(0));
    let polls = std::cell::Cell::new(0);
    let result = load_descriptor_if(&descriptor, &|| {
        if FINGERPRINT_PAYLOAD_READS.with(|reads| reads.get()) > 0 {
            polls.set(polls.get() + 1);
        }
        polls.get() < 8
    });
    assert!(result.is_none());
    assert_eq!(polls.get(), 8);
    assert_eq!(DISK_HITS.load(Ordering::Relaxed), hits);
    assert!(SURFACES.lock().unwrap().entries.is_empty());
    let indexed_bytes = || {
        INDEX
            .lock()
            .unwrap()
            .entries
            .iter()
            .find(|d| d.key == key)
            .unwrap()
            .disk_bytes
    };
    assert_eq!(indexed_bytes(), descriptor.disk_bytes);
    assert_eq!(data_revision(), revision);

    let retry = load_descriptor(&descriptor).unwrap();
    assert_eq!(indexed_bytes(), descriptor.disk_bytes + 16);
    assert_eq!(Some(retry.cache_fingerprint()), descriptor.fingerprint);
    assert!(Arc::ptr_eq(&retry, &load_descriptor(&descriptor).unwrap()));
    assert_eq!(DISK_HITS.load(Ordering::Relaxed), hits + 1);
    assert_eq!(data_revision(), revision);
}

#[test]
fn surface_verification_interrupts_catalog_scan_before_removing_markers_or_indexing() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let scratch = tempfile::tempdir().unwrap();
    let _root = cache::TestRootRestore::replace(scratch.path());
    let surface = overlay_of(obstruction_raster(1, 1, 0.5, 0.5, &[4.0]));
    let directory = cache::Store::Surfaces.path().unwrap().join("new-surface");
    let key = "new-surface";
    let marker = cache::UncoveredSurfaceRecord {
        format: cache::UNCOVERED_SURFACE_FORMAT_VERSION,
        surface_key: key.into(),
        bounds: [0.0; 4],
        recorded_unix_secs: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    };
    let keys: Vec<_> = (0..16)
        .map(|i| cache::uncovered_surface_file_key(key, &i.to_string()))
        .collect();
    for file_key in &keys {
        cache::store_uncovered_surface(file_key, &marker);
    }
    let revision = data_revision();
    let previous_root = INDEX.lock().unwrap().root.clone();
    let polls = std::cell::Cell::new(0);
    let result = super::super::surface_cache::index_surface_if(key, &directory, &surface, &|| {
        polls.set(polls.get() + 1);
        polls.get() < 8
    });
    assert!(result.is_none());
    assert_eq!(polls.get(), 8);
    assert_eq!(data_revision(), revision);
    assert_eq!(INDEX.lock().unwrap().root, previous_root);
    assert!(
        keys.iter()
            .all(|k| cache::load_uncovered_surface(k).as_ref() == Some(&marker))
    );

    index_surface(key, &directory, &surface);
    assert!(
        keys.iter()
            .all(|k| cache::load_uncovered_surface(k).is_none())
    );
    assert_ne!(data_revision(), revision);
}

#[test]
fn surface_verification_raster_identity_and_cancellation_during_each_hash_pass() {
    let surface = overlay_of(obstruction_raster(
        512,
        512,
        0.5,
        0.5,
        &vec![4.0; 512 * 512],
    ));
    // Captured from the original uninterrupted implementation for this synthetic grid.
    assert_eq!(
        surface.ordering_digest,
        [
            152, 109, 191, 249, 1, 135, 131, 26, 18, 58, 110, 29, 104, 8, 251, 151, 126, 94, 176,
            73, 254, 48, 132, 73, 201, 124, 7, 149, 244, 120, 49, 89
        ]
    );
    assert_eq!(surface.cache_fingerprint(), 9_897_961_675_385_665_282);
    for fingerprint in [false, true] {
        FINGERPRINT_PAYLOAD_READS.with(|reads| reads.set(0));
        let polls = std::cell::Cell::new(0);
        let stopped = surface.clone().with_ordering_digest_if(&|| {
            if (FINGERPRINT_PAYLOAD_READS.with(|reads| reads.get()) > 0) == fingerprint {
                polls.set(polls.get() + 1);
            }
            polls.get() < 8
        });
        assert!(stopped.is_none());
        assert_eq!(polls.get(), 8);
        assert_eq!(
            FINGERPRINT_PAYLOAD_READS.with(|reads| reads.get()),
            usize::from(fingerprint)
        );
    }
}

#[test]
fn raster_memory_shared_fallback_is_charged_once_but_distinct_content_is_not() {
    let shared = Arc::new(overlay_of(obstruction_raster(1, 1, 0.5, 0.5, &[4.0])));
    let mut first = (*shared).clone();
    first.public_fallback = Some(shared.clone());
    let first = Arc::new(first.with_ordering_digest());
    let mut second = (*shared).clone();
    second.public_fallback = Some(shared.clone());
    let second = Arc::new(second.with_ordering_digest());
    let mut graph = memory::ResidentGraph::default();
    graph.overlay(&first);
    graph.overlay(&second);
    assert_eq!(
        graph.bytes(),
        first.decoded_bytes() + second.decoded_bytes() - shared.decoded_bytes()
    );
    let before = graph.bytes();
    graph.overlay(&shared);
    assert_eq!(graph.bytes(), before);
    let equal_but_distinct = Arc::new((*shared).clone());
    graph.overlay(&equal_but_distinct);
    assert_eq!(graph.bytes() - before, equal_but_distinct.decoded_bytes());
}

#[test]
fn raster_memory_retained_capacity_includes_unused_plane_storage() {
    let mut surface = overlay_of(obstruction_raster(1, 1, 0.5, 0.5, &[4.0]));
    let before = surface.decoded_bytes();
    let capacity = surface.obstruction[0].levels.capacity();
    surface.obstruction[0].levels.reserve_exact(8192);
    let growth = surface.obstruction[0].levels.capacity() - capacity;
    assert_eq!(surface.decoded_bytes() - before, growth as u64);
}

#[test]
fn raster_memory_small_native_product_builds_and_reloads_under_512_mib() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture_with_span(0.0001);
    let prepared = surface_extract::memory::with_available(512 * 1024 * 1024, || {
        fixture.plan.prepare(&fixture.cancel, true)
    })
    .unwrap();
    assert!(
        !prepared.overlays().is_empty(),
        "{:?}",
        prepared.preparation_failures
    );
    assert!(!prepared.resource_limited);
    assert!(prepared.preparation_failures.is_empty());
    let reloaded = surface_extract::memory::with_available(512 * 1024 * 1024, || {
        let request = &fixture.plan.requests[0];
        let directory = cache::Store::Surfaces
            .path()
            .unwrap()
            .join(surface_key_for(request));
        load_surface(&directory)
    });
    assert!(reloaded.is_some());
}

#[test]
fn raster_memory_fingerprint_reuse_does_not_scan_immutable_planes() {
    let original = grid_overlay(9, 9, vec![12.0; 81]);
    let first = original.cache_fingerprint();
    assert_eq!(first, original.compute_fingerprint());
    FINGERPRINT_PAYLOAD_READS.with(|reads| reads.set(0));
    for _ in 0..100 {
        let reused = Arc::clone(&original);
        assert_eq!(reused.cache_fingerprint(), first);
        assert_eq!(reused.obstruction_height_m(0.0, 0.0), Some(12.0));
    }
    assert_eq!(FINGERPRINT_PAYLOAD_READS.with(|reads| reads.get()), 0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let original = Arc::clone(&original);
            scope.spawn(move || {
                FINGERPRINT_PAYLOAD_READS.with(|reads| reads.set(0));
                for _ in 0..100 {
                    assert_eq!(original.cache_fingerprint(), first);
                }
                assert_eq!(FINGERPRINT_PAYLOAD_READS.with(|reads| reads.get()), 0);
            });
        }
    });
    for field in 0..2 {
        let mut changed = (*original).clone();
        if field == 0 {
            changed.obstruction[0].levels[0] += 1;
        } else {
            changed.ground[0].values[0] += 1.0;
        }
        let changed = changed.with_ordering_digest();
        assert_ne!(changed.cache_fingerprint(), first);
        assert_eq!(changed.cache_fingerprint(), changed.compute_fingerprint());
    }
    let mut changed = (*original).clone();
    changed.support[0].cells[0].clear_ground();
    let changed = changed.with_ordering_digest();
    assert_ne!(changed.cache_fingerprint(), first);
    assert_eq!(
        grid_overlay(9, 9, vec![12.0; 81]).cache_fingerprint(),
        first
    );
}

#[test]
fn raster_memory_diagnostic_profile_survives_rf_density_elision() {
    let (overlay, longitude) = transect(vec![20.0; 5]);
    let mut overlay = (*overlay).clone();
    overlay.density = vec![geometry::DensityRaster {
        width: 5,
        height: 1,
        origin_x: 0.0,
        origin_y: 0.0,
        resolution_m: 1.0,
        percent: vec![0, 25, 50, 75, 100],
    }];
    let overlays = [Arc::new(overlay.with_ordering_digest())];
    let profile = compose_clutter_density(&[20.0; 3], (0.0, 0.0), (0.0, longitude), &overlays);
    assert_eq!(profile, [0, 75, 100]);
    for class in [11, 12, 23, 41, 42, 43, 90, 95] {
        let classes = [class; 3];
        let categorical = if class == 11 || class == 12 {
            [0.0; 3]
        } else {
            [20.0; 3]
        };
        let heights = compose_clutter_profile(
            &categorical,
            &classes,
            (0.0, 0.0),
            (0.0, longitude),
            &overlays,
        );
        // The existing 0.6 m quantizer stores 20 m as 19.8 m.
        assert_eq!(
            heights,
            if class == 11 || class == 12 {
                [0.0; 3]
            } else {
                [19.8; 3]
            }
        );
        // Ground- and Surface-referenced terminal heights have already
        // become DEM AGL values at this unchanged RF boundary.
        for (tx, rx) in [(2.0, 2.0), (22.0, 2.0), (2.0, 22.0), (22.0, 22.0)] {
            let loss = |density| {
                foliage_loss_db(
                    &[100.0; 3],
                    &heights,
                    &classes,
                    density,
                    tx,
                    rx,
                    2.0,
                    &crate::engine::landcover::LandCoverConfig::default(),
                )
            };
            assert_eq!(
                loss(CanopyDensity::new(&profile)),
                loss(CanopyDensity::UNMEASURED)
            );
        }
    }
}

#[test]
fn decoded_surface_cache_evicts_least_recently_used_entries() {
    let surface = || Arc::new(overlay_of(obstruction_raster(1, 1, 0.0, 0.0, &[5.0])));
    // Includes capacities and owned metadata alongside all three planes.
    let each = surface().decoded_bytes();
    assert!(each > 13);

    let mut cache = SurfaceMemoryCache::default();
    cache.insert_with_limit("old".to_string(), surface(), each);
    cache.insert_with_limit("new".to_string(), surface(), each);

    assert_eq!(cache.entries.len(), 1);
    assert!(!cache.entries.contains_key("old"));
    assert!(cache.entries.contains_key("new"));
    assert_eq!(cache.bytes, each);
}

#[test]
fn decoded_accounting_keeps_shared_local_payloads_charged_after_wrappers_drop() {
    use crate::engine::local_raster::{
        LocalRaster, LocalRasterSource, LocalRasterStore, LocalSurfacePair, RasterRole,
    };
    let bounds = crate::engine::terrain::RasterBounds {
        west: 0.0,
        south: 0.0,
        east: 1.0,
        north: 1.0,
    };
    let source = LocalRasterSource {
        sha256: "memory-fixture".into(),
        name: "memory-fixture".into(),
        original_path: PathBuf::new(),
        cached_path: PathBuf::new(),
        role: RasterRole::ObstructionHeight,
        bounds,
        width: 256,
        height: 256,
        vertical_units: "metres".into(),
        vertical_datum: "fixture".into(),
        vertical_offset_m: 0.0,
        enabled: true,
    };
    let store = LocalRasterStore::default();
    let tile = Arc::new(crate::engine::terrain::TerrainTile {
        bounds,
        width: 256,
        height: 256,
        storage: crate::engine::terrain::TerrainStorage::Dense(vec![1.0; 256 * 256]),
    });
    store
        .insert(LocalRaster {
            source: source.clone(),
            tile: tile.clone(),
        })
        .unwrap();
    let local = FrozenLocalSurface {
        priority: 0,
        pair: Some(LocalSurfacePair {
            dsm: source.clone(),
            dtm: source.clone(),
            derived: Some(source.clone()),
            enabled: true,
        }),
        height: store.snapshot(&source).unwrap(),
        ground: None,
        leases: Vec::new(),
    };
    let mut overlay = (*grid_overlay(1, 1, vec![5.0])).clone();
    overlay.local_surfaces = vec![local];
    let second = Arc::new(overlay.clone());
    let first = Arc::new(overlay);
    let budget = crate::engine::decoded_memory::Budget::default();
    // The same tile may also be held by a terrain provider cache.
    budget.track(&tile, 256 * 1024);
    memory::track_overlay_in(&first, &budget);
    let one_wrapper = budget.resident_bytes();
    assert!(
        one_wrapper < 256 * 1024 + 16 * 1024,
        "terrain and local-surface caches must count the same tile once"
    );
    memory::track_overlay_in(&second, &budget);
    assert!(
        budget.resident_bytes() < one_wrapper + 16 * 1024,
        "a second wrapper must not charge the 256 KiB raster again"
    );
    drop(first);
    drop(second);
    assert!(
        budget.resident_bytes() >= 256 * 1024,
        "the raster store still owns the decoded payload"
    );
    store.replace(Vec::new()).unwrap();
    assert!(
        budget.resident_bytes() >= 256 * 1024,
        "a pinned tile must remain charged after its raster wrapper drops"
    );
    drop(tile);
    assert_eq!(budget.resident_bytes(), 0);
}

#[test]
fn coverage_context_budget_counts_shared_arcs_once_and_bounds_disjoint_payloads() {
    let a = Arc::new(overlay_of(obstruction_raster(1, 1, 0.0, 0.0, &[5.0])));
    let b = Arc::new(overlay_of(obstruction_raster(1, 1, 1.0, 0.0, &[7.0])));
    let mut budget = SurfaceContextBudget::new(a.decoded_bytes());
    let mut first = admission_context(vec![a.clone()]);
    let first_admission = first.admit(&mut budget);
    let mut second = admission_context(vec![a.clone(), b]);
    let second_admission = second.admit(&mut budget);
    assert_eq!(budget.retained, a.decoded_bytes());
    assert_eq!(first.overlays.len(), 1);
    assert_eq!(second.overlays.len(), 1);
    assert!(Arc::ptr_eq(&first.overlays[0], &second.overlays[0]));
    assert!(second.status((0.0, 0.0), (0.0, 0.0), 1).resource_limited);
    assert!(!first.resource_limited);
    budget.rollback(&second_admission);
    assert_eq!(
        budget.retained,
        a.decoded_bytes(),
        "duplicate handles have no charge to refund"
    );
    budget.rollback(&first_admission);
    assert_eq!(budget.retained, 0);
    assert_eq!(budget.graph.bytes(), 0);
}

#[test]
fn coverage_context_budget_charges_reports_and_discloses_omitted_failures() {
    use crate::engine::lidar::report::{AcquisitionReport, SurfaceBuildReport};
    let error = SurfaceError::new(SurfaceErrorCode::SurfaceIncomplete, "fixture failure");
    let report = PreparationReport {
        acquisitions: vec![AcquisitionReport {
            acquisition_id: "fixture".into(),
            nodes: SurfaceBuildReport::default(),
            failure: Some(error.clone()),
            requested_bounds: [0.0, 1.0, 0.0, 1.0],
        }],
    };
    let mut overlay = overlay_of(obstruction_raster(1, 1, 0.0, 0.0, &[5.0]));
    let raster_only = overlay.decoded_bytes();
    overlay.preparation_report = report.clone();
    assert!(overlay.decoded_bytes() > raster_only);
    let report_bytes = report.decoded_bytes();
    let mut context = admission_context(vec![Arc::new(overlay)]);
    context.preparation_failures.push(PreparationFailure {
        error,
        source: Some(ResultSourceReport {
            origin_lat: 0.0,
            origin_lon: 0.0,
            bearing_rad: 0.0,
            catalog_complete: false,
            catalog_footprint_fraction: None,
            preparation: report,
            omitted_failures: 0,
        }),
    });
    let mut budget = SurfaceContextBudget::new(raster_only.min(report_bytes - 1));
    let _admission = context.admit(&mut budget);
    assert!(
        context.overlays.is_empty(),
        "report bytes must count toward the overlay charge"
    );
    assert_eq!(budget.retained, 0);
    let status = context.status((0.0, 0.0), (0.0, 0.0), 1);
    assert!(status.resource_limited);
    assert_eq!(status.use_kind, SurfaceUse::Categorical);
    assert_eq!(status.preparation_errors.len(), 1);
    assert_eq!(status.source_reports[0].omitted_failures, 1);
    assert!(!status.source_reports[0].catalog_complete);
}

#[test]
fn re_reading_a_known_surface_does_not_invalidate_downstream_caches() {
    // Every coverage run re-indexes the surfaces it reads back from disk.
    // If that moved the revision, the coverage cache -- which is discarded
    // wholesale whenever the revision moves -- was thrown away on every
    // run, and re-selecting the same nodes recalculated all of them.
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let scratch = std::env::temp_dir().join(format!(
        "ridgecast-index-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&scratch).expect("scratch directory");
    crate::engine::lidar::cache::configure(&scratch);

    let surface = overlay_of(obstruction_raster(3, 3, -1.0, 1.0, &[0.0; 9]));
    let key = "a-surface-the-index-has-seen";
    let directory = scratch.join("surfaces").join(key);

    index_surface(key, &directory, &surface);
    let after_first = data_revision();

    // The same surface again, exactly as a cache hit would report it.
    index_surface(key, &directory, &surface);
    assert_eq!(
        data_revision(),
        after_first,
        "re-reading a known surface moved the revision"
    );

    // A surface the index has never seen still must.
    index_surface("a-different-key", &directory, &surface);
    assert_ne!(
        data_revision(),
        after_first,
        "a genuinely new surface left the revision alone"
    );

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn cache_status_is_nonblocking_when_index_locked() {
    let initial_status = super::cache_status();
    let guard = super::INDEX.lock().unwrap();
    // cache_status() must not block or deadlock when INDEX is locked
    let status = super::cache_status();
    assert_eq!(status.indexed_surfaces, initial_status.indexed_surfaces);
    drop(guard);
}

#[test]
fn initialize_cache_index_async_invokes_callback() {
    let (tx, rx) = std::sync::mpsc::channel();
    super::initialize_cache_index_async(move || {
        let _ = tx.send(());
    });
    assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok());
}
