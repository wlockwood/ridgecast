use super::*;
fn fixture_values(path: &std::path::Path, values: &[u8; 4]) {
    use tiff::encoder::{TiffEncoder, colortype::Gray8};
    use tiff::tags::Tag;
    let mut f = std::fs::File::create(path).unwrap();
    let mut e = TiffEncoder::new(&mut f).unwrap();
    let mut im = e.new_image::<Gray8>(2, 2).unwrap();
    im.encoder()
        .write_tag(Tag::ModelPixelScaleTag, &[0.1, 0.1, 0.][..])
        .unwrap();
    im.encoder()
        .write_tag(Tag::ModelTiepointTag, &[0., 0., 0., 20., 2., 0.][..])
        .unwrap();
    im.encoder()
        .write_tag(
            Tag::GeoKeyDirectoryTag,
            &[
                1u16, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326,
            ][..],
        )
        .unwrap();
    im.write_data(values).unwrap();
}
fn fixture(path: &std::path::Path) {
    fixture_values(path, &[80, 10, 254, 70]);
}

#[test]
fn clcplus_and_worldcover_preserve_priority_provenance_and_restore() {
    use crate::engine::local_raster::{RasterRole, import};
    let root = tempfile::tempdir().unwrap();
    let control = crate::export_job::ExportControl::default();
    let mut sources = Vec::new();
    for (name, values, role) in [
        ("clc.tif", [253, 2, 3, 11], RasterRole::ClcplusBackbone2023),
        ("world.tif", [80, 80, 80, 80], RasterRole::EsaWorldCover2021),
    ] {
        let path = root.path().join(name);
        fixture_values(&path, &values);
        sources.push(
            import(&path, root.path(), role, "categorical", "test", &control)
                .unwrap()
                .source,
        );
    }
    let config = LandCoverConfig {
        worldcover_sources: sources.clone(),
        ..Default::default()
    };
    let restored: LandCoverConfig =
        serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
    assert_eq!(restored.worldcover_sources, sources);
    let manager = LandCoverManager::new(Some(root.path().join("cover")));
    manager
        .configure_worldcover(&restored.worldcover_sources, &control)
        .unwrap();
    let sample = manager.categorical_sample(1.95, 20.05).unwrap();
    assert_eq!(sample.provider, LandCoverProvider::EsaWorldCover2021V200);
    assert_eq!(sample.mapped_class, Some(LandCoverClass::OpenWater));
    let sample = manager.categorical_sample(1.95, 20.15).unwrap();
    assert_eq!(sample.provider, LandCoverProvider::ClcplusBackbone2023);
    assert_eq!(sample.original_class, 2);
    assert_eq!(sample.mapped_class, Some(LandCoverClass::EvergreenForest));
    assert_eq!(
        manager.generate_class_profile(1.95, 20.05, 1.95, 20.15, 2, None, 0),
        vec![11, 42]
    );
    for code in 1..=11 {
        assert!(clcplus_crosswalk(code).is_some());
    }
    for code in [0, 12, 253, 254, 255] {
        assert!(clcplus_crosswalk(code).is_none());
    }
    let fingerprint = manager.registered_source_fingerprint().unwrap();
    let mut different_year = restored.worldcover_sources.clone();
    different_year[0].role = RasterRole::ClcplusBackbone2021;
    manager
        .configure_worldcover(&different_year, &control)
        .unwrap();
    assert_ne!(
        fingerprint,
        manager.registered_source_fingerprint().unwrap()
    );
}

