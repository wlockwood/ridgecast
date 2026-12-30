use super::*;

#[test]
fn nlcd_admission_bounds_conus_and_regional_responses() {
    assert_eq!(
        nlcd_reservation_size(NlcdSource::Conus2021, Some(123_456)),
        Some(123_456)
    );
    assert_eq!(
        nlcd_reservation_size(NlcdSource::Conus2021, None),
        Some(256 * 1024 * 1024)
    );
    assert_eq!(
        nlcd_reservation_size(NlcdSource::Alaska2016, None),
        Some(32 * 1024 * 1024)
    );
    assert_eq!(
        nlcd_reservation_size(NlcdSource::Hawaii2001, Some(32 * 1024 * 1024 + 1)),
        None
    );
    assert_eq!(nlcd_reservation_size(NlcdSource::Conus2021, Some(0)), None);
}

#[test]
fn corrupt_crop_cleanup_preserves_a_concurrently_published_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worldcover_n01_e001.tif");
    std::fs::write(&path, b"broken").unwrap();
    let lock = crate::engine::disk_cache::mutation_guard(&path);
    let (tx, rx) = std::sync::mpsc::channel();
    let worker_path = path.clone();
    let worker = std::thread::spawn(move || {
        remove_invalid_automatic_crop(&worker_path, || {
            let result = std::fs::read(&worker_path).ok().as_deref() == Some(b"valid");
            let _ = tx.send(());
            result
        });
    });
    rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap();
    std::fs::write(&path, b"valid").unwrap();
    drop(lock);
    worker.join().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"valid");
}
#[test]
fn polar_boundary_keeps_two_sources_and_original_provenance() {
    let root = tempfile::tempdir().unwrap();
    let manager = LandCoverManager::new(Some(root.path().join("cover")));
    for (id, data, original) in [
        (worldcover_auto::id(82, -75), vec![0, 43], 10),
        (canada_auto::id(82, -75), vec![11, 0], 18),
    ] {
        manager.automatic_tiles.write().unwrap().put(
            id.clone(),
            Arc::new(worldcover_auto::AutomaticTile {
                tile: Arc::new(LandCoverTile {
                    id,
                    min_lat: 82.0,
                    max_lat: 83.0,
                    min_lon: -75.0,
                    max_lon: -74.0,
                    width: 1,
                    height: 2,
                    data,
                }),
                original: vec![
                    original;
                    worldcover_auto::SIZE as usize * worldcover_auto::SIZE as usize
                ],
                source_sha256: "fixture".into(),
                cache_revision: 0,
                file_stamp: None,
            }),
        );
    }
    let low = manager.categorical_sample(82.25, -74.5).unwrap();
    let high = manager.categorical_sample(82.875, -74.5).unwrap();
    assert_eq!(low.provider, LandCoverProvider::EsaWorldCover2021V200);
    assert_eq!(high.provider, LandCoverProvider::CanadaLandCover2020);
    assert_eq!(high.original_class, 18);
    assert_eq!(manager.loaded_snapshot().sample(82.25, -74.5), 43);
    assert_eq!(manager.loaded_snapshot().sample(82.875, -74.5), 11);
    assert_eq!(
        manager.generate_class_profile(82.25, -74.5, 82.875, -74.5, 2, None, 0),
        vec![43, 11]
    );
    assert_eq!(
        manager.generate_class_profile_cached_worker(82.25, -74.5, 82.875, -74.5, 2, None, 0),
        vec![43, 11]
    );
}
#[test]
fn polar_gap_falls_through_all_three_sources_independent_of_lru_order() {
    let root = tempfile::tempdir().unwrap();
    let manager = LandCoverManager::new(Some(root.path().join("cover")));
    // Make all three products overlap the 82-degree boundary cell. The
    // two northern points distinguish missing Canadian data from a valid
    // Canadian pixel, and the southern point belongs to WorldCover.
    for (id, data, original) in [
        (
            worldcover_auto::id(82, -45),
            vec![0, 0, 43, 43, 43, 43, 43, 43],
            10,
        ),
        (canada_auto::id(82, -45), vec![0, 11, 0, 0, 0, 0, 0, 0], 18),
        (modis_auto::id(82, -45), vec![12; 8], 15),
    ] {
        let original_pixels: Vec<u8> = data
            .iter()
            .flat_map(|&class| {
                let value = if class == 0 { 0 } else { original };
                std::iter::repeat_n(
                    value,
                    (worldcover_auto::SIZE as usize * worldcover_auto::SIZE as usize) / 8,
                )
            })
            .collect();
        manager.automatic_tiles.write().unwrap().put(
            id.clone(),
            Arc::new(worldcover_auto::AutomaticTile {
                tile: Arc::new(LandCoverTile {
                    id,
                    min_lat: 82.0,
                    max_lat: 83.0,
                    min_lon: -45.0,
                    max_lon: -44.0,
                    width: 1,
                    height: 8,
                    data,
                }),
                original: original_pixels,
                source_sha256: "fixture".into(),
                cache_revision: 0,
                file_stamp: None,
            }),
        );
    }
    let points = [
        (82.25, 43, LandCoverProvider::EsaWorldCover2021V200),
        (82.8125, 11, LandCoverProvider::CanadaLandCover2020),
        (82.9375, 12, LandCoverProvider::ModisMcd12q12021),
    ];
    for (latitude, class, provider) in points {
        let sample = manager.categorical_sample(latitude, -44.5).unwrap();
        assert_eq!(sample.provider, provider);
        assert_eq!(sample.mapped_class.unwrap() as u8, class);
        assert_eq!(
            manager
                .loaded_tile_for_point(latitude, -44.5)
                .unwrap()
                .get_pixel(latitude, -44.5),
            class
        );
        assert_eq!(manager.loaded_snapshot().sample(latitude, -44.5), class);
    }
    assert_eq!(
        manager
            .generate_class_profile_cached_worker(82.25, -44.5, 82.9375, -44.5, 12, None, 0)
            .last(),
        Some(&12)
    );
    assert_eq!(LandCoverManager::coverage_cell_cost((-45, 82)), 3);
    assert!(manager.coverage_cell_resident((-45, 82)));
    manager
        .automatic_tiles
        .write()
        .unwrap()
        .pop(&modis_auto::id(82, -45));
    assert!(!manager.coverage_cell_resident((-45, 82)));
}

