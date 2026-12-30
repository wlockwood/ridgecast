#[test]
fn land_cover_deferrals_expire_and_are_independent_by_tile() {
    use std::time::{Duration, Instant};

    let mut failed = super::FailedLandCoverTiles::new();
    failed.defer("nlcd001".into(), Duration::from_secs(30));
    failed
        .0
        .put("nlcd002".into(), Instant::now() - Duration::from_secs(1));
    assert!(failed.contains("nlcd001"));
    assert!(!failed.contains("nlcd002"));
    failed.remove("nlcd001");
    assert!(!failed.contains("nlcd001"));
}
#[test]
fn cache_tile_names_require_known_sources_and_degree_cells() {
    assert_eq!(
        super::LandCoverManager::parse_tile_id("modis2021_n83_w040"),
        Some((83, -40))
    );
    assert_eq!(
        super::LandCoverManager::parse_tile_id("worldcover_s90_w180"),
        Some((-90, -180))
    );
    for name in [
        "other_n83_w040",
        "nlcd_n90_e000",
        "nlcd_n00_e180",
        "nlcd_n00_w-01",
        "nlcd_s-2147483648_w001",
    ] {
        assert_eq!(super::LandCoverManager::parse_tile_id(name), None, "{name}");
    }
}

use super::*;

#[test]
fn field_noise_cancels_during_active_pixel_walk() {
    use crate::analysis::jobs::CancellationToken;
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let temp = tempfile::tempdir().unwrap();
    let land = LandCoverManager::new(Some(temp.path().into()));
    land.global_tiles
        .write()
        .unwrap()
        .push(Arc::new(LandCoverTile {
            id: "worldcover-registered".into(),
            min_lat: 50.,
            max_lat: 51.,
            min_lon: 10.,
            max_lon: 11.,
            width: 512,
            height: 512,
            data: vec![41; 512 * 512],
        }));
    let cancel = CancellationToken::new();
    let calls = std::cell::Cell::new(0);
    let sample = |stop| {
        land.ambient_noise_area_histogram_cancellable(50.5, 10.5, 0., 10000., &|| {
            calls.set(calls.get() + 1);
            if calls.get() == stop {
                cancel.cancel();
            }
            cancel.is_canceled()
        })
    };
    let full = sample(usize::MAX);
    assert!(calls.get() > 10);
    let halfway = calls.get() / 2;
    calls.set(0);
    let partial = sample(halfway);
    assert!(cancel.is_canceled());
    assert_eq!(calls.get(), halfway);
    assert!(partial.area_by_class_m2[&41] > 0.);
    assert!(partial.area_by_class_m2[&41] < full.area_by_class_m2[&41]);
}

#[test]
fn loaded_snapshot_resolves_nlcd_gaps_and_overlapping_crops_per_pixel() {
    let tile = |id: &str, west, east, values: Vec<u8>| {
        Arc::new(LandCoverTile {
            id: id.into(),
            min_lon: west,
            min_lat: 0.0,
            max_lon: east,
            max_lat: 1.0,
            width: values.len() as u32,
            height: 1,
            data: values,
        })
    };
    let snapshot = LoadedLandCoverSnapshot {
        nlcd: HashMap::from([((0, 0), tile("nlcd", 0.0, 1.0, vec![41, 0, 0, 0]))]),
        global: vec![
            tile("first", 0.0, 1.0, vec![11, 0, 23, 0]),
            tile("second", 0.0, 1.0, vec![52, 52, 52, 52]),
        ],
        automatic: HashMap::new(),
    };
    assert_eq!(snapshot.sample(0.5, 0.125), 41);
    assert_eq!(snapshot.sample(0.5, 0.375), 52);
    assert_eq!(snapshot.sample(0.5, 0.625), 23);
    assert_eq!(snapshot.sample(0.5, 0.875), 52);
    assert_eq!(snapshot.sample(0.5, 1.0), 0);
}

