//! Cache-only display queries and disk-backed display residency.

use super::*;

#[test]
fn pa08_known_descriptor_restore_and_eviction_advance_only_display_revision() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    struct Restore(Option<SurfaceMemoryCache>);
    impl Drop for Restore {
        fn drop(&mut self) {
            *SURFACES.lock().unwrap() = self.0.take().unwrap();
        }
    }
    let previous = std::mem::replace(
        &mut *SURFACES.lock().unwrap(),
        SurfaceMemoryCache {
            display_revision: Some(&DECODED_DISPLAY_REVISION),
            ..Default::default()
        },
    );
    let _restore = Restore(Some(previous));
    let fixture = native_profile_fixture();
    let initial = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(!initial.overlays().is_empty());
    let key = surface_key_for(&fixture.plan.requests[0]);
    let descriptor = INDEX
        .lock()
        .unwrap()
        .entries
        .iter()
        .find(|e| e.key == key)
        .unwrap()
        .clone();
    let native_revision = data_revision();
    let resident = decoded_display_revision();
    let tiny = Arc::new(overlay_of(obstruction_raster(1, 1, 0., 0., &[2.])));
    let bytes = tiny.decoded_bytes();
    SURFACES
        .lock()
        .unwrap()
        .insert_with_limit("pa08-eviction".into(), tiny.clone(), bytes);
    assert!(!SURFACES.lock().unwrap().entries.contains_key(&key));
    assert!(decoded_display_revision() > resident);
    assert_eq!(data_revision(), native_revision);
    let before_restore = decoded_display_revision();
    let restored = load_descriptor(&descriptor).unwrap();
    assert!(decoded_display_revision() > before_restore);
    assert_eq!(data_revision(), native_revision);
    let warm = decoded_display_revision();
    assert!(Arc::ptr_eq(
        &restored,
        &load_descriptor(&descriptor).unwrap()
    ));
    assert_eq!(decoded_display_revision(), warm);
    SURFACES
        .lock()
        .unwrap()
        .insert(key.clone(), restored.clone());
    assert_eq!(
        decoded_display_revision(),
        warm,
        "same resident handle is not a replacement"
    );
    SURFACES.lock().unwrap().insert(key, tiny);
    assert!(decoded_display_revision() > warm);
    assert_eq!(data_revision(), native_revision);
}

#[test]
fn display_blobs_cover_catalog_links_but_preserve_registered_pair_priority() {
    use crate::engine::local_raster::{
        LocalRaster, LocalRasterSource, LocalRasterStore, LocalSurfacePair, RasterRole,
    };
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let bounds = crate::engine::terrain::RasterBounds {
        west: -0.01,
        south: -0.01,
        east: 0.01,
        north: 0.01,
    };
    let source = LocalRasterSource {
        sha256: "display-priority".into(),
        name: "Display priority fixture".into(),
        original_path: PathBuf::new(),
        cached_path: PathBuf::new(),
        role: RasterRole::ObstructionHeight,
        bounds,
        width: 1,
        height: 1,
        vertical_units: "metres".into(),
        vertical_datum: "fixture".into(),
        vertical_offset_m: 0.0,
        enabled: true,
    };
    let store = LocalRasterStore::default();
    store
        .insert(LocalRaster {
            source: source.clone(),
            tile: Arc::new(crate::engine::terrain::TerrainTile {
                bounds,
                width: 1,
                height: 1,
                storage: crate::engine::terrain::TerrainStorage::Dense(vec![9.0]),
            }),
        })
        .unwrap();
    let mut link = (*grid_overlay(1, 1, vec![6.0])).clone();
    link.request_kind = Some(SurfaceRequestKind::Link);
    link.local_surfaces = vec![FrozenLocalSurface {
        priority: 0,
        pair: None,
        height: store.snapshot(&source).unwrap(),
        ground: store.snapshot(&source),
        leases: Vec::new(),
    }];
    let mut blob = (*grid_overlay(1, 1, vec![30.0])).clone();
    blob.request_kind = Some(SurfaceRequestKind::Blob);
    let _link = TestSurfaceCleanup("display-catalog-link".into());
    let _blob = TestSurfaceCleanup("display-native-blob".into());
    SURFACES
        .lock()
        .unwrap()
        .insert(_blob.0.clone(), Arc::new(blob.with_ordering_digest()));
    for registered in [false, true] {
        link.local_surfaces[0].pair = registered.then(|| LocalSurfacePair {
            dsm: source.clone(),
            dtm: source.clone(),
            derived: Some(source.clone()),
            enabled: true,
        });
        SURFACES.lock().unwrap().insert(
            _link.0.clone(),
            Arc::new(link.clone().with_ordering_digest()),
        );
        let overlays = cached_display_overlays_for_bounds_with_settings(
            GeoBounds::default(),
            &Default::default(),
        );
        assert_eq!(
            overlays
                .iter()
                .find_map(|surface| surface.dsm_elevation_m(0.0, 0.0)),
            Some(if registered { 18.0 } else { 30.0 }),
            "only an explicitly registered pair may take priority over a blob"
        );
    }
}