#[test]
fn failed_canadian_source_does_not_block_cached_modis_fallback() {
    let root = tempfile::tempdir().unwrap();
    let manager = LandCoverManager::new(Some(root.path().join("cover")));
    let id = modis_auto::id(83, -45);
    manager.automatic_tiles.write().unwrap().put(
        id.clone(),
        Arc::new(worldcover_auto::AutomaticTile {
            tile: Arc::new(LandCoverTile {
                id,
                min_lat: 83.0,
                max_lat: 84.0,
                min_lon: -45.0,
                max_lon: -44.0,
                width: 1,
                height: 1,
                data: vec![12],
            }),
            original: vec![15; worldcover_auto::SIZE as usize * worldcover_auto::SIZE as usize],
            source_sha256: "fixture".into(),
            cache_revision: 0,
            file_stamp: None,
        }),
    );
    assert!(!manager.coverage_cell_ready((-45, 83)));
    manager
        .failed_tiles
        .write()
        .unwrap()
        .insert(canada_auto::id(83, -45));
    assert!(manager.coverage_cell_ready((-45, 83)));
    assert_eq!(LandCoverManager::coverage_cell_cost((-45, 83)), 2);
    assert!(manager.coverage_cell_resident((-45, 83)));
    assert_eq!(manager.loaded_snapshot().sample(83.5, -44.5), 12);
}
#[test]
fn absent_global_crops_outside_worldcover_never_query_us_wms() {
    let root = tempfile::tempdir().unwrap();
    let manager = super::LandCoverManager::new(Some(root.path().join("cover")));
    for (lat, lon) in [(85., 20.), (-80., 8.), (-90., 130.)] {
        assert!(manager.fetch_tile_for_point(lat, lon).is_none());
    }
    assert_eq!(
        manager
            .download_attempts
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}