#[test]
fn regional_nlcd_sources_have_distinct_versions_cache_keys_and_raw_codes() {
    let alaska = NlcdSource::for_point(61.5, -149.5).unwrap();
    let hawaii = NlcdSource::for_point(21.5, -157.5).unwrap();
    assert_eq!(alaska, NlcdSource::Alaska2016);
    assert_eq!(hawaii, NlcdSource::Hawaii2001);
    assert_eq!(
        NlcdSource::for_point(52.0, 175.0),
        Some(NlcdSource::Alaska2016)
    );
    assert_eq!(NlcdSource::for_point(48.0, 8.0), None);
    assert!(
        alaska
            .url(61, -150)
            .contains("coverage=mrlc_download:NLCD_2016_Land_Cover_AK")
    );
    assert!(
        hawaii
            .url(21, -158)
            .contains("coverage=mrlc_download:NLCD_2001_Land_Cover_HI")
    );
    assert_eq!(
        LandCoverManager::get_nlcd_tile_id(61.5, -149.5).0,
        "nlcd2016ak_n61_w150"
    );
    assert_eq!(
        LandCoverManager::get_nlcd_tile_id(21.5, -157.5).0,
        "nlcd2001hi_n21_w158"
    );
    let root = tempfile::tempdir().unwrap();
    let manager = LandCoverManager::new(Some(root.path().to_owned()));
    for (lat, lon, source) in [(61.5, -149.5, alaska), (21.5, -157.5, hawaii)] {
        let id = LandCoverManager::get_nlcd_tile_id(lat, lon).0;
        let path = root.path().join(format!("{id}.tif"));
        let mut file = std::fs::File::create(&path).unwrap();
        let mut encoder = tiff::encoder::TiffEncoder::new(&mut file).unwrap();
        let mut image = encoder
            .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
            .unwrap();
        // Make a recognizable but deliberately conflicting rendered palette.
        // WCS indices are original classes, so they must never be remapped.
        let mut colors = vec![0u16; 256 * 3];
        for (index, (rgb, _)) in NLCD_LEGEND_COLORS.iter().take(8).enumerate() {
            for channel in 0..3 {
                colors[channel * 256 + index] = rgb[channel] as u16 * 257;
            }
        }
        image
            .encoder()
            .write_tag(tiff::tags::Tag::ColorMap, &colors[..])
            .unwrap();
        let transform = [
            0.5f64,
            0.0,
            0.0,
            lon.floor(),
            0.0,
            -0.5,
            0.0,
            lat.floor() + 1.0,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
        ];
        image
            .encoder()
            .write_tag(tiff::tags::Tag::ModelTransformationTag, &transform[..])
            .unwrap();
        let keys = [1u16, 1, 0, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326];
        image
            .encoder()
            .write_tag(tiff::tags::Tag::GeoKeyDirectoryTag, &keys[..])
            .unwrap();
        image.write_data(&[11, 32, 41, 95]).unwrap();
        drop(file);
        let mut tile = LandCoverManager::load_tile_from_disk(&path).unwrap();
        assert_eq!(tile.data, vec![11, 32, 41, 95]);
        tile.id = id.clone();
        tile.min_lat = lat.floor();
        tile.max_lat = tile.min_lat + 1.0;
        tile.min_lon = lon.floor();
        tile.max_lon = tile.min_lon + 1.0;
        manager.tiles.write().unwrap().put(id, Arc::new(tile));
        assert_eq!(
            manager.categorical_sample(lat, lon).unwrap().provider,
            source.provider()
        );
        let shore = manager
            .categorical_sample(lat.floor() + 0.75, lon.floor() + 0.75)
            .unwrap();
        assert_eq!(shore.original_class, 32);
        assert_eq!(shore.mapped_class, Some(LandCoverClass::BarrenLand));
        assert_eq!(
            manager
                .loaded_tile_for_point(lat.floor() + 0.75, lon.floor() + 0.75)
                .unwrap()
                .get_pixel(lat.floor() + 0.75, lon.floor() + 0.75),
            31
        );
    }
}

#[test]
fn regional_nlcd_regrids_expanded_wcs_bounds_and_rejects_unknown_georeference() {
    let source: Vec<u8> = (0..16).collect();
    let actual = RasterBounds {
        west: -0.5,
        south: -0.5,
        east: 1.5,
        north: 1.5,
    };
    let target = RasterBounds {
        west: 0.0,
        south: 0.0,
        east: 1.0,
        north: 1.0,
    };
    let result = regrid_regional_nlcd(&source, 4, 4, actual, target).unwrap();
    assert_eq!(
        result,
        vec![5, 5, 6, 6, 5, 5, 6, 6, 9, 9, 10, 10, 9, 9, 10, 10]
    );
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("nlcd2016ak_n61_w150.tif");
    let mut file = std::fs::File::create(&path).unwrap();
    tiff::encoder::TiffEncoder::new(&mut file)
        .unwrap()
        .write_image::<tiff::encoder::colortype::Gray8>(2, 2, &[11, 21, 41, 95])
        .unwrap();
    drop(file);
    assert!(LandCoverManager::load_tile_from_disk(&path).is_none());
}

#[test]
#[ignore = "downloads Alaska and Hawaii NLCD from MRLC"]
fn live_regional_nlcd_downloads_preserve_original_classes() {
    let root = tempfile::tempdir().unwrap();
    let manager = Arc::new(LandCoverManager::new(Some(root.path().to_owned())));
    for (lat, lon, provider) in [
        (61.05, -149.95, LandCoverProvider::Nlcd2016Alaska),
        (21.3, -158.05, LandCoverProvider::Nlcd2001Hawaii),
    ] {
        let worker = manager.clone();
        let (sample, tile) = std::thread::spawn(move || {
            let tile = worker
                .fetch_nlcd_tile_for_point(lat, lon, None)
                .expect("NLCD acquisition");
            let sample = worker
                .categorical_sample(lat, lon)
                .expect("valid NLCD sample");
            (sample, tile)
        })
        .join()
        .unwrap();
        assert_eq!(sample.provider, provider);
        assert!(sample.mapped_class.is_some());
        // Independent MRLC GetFeatureInfo queries at locations close to
        // the tile corners and center; these exercise actual geolocation,
        // not just a successful download or a plausible class histogram.
        let points: &[(f64, f64, u8)] = if provider == LandCoverProvider::Nlcd2016Alaska {
            &[
                (61.95, -149.75, 42),
                (61.95, -149.05, 52),
                (61.05, -149.95, 11),
                (61.05, -149.05, 12),
                (61.5, -149.5, 95),
            ]
        } else {
            &[
                (21.95, -158.95, 0),
                (21.95, -158.05, 0),
                (21.05, -158.95, 0),
                (21.05, -158.05, 0),
                (21.5, -158.5, 0),
                (21.3, -158.05, 11),
            ]
        };
        for &(latitude, longitude, expected) in points {
            assert_eq!(
                tile.get_pixel(latitude, longitude),
                expected,
                "{provider:?} at {latitude}, {longitude}"
            );
        }
    }
}

#[test]
fn link_preparation_visits_short_corner_segments_and_wraps_the_dateline() {
    assert_eq!(
        path_cells((0.2, 0.2), (1.200001, 1.2)),
        vec![(0, 0), (0, 1), (1, 1)]
    );
    assert_eq!(
        path_cells((35.5, 179.8), (35.5, -179.8)),
        vec![(-180, 35), (179, 35)]
    );
    let root = tempfile::tempdir().unwrap();
    let manager = LandCoverManager::new(Some(root.path().to_owned()));
    assert!(!manager.prepare_link_path(
        (35.5, 139.5),
        (35.6, 139.6),
        &Arc::new(AtomicBool::new(true))
    ));
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
}