#[test]
fn overlapping_worldcover_uses_first_mapped_sample() {
    let root = tempfile::tempdir().unwrap();
    let control = crate::export_job::ExportControl::default();
    let mut sources = Vec::new();
    for (name, values) in [
        ("first.tif", [254, 10, 0, 70]),
        ("second.tif", [80, 80, 80, 80]),
    ] {
        let path = root.path().join(name);
        fixture_values(&path, &values);
        sources.push(
            crate::engine::local_raster::import(
                &path,
                root.path(),
                crate::engine::local_raster::RasterRole::EsaWorldCover2021,
                "categorical",
                "ESA WorldCover 2021 v200",
                &control,
            )
            .unwrap()
            .source,
        );
    }
    let manager = LandCoverManager::new(Some(root.path().join("cover")));
    manager.configure_worldcover(&sources, &control).unwrap();
    let sample = manager.categorical_sample(1.95, 20.05).unwrap();
    assert_eq!(sample.mapped_class, Some(LandCoverClass::OpenWater));
    assert_eq!(
        sample.source_sha256.as_deref(),
        Some(sources[1].sha256.as_str())
    );
    assert_eq!(
        manager
            .categorical_sample(1.95, 20.15)
            .unwrap()
            .mapped_class,
        Some(LandCoverClass::MixedForest)
    );
    assert_eq!(
        manager.generate_class_profile(1.95, 20.05, 1.95, 20.15, 2, None, 0),
        vec![11, 43]
    );
    assert_eq!(
        manager
            .loaded_tile_for_point(1.95, 20.05)
            .unwrap()
            .get_pixel(1.95, 20.05),
        11
    );
}
#[test]
fn bounded_global_sampling_preserves_original_unknowns_boundaries_and_nlcd_priority() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("map.tif");
    fixture(&p);
    let c = crate::export_job::ExportControl::default();
    let raster = crate::engine::local_raster::import(
        &p,
        d.path(),
        crate::engine::local_raster::RasterRole::EsaWorldCover2021,
        "categorical",
        "ESA WorldCover 2021 v200",
        &c,
    )
    .unwrap();
    let manager = LandCoverManager::new(Some(d.path().join("cover")));
    manager
        .configure_worldcover(std::slice::from_ref(&raster.source), &c)
        .unwrap();
    let second_root = tempfile::tempdir().unwrap();
    let replacement = manager
        .prepare_cache_replacement(
            second_root.path().join("cover"),
            std::slice::from_ref(&raster.source),
        )
        .unwrap();
    assert_eq!(
        replacement
            .categorical_sample(1.95, 20.05)
            .unwrap()
            .original_class,
        80
    );
    assert!(Arc::ptr_eq(
        &manager.global_rasters.get(&raster.source).unwrap(),
        &replacement.global_rasters.get(&raster.source).unwrap(),
    ));
    let sample = manager.categorical_sample(1.95, 20.05).unwrap();
    assert_eq!(sample.original_class, 80);
    assert_eq!(sample.mapped_class, Some(LandCoverClass::OpenWater));
    assert_eq!(sample.provider, LandCoverProvider::EsaWorldCover2021V200);
    let unknown = manager.categorical_sample(1.85, 20.05).unwrap();
    assert_eq!(unknown.original_class, 254);
    assert!(unknown.mapped_class.is_none());
    assert!(manager.categorical_sample(1.95, 19.99).is_none());
    assert_eq!(
        manager.generate_class_profile(1.95, 20.05, 1.95, 20.15, 2, None, 0),
        vec![11, 43]
    );
    assert_eq!(
        manager.generate_class_profile_cached_worker(1.95, 20.05, 1.95, 20.15, 2, None, 0),
        vec![11, 43]
    );
    assert_eq!(
        manager.generate_class_profile_cached_worker(1.85, 20.05, 1.85, 20.15, 2, None, 0),
        vec![0, 12],
        "unknown WorldCover classes stay unknown and ice keeps its RF mapping"
    );
    assert_eq!(
        manager.generate_class_profile_cached_worker(1.95, 20.2, 1.95, 20.2, 1, None, 0),
        vec![0],
        "the native WorldCover crop excludes its east pixel edge"
    );
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
    let (id, south, west) = LandCoverManager::get_nlcd_tile_id(1.95, 20.05);
    manager
        .tiles
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .put(
            id.clone(),
            Arc::new(LandCoverTile {
                id,
                width: 1,
                height: 1,
                data: vec![21],
                min_lat: south as f64,
                max_lat: south as f64 + 1.,
                min_lon: west as f64,
                max_lon: west as f64 + 1.,
            }),
        );
    assert_eq!(
        manager.categorical_sample(1.95, 20.05).unwrap().provider,
        LandCoverProvider::Nlcd2021
    );
    assert_eq!(
        manager.generate_class_profile_cached_worker(1.95, 20.05, 1.95, 20.15, 2, None, 0),
        vec![21, 21],
        "NLCD retains priority over the mapped WorldCover crop"
    );
    c.cancel();
    assert!(manager.configure_worldcover(&[], &c).is_err());
}
#[test]
fn all_classes_and_unknowns_keep_explicit_mapping() {
    use LandCoverClass::*;
    let config = LandCoverConfig::default();
    for (code, expected, height, density, material_rate) in [
        (10, MixedForest, 22., 75., 1.),
        (20, ShrubScrub, 3., 20., 0.5),
        (30, GrasslandHerbaceous, 0.5, 0., 0.),
        (40, CultivatedCrops, 2., 15., 0.5),
        (50, DevelopedMediumIntensity, 10., 70., 1.5),
        (60, BarrenLand, 0.5, 0., 0.),
        (70, PerennialIceSnow, 0., 0., 0.),
        (80, OpenWater, 0., 0., 0.),
        (90, EmergentHerbaceousWetlands, 1.5, 10., 0.),
        (95, WoodyWetlands, 15., 65., 1.),
        (100, Moss, 0.5, 0., 0.),
    ] {
        let class = worldcover_crosswalk(code).expect("valid WorldCover code");
        assert_eq!(class, expected, "WorldCover code {code}");
        assert_eq!(config.clutter_height(class as u8), height, "code {code}");
        assert_eq!(config.clutter_density(class as u8), density, "code {code}");
        assert_eq!(
            config.clutter_attenuation_rate(class as u8),
            material_rate * (density / 100.),
            "code {code}"
        );
    }
    for code in [0, 94, 255] {
        assert_eq!(worldcover_crosswalk(code), None);
    }
}