#[test]
fn disk_blobs_take_budget_before_resident_link_corridors() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _residency = TestSurfaceResidencyRestore::isolate();
    let fixture = native_profile_fixture();
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let native = prepared.overlays()[0].clone();
    let bounds = native.bounds();
    let key = surface_key_for(&fixture.plan.requests[0]);
    let directory = INDEX
        .lock()
        .unwrap()
        .entries
        .iter()
        .find(|entry| entry.key == key)
        .unwrap()
        .directory
        .clone();
    let mut manifest: SurfaceManifest =
        serde_json::from_slice(&std::fs::read(directory.join("surface.json")).unwrap()).unwrap();
    manifest.request_kind = Some(SurfaceRequestKind::Blob);
    write_surface_manifest(&directory, &manifest).unwrap();
    let limit = 256 * 1024 * 1024;
    let mut link = (*native).clone();
    link.obstruction[0]
        .levels
        .fill(geometry::quantize_obstruction(99.0));
    link.obstruction[0].levels.reserve_exact(limit as usize);
    drop(native);
    drop(prepared);
    remove_test_surface(&key);
    let _link = TestSurfaceCleanup("display-resident-large-link".into());
    SURFACES
        .lock()
        .unwrap()
        .insert(_link.0.clone(), Arc::new(link.with_ordering_digest()));
    *INDEX.lock().unwrap() = SurfaceIndex::default();
    let overlays = surface_extract::memory::with_available(limit, || {
        load_cached_display_overlays_for_bounds_with_settings(bounds, &fixture.settings, || true)
    })
    .unwrap();
    assert!(
        overlays
            .iter()
            .map(|surface| surface.decoded_bytes())
            .sum::<u64>()
            <= limit
    );
    assert_eq!(
        overlays
            .iter()
            .find_map(|surface| surface.dsm_elevation_m(fixture.source.lat, fixture.source.lon)),
        Some(106.0),
        "resident link must not exclude a disk-only blob from the display budget"
    );
}

#[test]
fn cancelled_display_waiter_does_not_start_a_disk_decode() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let key = surface_key_for(&fixture.plan.requests[0]);
    let descriptor = INDEX
        .lock()
        .unwrap()
        .entries
        .iter()
        .find(|entry| entry.key == key)
        .unwrap()
        .clone();
    drop(prepared);
    remove_test_surface(&key);
    let hits = DISK_HITS.load(Ordering::Relaxed);
    let cancelled = AtomicBool::new(false);
    let decode_guard = DECODE_LOCK.lock().unwrap();
    std::thread::scope(|scope| {
        let (ready, waiting) = std::sync::mpsc::sync_channel(1);
        let cancellation = &cancelled;
        let descriptor = &descriptor;
        let worker = scope.spawn(move || {
            load_descriptor_if(descriptor, &|| {
                let _ = ready.try_send(());
                !cancellation.load(Ordering::Relaxed)
            })
        });
        let signalled = waiting.recv_timeout(std::time::Duration::from_secs(5));
        cancelled.store(true, Ordering::Relaxed);
        drop(decode_guard);
        signalled.unwrap();
        assert!(worker.join().unwrap().is_none());
    });
    assert_eq!(DISK_HITS.load(Ordering::Relaxed), hits);
}

#[test]
fn duplicate_resident_descriptors_leave_room_for_link_gap_fallback() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _residency = TestSurfaceResidencyRestore::isolate();
    let fixture = native_profile_fixture();
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let native = prepared.overlays()[0].clone();
    let bounds = native.bounds();
    let mut cleanup = Vec::new();
    for index in 0..MAX_CONTEXT_OVERLAYS / 2 {
        let mut blob = (*grid_overlay(1, 1, vec![geometry::NODATA])).clone();
        blob.request_kind = Some(SurfaceRequestKind::Blob);
        blob.frame = native.frame;
        blob.bounds = bounds;
        let blob = Arc::new(blob.with_ordering_digest());
        let key = format!("display-empty-blob-{index}");
        index_surface(&key, &fixture._scratch.path().join(&key), &blob);
        SURFACES.lock().unwrap().insert(key.clone(), blob);
        cleanup.push(TestSurfaceCleanup(key));
    }
    let overlays =
        load_cached_display_overlays_for_bounds_with_settings(bounds, &fixture.settings, || true)
            .unwrap();
    assert_eq!(
        overlays
            .iter()
            .find_map(|surface| surface.dsm_elevation_m(fixture.source.lat, fixture.source.lon)),
        Some(106.0),
        "duplicate resident descriptors must not crowd out link gap data"
    );
}

#[test]
fn hover_ordering_does_not_read_raster_payloads() {
    // Neighboring fixtures swap the entire cache between insert and lookup.
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _residency = TestSurfaceResidencyRestore::isolate();
    let a = grid_overlay(11, 11, vec![6.0; 121]);
    let b = grid_overlay(11, 11, vec![12.0; 121]);
    {
        let mut cache = SURFACES.lock().unwrap();
        cache.insert("hover-order-a".into(), a);
        cache.insert("hover-order-b".into(), b);
    }
    ORDERING_PAYLOAD_READS.with(|reads| reads.set(0));
    let first = cached_surface_at(0.0, 0.0).unwrap();
    let second = cached_surface_at(0.0, 0.0).unwrap();
    assert_eq!(first.obstruction_height_m, second.obstruction_height_m);
    let reads = ORDERING_PAYLOAD_READS.with(|reads| reads.get());
    assert_eq!(
        reads, 0,
        "hover walked raster payloads to break an ordering tie"
    );
}