#[test]
fn coverage_archive_readiness_does_not_wait_for_crop_synchronization() {
    let root = tempfile::tempdir().unwrap();
    let manager = Arc::new(LandCoverManager::new(Some(root.path().to_owned())));
    manager
        .automatic_generation
        .store(u64::MAX, Ordering::Release);
    let guard = manager.automatic_tiles.write().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let ui = manager.clone();
    let thread = std::thread::spawn(move || tx.send(ui.ready_data_revision()).unwrap());
    let pending = rx.recv_timeout(std::time::Duration::from_secs(10));
    drop(guard);
    thread.join().unwrap();
    assert_eq!(pending.unwrap(), None);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while manager.ready_data_revision().is_none() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(manager.decoded_revision(), 0);
}

#[test]
fn cold_link_preparation_restores_automatic_worldcover_without_network() {
    let root = tempfile::tempdir().unwrap();
    let raw = vec![80u8; worldcover_auto::SIZE as usize * worldcover_auto::SIZE as usize];
    let path = root.path().join("worldcover_n35_e139.tif");
    let mut file = std::fs::File::create(&path).unwrap();
    worldcover_auto::write_test_crop(&mut file, &raw);
    drop(file);
    let manager = Arc::new(LandCoverManager::new(Some(root.path().to_owned())));
    let worker = manager.clone();
    let sample = std::thread::spawn(move || {
        assert!(worker.prepare_link_path(
            (35.4, 139.4),
            (35.6, 139.6),
            &Arc::new(AtomicBool::new(false))
        ));
        worker.categorical_sample(35.5, 139.5).unwrap()
    })
    .join()
    .unwrap();
    assert_eq!(sample.original_class, 80);
    assert_eq!(sample.mapped_class, Some(LandCoverClass::OpenWater));
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
}

#[test]
fn automatic_crop_events_invalidate_only_the_changed_path_and_worker_reloads() {
    fn write_crop(path: &std::path::Path, code: u8) {
        let raw = vec![code; worldcover_auto::SIZE as usize * worldcover_auto::SIZE as usize];
        let mut file = std::fs::File::create(path).unwrap();
        worldcover_auto::write_test_crop(&mut file, &raw);
    }
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("worldcover_n35_e139.tif");
    write_crop(&path, 80);
    let manager = Arc::new(LandCoverManager::new(Some(root.path().to_owned())));
    let worker = manager.clone();
    std::thread::spawn(move || assert!(worker.load_automatic(35.5, 139.5).is_some()))
        .join()
        .unwrap();
    assert_eq!(manager.loaded_snapshot().sample(35.5, 139.5), 11);
    let before = manager.data_revision();
    crate::engine::disk_cache::note_file_written(&root.path().join("worldcover_n36_e139.tif"), 1);
    assert_eq!(
        manager.loaded_snapshot().sample(35.5, 139.5),
        11,
        "an unrelated crop must remain resident"
    );
    write_crop(&path, 10);
    crate::engine::disk_cache::note_file_written(&path, std::fs::metadata(&path).unwrap().len());
    assert_eq!(
        manager.loaded_snapshot().sample(35.5, 139.5),
        0,
        "a cache-only map must not use the replaced file's old pixels"
    );
    assert!(manager.data_revision() > before);
    let worker = manager.clone();
    std::thread::spawn(move || assert!(worker.load_automatic(35.5, 139.5).is_some()))
        .join()
        .unwrap();
    assert_eq!(manager.loaded_snapshot().sample(35.5, 139.5), 43);
    std::fs::remove_file(&path).unwrap();
    crate::engine::disk_cache::note_file_removed(&path);
    assert_eq!(manager.loaded_snapshot().sample(35.5, 139.5), 0);
    assert!(manager.categorical_sample(35.5, 139.5).is_none());
}

#[test]
fn worker_detects_external_automatic_crop_replacement_without_cache_event() {
    fn write_crop(path: &std::path::Path, code: u8, stamp: u64) {
        let raw = vec![code; worldcover_auto::SIZE as usize * worldcover_auto::SIZE as usize];
        let mut file = std::fs::File::create(path).unwrap();
        worldcover_auto::write_test_crop(&mut file, &raw);
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(stamp))
            .unwrap();
    }
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("worldcover_n35_e139.tif");
    write_crop(&path, 80, 1_600_000_000);
    let manager = Arc::new(LandCoverManager::new(Some(root.path().to_owned())));
    let worker = manager.clone();
    std::thread::spawn(move || assert!(worker.load_automatic(35.5, 139.5).is_some()))
        .join()
        .unwrap();
    assert_eq!(manager.loaded_snapshot().sample(35.5, 139.5), 11);
    write_crop(&path, 10, 1_600_000_001);
    let worker = manager.clone();
    std::thread::spawn(move || assert!(worker.load_automatic(35.5, 139.5).is_some()))
        .join()
        .unwrap();
    assert_eq!(manager.loaded_snapshot().sample(35.5, 139.5), 43);
}

#[test]
fn site_finder_water_recognizes_cached_automatic_worldcover() {
    let root = tempfile::tempdir().unwrap();
    let manager = Arc::new(LandCoverManager::new(Some(root.path().to_owned())));
    let id = worldcover_auto::id(35, 139);
    manager.automatic_tiles.write().unwrap().put(
        id.clone(),
        Arc::new(worldcover_auto::AutomaticTile {
            tile: Arc::new(LandCoverTile {
                id,
                min_lat: 35.0,
                max_lat: 36.0,
                min_lon: 139.0,
                max_lon: 140.0,
                width: 1,
                height: 1,
                data: vec![11],
            }),
            original: vec![80; worldcover_auto::SIZE as usize * worldcover_auto::SIZE as usize],
            source_sha256: "fixture".into(),
            cache_revision: 0,
            file_stamp: None,
        }),
    );
    let worker = manager.clone();
    let result = std::thread::spawn(move || {
        worker.prepare_site_water(
            &[RasterBounds {
                west: 139.4,
                east: 139.5,
                south: 35.4,
                north: 35.5,
            }],
            &AtomicU64::new(1),
            1,
        )
    })
    .join()
    .unwrap();
    assert_eq!(result, vec![true]);
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
}