#[test]
fn load_tile_from_disk_rejects_empty_or_non_tiff() {
    let temp = tempfile::tempdir().unwrap();
    let invalid = temp.path().join("invalid.tif");
    std::fs::write(&invalid, b"not a real tiff file").unwrap();
    assert!(LandCoverManager::load_tile_from_disk(&invalid).is_none());
}

#[test]
fn water_coverage_clamps_to_edge_cells_without_importing_interior_land() {
    let tile = LandCoverTile {
        id: "shoreline-edge".into(),
        width: 2,
        height: 2,
        data: vec![11, 41, 41, 41],
        min_lat: 47.0,
        max_lat: 48.0,
        min_lon: -122.0,
        max_lon: -121.0,
    };
    for (lat, lon, expected) in [
        (48.0, -122.0, 1.0),
        (47.75, -122.0, 1.0),
        (48.0, -121.75, 1.0),
        (47.5, -122.0, 0.5),
        (48.0, -121.5, 0.5),
        (47.0, -121.0, 0.0),
    ] {
        assert_eq!(
            tile.water_coverage(lat, lon),
            Some(expected),
            "{lat}, {lon}"
        );
    }
}

#[test]
fn water_coverage_interpolates_smoothly_across_shoreline() {
    let tile = LandCoverTile {
        id: "test".into(),
        width: 2,
        height: 2,
        // row 0: water (11), water (11)
        // row 1: forest (41), forest (41)
        data: vec![11, 11, 41, 41],
        min_lat: 47.0,
        max_lat: 48.0,
        min_lon: -122.0,
        max_lon: -121.0,
    };

    // Center of row 0 (north) should be 1.0 (water)
    let north_sample = tile.water_coverage(47.75, -121.5).unwrap();
    assert!((north_sample - 1.0).abs() < 1e-6);

    // Center of row 1 (south) should be 0.0 (land)
    let south_sample = tile.water_coverage(47.25, -121.5).unwrap();
    assert!(south_sample.abs() < 1e-6);

    // Midpoint should be 0.5
    let mid_sample = tile.water_coverage(47.5, -121.5).unwrap();
    assert!((mid_sample - 0.5).abs() < 1e-6);

    // Outside tile bounds returns None
    assert!(tile.water_coverage(46.0, -121.5).is_none());
}

#[test]
fn site_scan_snapshot_warms_disk_nlcd_and_matches_class_profile() {
    use tiff::encoder::{TiffEncoder, colortype::Gray8};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("nlcd_n43_w079.tif");
    let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
    encoder
        .new_image::<Gray8>(4, 4)
        .unwrap()
        .write_data(&[
            41, 42, 43, 21, //
            41, 22, 23, 24, //
            11, 52, 71, 82, //
            90, 95, 31, 32, //
        ])
        .unwrap();
    drop(encoder);

    let manager = LandCoverManager::new(Some(root.path().to_path_buf()));
    let bounds = RasterBounds {
        west: -78.9,
        south: 43.1,
        east: -78.1,
        north: 43.9,
    };
    let cancel = AtomicU64::new(1);
    assert!(
        manager
            .prepare_site_scan_snapshot(bounds, &cancel, 2)
            .is_none(),
        "superseded scan must return None"
    );
    let snapshot = manager
        .prepare_site_scan_snapshot(bounds, &cancel, 1)
        .expect("disk NLCD tile should warm into snapshot");

    let from_snapshot =
        snapshot.generate_class_profile((43.2, -78.8), (43.8, -78.2), 16, Some(&cancel), 1);
    let from_manager =
        manager.generate_class_profile(43.2, -78.8, 43.8, -78.2, 16, Some(&cancel), 1);
    assert_eq!(from_snapshot.len(), 16);
    assert_eq!(from_snapshot, from_manager);

    assert!(
        snapshot
            .generate_class_profile((43.2, -78.8), (43.8, -78.2), 16, Some(&cancel), 2)
            .is_empty()
    );
}