#[test]
fn automatic_worldcover_is_below_nlcd_and_retains_original_class() {
    let root = tempfile::tempdir().unwrap();
    let manager = LandCoverManager::new(Some(root.path().to_owned()));
    let nlcd_id = LandCoverManager::get_nlcd_tile_id(35.5, -100.5).0;
    manager.tiles.write().unwrap().put(
        nlcd_id.clone(),
        Arc::new(LandCoverTile {
            id: nlcd_id,
            min_lat: 35.0,
            max_lat: 36.0,
            min_lon: -101.0,
            max_lon: -100.0,
            width: 2,
            height: 1,
            data: vec![41, 0],
        }),
    );
    let id = worldcover_auto::id(35, -101);
    manager.automatic_tiles.write().unwrap().put(
        id.clone(),
        Arc::new(worldcover_auto::AutomaticTile {
            tile: Arc::new(LandCoverTile {
                id,
                min_lat: 35.0,
                max_lat: 36.0,
                min_lon: -101.0,
                max_lon: -100.0,
                width: 1,
                height: 1,
                data: vec![11],
            }),
            original: vec![80; worldcover_auto::SIZE as usize * worldcover_auto::SIZE as usize],
            source_sha256: "fixture".into(),
            cache_revision: 0,
            file_stamp: None,
        }),
    );
    assert_eq!(
        manager.categorical_sample(35.5, -100.75).unwrap().provider,
        LandCoverProvider::Nlcd2021
    );
    let fallback = manager.categorical_sample(35.5, -100.25).unwrap();
    assert_eq!(fallback.provider, LandCoverProvider::EsaWorldCover2021V200);
    assert_eq!(fallback.original_class, 80);
    assert_eq!(fallback.mapped_class, Some(LandCoverClass::OpenWater));
    assert_eq!(manager.loaded_snapshot().sample(35.5, -100.25), 11);
    assert_eq!(
        manager.generate_class_profile(35.5, -100.75, 35.5, -100.25, 2, None, 0),
        vec![41, 11]
    );
}

#[test]
fn cached_worldcover_does_not_skip_an_untried_nlcd_cell() {
    let root = tempfile::tempdir().unwrap();
    let manager = LandCoverManager::new(Some(root.path().to_path_buf()));
    let id = worldcover_auto::id(35, -100);
    manager.automatic_tiles.write().unwrap().put(
        id.clone(),
        Arc::new(worldcover_auto::AutomaticTile {
            tile: Arc::new(LandCoverTile {
                id,
                min_lat: 35.0,
                max_lat: 36.0,
                min_lon: -100.0,
                max_lon: -99.0,
                width: 1,
                height: 1,
                data: vec![11],
            }),
            original: vec![80],
            source_sha256: "fixture".into(),
            cache_revision: 0,
            file_stamp: None,
        }),
    );
    assert!(!manager.coverage_cell_ready((-100, 35)));
    manager
        .failed_tiles
        .write()
        .unwrap()
        .insert("nlcd_n35_w100".into());
    assert!(manager.coverage_cell_ready((-100, 35)));
}

#[test]
fn full_registered_footprint_with_holes_still_needs_automatic_fallback() {
    let root = tempfile::tempdir().unwrap();
    let manager = LandCoverManager::new(Some(root.path().to_owned()));
    manager
        .global_tiles
        .write()
        .unwrap()
        .push(Arc::new(LandCoverTile {
            id: "worldcover-registered".into(),
            min_lon: 10.0,
            max_lon: 11.0,
            min_lat: 50.0,
            max_lat: 51.0,
            width: 2,
            height: 1,
            data: vec![11, 0],
        }));
    assert!(!manager.coverage_cell_ready((10, 50)));
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
}

#[test]
#[ignore = "downloads an ESA WorldCover crop over public HTTP"]
fn live_automatic_worldcover_persists_and_restores_a_crop() {
    let root = tempfile::tempdir().unwrap();
    let manager = Arc::new(LandCoverManager::new(Some(root.path().to_owned())));
    let worker = manager.clone();
    let first = std::thread::spawn(move || {
        assert!(worker.prepare_link_path(
            (35.5, 139.5),
            (35.51, 139.51),
            &Arc::new(AtomicBool::new(false))
        ));
        worker
            .categorical_sample(35.5, 139.5)
            .expect("categorical sample")
    })
    .join()
    .unwrap();
    assert_eq!(first.provider, LandCoverProvider::EsaWorldCover2021V200);
    assert!(first.mapped_class.is_some());
    assert!(root.path().join("worldcover_n35_e139.tif").is_file());
    let restored = Arc::new(LandCoverManager::new(Some(root.path().to_owned())));
    let worker = restored.clone();
    let second = std::thread::spawn(move || {
        worker.load_automatic(35.5, 139.5).expect("disk restore");
        worker
            .categorical_sample(35.5, 139.5)
            .expect("restored sample")
    })
    .join()
    .unwrap();
    assert_eq!(first.original_class, second.original_class);
    assert_eq!(first.mapped_class, second.mapped_class);
    assert_eq!(restored.download_attempts.load(Ordering::Relaxed), 0);
}

#[test]
fn coverage_prefetch_rejects_nonfinite_discs() {
    for disc in [
        (f64::NAN, -122.5, 100.0),
        (47.5, f64::INFINITY, 100.0),
        (47.5, -122.5, f64::INFINITY),
        (91.0, -122.5, 100.0),
        (47.5, -181.0, 100.0),
        (47.5, -122.5, -1.0),
    ] {
        assert!(coverage_prefetch_keys(&[disc], &|| false).is_empty());
    }
}

#[test]
fn coverage_prefetch_cancellation_stops_candidate_enumeration() {
    assert!(coverage_prefetch_keys(&[(47.5, -122.5, 100.0)], &|| true).is_empty());
}

#[test]
fn coverage_prefetch_preserves_normal_discs_and_bounds_extreme_radii() {
    let keys = coverage_prefetch_keys(&[(47.5, -122.5, 100.0); 2], &|| false);
    assert_eq!(keys, [(-123, 47)].into());
    assert!(!coverage_prefetch_keys(&[(0.0, 0.0, 100.0)], &|| false).is_empty());
    let keys = coverage_prefetch_keys(&[(47.5, -122.5, f64::MAX)], &|| false);
    assert_eq!(keys.len(), 360 * 145);
    assert!(
        keys.iter()
            .all(|(lon, lat)| (-180..180).contains(lon) && (-60..85).contains(lat))
    );
}

#[test]
fn coverage_prefetch_checks_cancellation_inside_a_disc() {
    let checks = std::cell::Cell::new(0);
    let keys = coverage_prefetch_keys(&[(47.5, -122.5, 500_000.0)], &|| {
        checks.set(checks.get() + 1);
        checks.get() == 4
    });
    assert!(keys.is_empty());
    assert_eq!(checks.get(), 4);
}

#[test]
fn coverage_prefetch_claim_blocks_queued_duplicates_and_releases_on_worker_exit() {
    let active = Arc::new(AtomicBool::new(false));
    let claim = CoveragePrefetchClaim::try_start(&active).unwrap();
    let (release, held) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        held.recv().unwrap();
        drop(claim);
    });
    assert!(CoveragePrefetchClaim::try_start(&active).is_none());
    release.send(()).unwrap();
    worker.join().unwrap();
    assert!(CoveragePrefetchClaim::try_start(&active).is_some());
}

#[test]
fn worldcover_cache_identity_refuses_an_incomplete_publication() {
    let root = tempfile::tempdir().unwrap();
    let manager = Arc::new(LandCoverManager::new(Some(root.path().to_path_buf())));
    let held_tiles = manager
        .global_tiles
        .write()
        .unwrap_or_else(|e| e.into_inner());
    let worker_manager = manager.clone();
    let worker =
        std::thread::spawn(move || worker_manager.apply_worldcover(PreparedWorldCover::default()));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while manager.global_rasters.revision() == 0 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    let fingerprint = manager.registered_source_fingerprint();
    drop(held_tiles);
    worker.join().unwrap().unwrap();
    assert!(
        fingerprint.is_none(),
        "mapped tiles have not been published yet"
    );
    assert!(manager.registered_source_fingerprint().is_some());
}

#[test]
fn coverage_preparation_keys_cover_disc_edges_and_share_nlcd_cells() {
    let root = tempfile::tempdir().unwrap();
    let manager = LandCoverManager::new(Some(root.path().to_path_buf()));
    let keys = LandCoverManager::coverage_preparation_keys(
        &[(47.0, -122.0, 100.0), (47.0, -122.0, 100.0)],
        &std::sync::atomic::AtomicU64::new(1),
        1,
    );
    assert_eq!(keys.len(), 2);
    assert_eq!(
        keys[0],
        vec![(-123, 46), (-123, 47), (-122, 46), (-122, 47)]
    );
    assert_eq!(keys[0], keys[1]);
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
}

#[test]
fn coverage_preparation_keys_cover_international_and_cancelled_work() {
    let root = tempfile::tempdir().unwrap();
    let manager = LandCoverManager::new(Some(root.path().to_path_buf()));
    let cancel = std::sync::atomic::AtomicU64::new(1);
    let keys = LandCoverManager::coverage_preparation_keys(
        &[(48.0, 8.0, 100_000.0), (71.0, -150.0, 100_000.0)],
        &cancel,
        1,
    );
    assert!(!keys[0].is_empty() && !keys[1].is_empty());
    cancel.store(2, Ordering::Relaxed);
    assert_eq!(
        LandCoverManager::coverage_preparation_keys(&[(47.0, -122.0, 100.0)], &cancel, 1),
        vec![vec![]]
    );
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
}

#[test]
fn circle_pixel_intersection_counts_partial_area() {
    let quarter = circle_rectangle_intersection_area_m2(0.0, 0.0, 2.0, 2.0, 1.0);
    assert!((quarter - std::f64::consts::PI / 4.0).abs() < 1e-9);
    let full = circle_rectangle_intersection_area_m2(-0.25, -0.25, 0.25, 0.25, 1.0);
    assert!((full - 0.25).abs() < 1e-9);
    let none = circle_rectangle_intersection_area_m2(2.0, 2.0, 3.0, 3.0, 1.0);
    assert!(none.abs() < 1e-12);
}

#[test]
fn palette_patch_rejects_truncated_ifd_headers() {
    let classic = [b'I', b'I', 42, 0, 7, 0, 0, 0];
    assert_eq!(
        LandCoverManager::patch_tiff_palette_to_grayscale(classic.to_vec()),
        Err("Invalid IFD offset")
    );

    let mut big = vec![0_u8; 16];
    big[0..2].copy_from_slice(b"II");
    big[2..4].copy_from_slice(&43_u16.to_le_bytes());
    big[8..16].copy_from_slice(&15_u64.to_le_bytes());
    assert_eq!(
        LandCoverManager::patch_tiff_palette_to_grayscale(big),
        Err("Invalid IFD offset")
    );
}

/// Builds a ColorMap tag from a list of RGB entries, matching the TIFF
/// layout (all reds, then greens, then blues, scaled to u16).
fn color_map_tag(entries: &[[u8; 3]]) -> Vec<u16> {
    let mut tag = Vec::with_capacity(entries.len() * 3);
    for channel in 0..3 {
        tag.extend(entries.iter().map(|rgb| (rgb[channel] as u16) * 257));
    }
    tag
}

/// The palette GeoServer actually returns for
/// `mrlc_display:NLCD_2021_Land_Cover_L48`: a white background followed by
/// the legend compacted into indices 1..=21.
fn wms_palette() -> Vec<[u8; 3]> {
    let mut entries = vec![[255, 255, 255]];
    entries.extend(NLCD_LEGEND_COLORS.iter().map(|(rgb, _)| *rgb));
    entries
}

#[test]
fn compacted_wms_palette_indices_resolve_to_nlcd_classes() {
    let lut = LandCoverManager::palette_index_lut(&color_map_tag(&wms_palette()))
        .expect("the MRLC WMS palette should be recognized");

    assert_eq!(lut[0], 0, "the background slot must stay NoData");
    // Index 10 dominates Pacific Northwest tiles and is Evergreen Forest,
    // not the unknown value that previously fell through to NoData.
    assert_eq!(lut[10], 42);
    // Index 11 rendered as Open Water before the remap; it is Mixed Forest.
    assert_eq!(lut[11], 43);
    assert_eq!(lut[1], 11);
    assert_eq!(lut[21], 95);
    assert_eq!(lut[8], 31, "unconsolidated shore is modeled as barren land");
    assert!(
        lut[22..].iter().all(|&class| class == 0),
        "slots past the legend must remain NoData"
    );
}

#[test]
fn native_nlcd_palettes_remap_to_themselves() {
    // A real NLCD product indexes its colormap by class code, so the table
    // must be an identity map over the classes it defines.
    let mut entries = vec![[0u8, 0, 0]; 256];
    for (rgb, class) in NLCD_LEGEND_COLORS {
        entries[*class as usize] = *rgb;
    }

    let lut = LandCoverManager::palette_index_lut(&color_map_tag(&entries))
        .expect("a native NLCD palette should be recognized");

    for (_, class) in NLCD_LEGEND_COLORS {
        assert_eq!(lut[*class as usize], *class);
    }
    assert_eq!(lut[0], 0);
}

/// Writes a tile in the exact on-disk shape a cached MRLC download has:
/// 8-bit grayscale samples (the palette patch already applied) that still
/// carry the compacted WMS ColorMap. `columns` holds one palette index per
/// column, repeated down every row.
fn write_wms_tile(path: &std::path::Path, columns: &[u8]) {
    use tiff::encoder::{TiffEncoder, colortype};

    let width = columns.len() as u32;
    let height = 4u32;
    let mut pixels = Vec::with_capacity((width * height) as usize);
    for _ in 0..height {
        pixels.extend_from_slice(columns);
    }

    let mut file = std::fs::File::create(path).expect("tile file should be creatable");
    let mut encoder = TiffEncoder::new(&mut file).expect("encoder should initialize");
    let mut image = encoder
        .new_image::<colortype::Gray8>(width, height)
        .expect("image should initialize");
    image
        .encoder()
        .write_tag(
            tiff::tags::Tag::ColorMap,
            color_map_tag(&wms_palette()).as_slice(),
        )
        .expect("the colormap should be writable");
    image.write_data(&pixels).expect("pixels should be written");
}

#[test]
fn nlcd_retries_transient_failure_before_worldcover_is_needed() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    let _download_control = crate::engine::download_tracker::TestOfflineScope::new();
    crate::engine::download_tracker::set_offline(false);
    let root = tempfile::tempdir().unwrap();
    let fixture = root.path().join("complete.tif");
    write_wms_tile(&fixture, &[2, 3, 10]);
    let bytes = std::fs::read(fixture).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/nlcd", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        for status in ["503 Service Unavailable", "200 OK"] {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "timed out waiting for {status}");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("NLCD fixture accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let (body, retry_header) = if status == "200 OK" {
                (bytes.as_slice(), "")
            } else {
                (&[][..], "Retry-After: 1\r\n")
            };
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{retry_header}Connection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(body).unwrap();
        }
    });
    let manager = LandCoverManager::new(Some(root.path().into()));
    let tile = manager
        .fetch_nlcd_tile(32.78, -96.80, None, |_, _, _| url)
        .expect("the preferred Dallas tile should recover before fallback");
    server.join().unwrap();
    assert!(!manager.tile_has_gaps(&tile));
    assert!(manager.coverage_cell_ready((-97, 32)));
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 2);
}

#[test]
fn reading_a_legacy_palette_tile_preserves_the_cache_file() {
    use tiff::encoder::{TiffEncoder, colortype::Gray8};
    use tiff::tags::Tag;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("nlcd_n47_w123.tif");
    let mut encoder = TiffEncoder::new(std::fs::File::create(&path).unwrap()).unwrap();
    let mut image = encoder.new_image::<Gray8>(2, 2).unwrap();
    image
        .encoder()
        .write_tag(Tag::PhotometricInterpretation, 3u16)
        .unwrap();
    image
        .encoder()
        .write_tag(Tag::ColorMap, color_map_tag(&wms_palette()).as_slice())
        .unwrap();
    image.write_data(&[10; 4]).unwrap();
    drop(encoder);
    let original = std::fs::read(&path).unwrap();
    assert!(LandCoverManager::patch_tiff_palette_to_grayscale(original.clone()).is_ok());
    assert_eq!(
        LandCoverManager::load_tile_from_disk(&path).unwrap().data,
        [42; 4]
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn coverage_snapshot_pins_fallbacks_for_one_attempt_and_revalidates_the_next() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("worldcover_n35_e139.tif");
    let mut file = std::fs::File::create(&path).unwrap();
    let raw = vec![80; worldcover_auto::SIZE as usize * worldcover_auto::SIZE as usize];
    worldcover_auto::write_test_crop(&mut file, &raw);
    drop(file);
    let manager = LandCoverManager::new(Some(root.path().to_owned()));
    let cancel = AtomicU64::new(1);
    let prepare = || manager.prepare_coverage_snapshot((35.5, 139.5, 10000.0), &cancel, 1);
    let snapshot = prepare().unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(
        snapshot.generate_class_profile((35.5, 139.5), (35.51, 139.51), 3, Some(&cancel), 1),
        [11; 3]
    );
    assert_eq!(prepare().unwrap().sample(35.5, 139.5), 0);
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
    assert!(
        manager
            .prepare_coverage_snapshot((35.5, 139.5, 500000.0), &cancel, 1)
            .is_none()
    );
    cancel.store(2, Ordering::Relaxed);
    assert!(prepare().is_none());
}

#[test]
fn coverage_snapshot_loads_both_sides_of_a_dateline_crossing() {
    let root = tempfile::tempdir().unwrap();
    write_wms_tile(&root.path().join("nlcd_n00_e179.tif"), &[10]);
    write_wms_tile(&root.path().join("nlcd_n00_w180.tif"), &[3]);
    let manager = LandCoverManager::new(Some(root.path().to_owned()));
    let cancel = AtomicU64::new(1);
    let snapshot = manager
        .prepare_coverage_snapshot((0.5, 179.9, 30_000.0), &cancel, 1)
        .unwrap();
    assert_eq!(
        snapshot.generate_class_profile((0.5, 179.9), (0.5, -179.9), 3, Some(&cancel), 1),
        [42, 21, 21]
    );
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
}

#[test]
fn cached_worker_profiles_pin_tiles_across_lru_eviction_without_downloads() {
    let root = tempfile::tempdir().unwrap();
    let manager = LandCoverManager::new(Some(root.path().to_path_buf()));
    for longitude in -123..=-91 {
        let (id, _, _) = LandCoverManager::get_nlcd_tile_id(47.5, longitude as f64 + 0.5);
        write_wms_tile(&root.path().join(format!("{id}.tif")), &[10]);
        manager.load_cached_tile_for_point(47.5, longitude as f64 + 0.5);
    }
    assert!(manager.loaded_tile_for_point(47.5, -122.5).is_none());
    let classes =
        manager.generate_class_profile_cached_worker(47.5, -122.5, 47.5, -90.5, 33, None, 0);
    assert_eq!(classes, vec![42; 33]);
    assert_eq!(
        classes
            .into_iter()
            .map(|class| LandCoverConfig::default().clutter_height(class))
            .collect::<Vec<_>>(),
        vec![25.0; 33]
    );
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
    assert!(
        manager
            .generate_class_profile_cached_worker(
                47.5,
                -122.5,
                47.5,
                -90.5,
                33,
                Some(&std::sync::atomic::AtomicU64::new(2)),
                1,
            )
            .is_empty()
    );
}

#[test]
fn cached_worker_profiles_preserve_overlapping_worldcover_registration_order() {
    let root = tempfile::tempdir().unwrap();
    let manager = LandCoverManager::new(Some(root.path().to_path_buf()));
    for preferred_class in [42, 0] {
        let expected = if preferred_class == 0 {
            11
        } else {
            preferred_class
        };
        *manager
            .global_tiles
            .write()
            .unwrap_or_else(|e| e.into_inner()) = vec![
            Arc::new(LandCoverTile {
                id: "worldcover-preferred".into(),
                min_lat: 0.0,
                max_lat: 1.0,
                min_lon: 20.4,
                max_lon: 20.8,
                width: 1,
                height: 1,
                data: vec![preferred_class],
            }),
            Arc::new(LandCoverTile {
                id: "worldcover-wider".into(),
                min_lat: 0.0,
                max_lat: 1.0,
                min_lon: 20.0,
                max_lon: 21.0,
                width: 1,
                height: 1,
                data: vec![11],
            }),
        ];
        assert_eq!(
            manager.generate_class_profile_cached_worker(0.5, 20.2, 0.5, 20.6, 2, None, 0),
            vec![11, expected],
            "each point must select the first valid source"
        );
        assert_eq!(
            manager.generate_class_profile_cached_worker(0.5, 20.6, 0.5, 20.2, 2, None, 0),
            vec![expected, 11],
            "selection must be independent of path direction"
        );
    }
    write_wms_tile(&root.path().join("nlcd_n00_e020.tif"), &[3]);
    for (start, end) in [(20.2, 20.6), (20.6, 20.2)] {
        assert_eq!(
            manager.generate_class_profile_cached_worker(0.5, start, 0.5, end, 2, None, 0),
            vec![21, 21],
            "cached NLCD retains priority over every WorldCover source"
        );
    }
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
}

#[test]
fn cached_worker_profiles_cross_the_dateline_through_registered_crops() {
    let root = tempfile::tempdir().unwrap();
    let manager = LandCoverManager::new(Some(root.path().to_path_buf()));
    *manager
        .global_tiles
        .write()
        .unwrap_or_else(|e| e.into_inner()) = vec![
        Arc::new(LandCoverTile {
            id: "worldcover-east".into(),
            min_lat: 0.0,
            max_lat: 1.0,
            min_lon: 179.75,
            max_lon: 180.0,
            width: 1,
            height: 1,
            data: vec![42],
        }),
        Arc::new(LandCoverTile {
            id: "worldcover-west".into(),
            min_lat: 0.0,
            max_lat: 1.0,
            min_lon: -180.0,
            max_lon: -179.75,
            width: 1,
            height: 1,
            data: vec![11],
        }),
    ];
    assert_eq!(
        manager.generate_class_profile_cached_worker(0.5, 179.8, 0.5, -179.8, 3, None, 0,),
        vec![42, 11, 11]
    );
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
}

/// End-to-end check of the path every link profile takes: a cached tile is
/// decoded from disk and sampled along a great-circle traverse. This is the
/// only place the palette remap and the profile samplers are exercised
/// together, so it is what confirms link profiles see real land cover.
#[test]
fn link_profiles_sample_real_classes_and_clutter_heights() {
    let cache_dir = std::env::temp_dir().join(format!(
        "ridgecast-landcover-profile-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time must follow Unix epoch")
            .as_nanos()
    ));
    std::fs::create_dir_all(&cache_dir).expect("cache dir should be creatable");

    // Palette indices, not class codes: evergreen forest, open water,
    // developed high intensity, mixed forest.
    write_wms_tile(&cache_dir.join("nlcd_n47_w122.tif"), &[10, 1, 6, 11]);

    let manager = Arc::new(LandCoverManager::new(Some(cache_dir.clone())));
    // The file is already cached, so this decodes from disk without any
    // network access.
    assert!(
        manager.fetch_tile_for_point(47.5, -121.5).is_some(),
        "the cached tile should load"
    );
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);

    // Four samples landing one per column of the tile.
    let (lat, west, east) = (47.5, -121.875, -121.125);
    let classes = manager.generate_class_profile(lat, west, lat, east, 4, None, 0);
    assert_eq!(
        classes,
        vec![42, 11, 24, 43],
        "profiles must report NLCD class codes, not raw palette indices"
    );

    let config = LandCoverConfig::default();
    let clutter = manager.generate_clutter_profile(lat, west, lat, east, 4, &config, None, 0);
    assert_eq!(
        clutter,
        vec![25.0, 0.0, 20.0, 22.0],
        "evergreen forest must contribute its own 25 m of clutter"
    );

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn unrelated_palettes_are_rejected_rather_than_blanked() {
    // A grayscale ramp shares no colors with the legend; remapping it would
    // erase the raster, so the decoder must keep the raw values instead.
    let ramp: Vec<[u8; 3]> = (0..=255u8).map(|v| [v, v, v]).collect();
    assert!(LandCoverManager::palette_index_lut(&color_map_tag(&ramp)).is_none());
    assert!(LandCoverManager::palette_index_lut(&[]).is_none());
}

#[test]
fn unscaled_eight_bit_palettes_are_read_without_shifting() {
    let entries = wms_palette();
    let unscaled: Vec<u16> = (0..3)
        .flat_map(|channel| entries.iter().map(move |rgb| rgb[channel] as u16))
        .collect();

    let lut = LandCoverManager::palette_index_lut(&unscaled)
        .expect("an unscaled 8-bit palette should still be recognized");
    assert_eq!(lut[10], 42);
}

#[test]
fn test_effective_heights() {
    let config = LandCoverConfig::default();
    let base_height = 100.0;

    // OpenWater = 11 -> clutter height = 0.0 -> effective = 100.0
    assert_eq!(base_height + config.clutter_height(11), 100.0);
    // DeciduousForest = 41 -> clutter height = 20.0 -> effective = 120.0
    assert_eq!(base_height + config.clutter_height(41), 120.0);
    // DevelopedHighIntensity = 24 -> clutter height = 20.0 -> effective = 120.0
    assert_eq!(base_height + config.clutter_height(24), 120.0);
    // CultivatedCrops = 82 -> clutter height = 2.0 -> effective = 102.0
    assert_eq!(base_height + config.clutter_height(82), 102.0);
    // NoData = 0 -> clutter height = 0.0 -> effective = 100.0
    assert_eq!(base_height + config.clutter_height(0), 100.0);
}

#[test]
fn test_unknown_grayscale_values_still_add_clutter() {
    let config = LandCoverConfig::default();

    assert!(
        config.clutter_height(128) > 0.0,
        "grayscale value 128 should not be treated as zero clutter"
    );
    assert!(
        config.clutter_attenuation_rate(128) > 0.0,
        "grayscale value 128 should still contribute attenuation"
    );
    assert!(
        config.clutter_height(255) > 0.0,
        "high grayscale value should still add clutter"
    );
}

/// `LandCoverManager` guards in-flight NLCD fetches with its own
/// `in_flight_downloads` set rather than the shared terrain [`Downloader`],
/// so this stays separate from the 3DEP dedup test.
///
/// Not part of the default run: it fetches a real tile from the MRLC WMS,
/// and `download_attempts` is only incremented after
/// `download_tracker::begin_download` hands out a ticket. That ticket comes
/// from the process-wide `DOWNLOAD_CONTROL`, which other tests in this
/// binary pause and take offline, so waiters that are refused a ticket
/// retry the guard from the top and the observed count varies with
/// scheduling. It was asserting `1` and intermittently seeing `2`.
#[test]
#[ignore = "fetches a real MRLC tile; attempt count races the global download control"]
fn test_landcover_deduplication() {
    let cache_dir = std::env::temp_dir().join(format!(
        "test_lc_dedup_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));

    let manager = Arc::new(LandCoverManager::new(Some(cache_dir.clone())));

    let lat = 47.61;
    let lon = -122.33;

    let manager_clone = manager.clone();

    let mut handles = Vec::new();
    for _ in 0..20 {
        let m = manager_clone.clone();
        handles.push(std::thread::spawn(move || {
            m.fetch_tile_for_point(lat, lon);
        }));
    }

    for h in handles {
        let _ = h.join();
    }

    let attempts = manager
        .download_attempts
        .load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        attempts, 1,
        "Expected exactly 1 download attempt for concurrent requests for the same tile"
    );

    let _ = std::fs::remove_dir_all(&cache_dir);
}
