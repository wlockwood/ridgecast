use super::*;

fn preparation_manager(root: &Path, dynamic: bool) -> TerrainManager {
    TerrainManager::with_config_prepared(
        Some(root.to_path_buf()),
        TerrainManagerConfig {
            enable_3dep: dynamic,
            enable_legacy_skadi_fallback: false,
            ..Default::default()
        },
    )
}

fn write_preparation_tile(path: &Path, bounds: RasterBounds, pixels: [f32; 4]) {
    use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
    use tiff::tags::Tag;

    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = std::fs::File::create(path).unwrap();
    let mut encoder = TiffEncoder::new(&mut file).unwrap();
    let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
    image
        .encoder()
        .write_tag(
            Tag::ModelPixelScaleTag,
            &[
                bounds.width_degrees() / 2.0,
                bounds.height_degrees() / 2.0,
                0.0,
            ][..],
        )
        .unwrap();
    image
        .encoder()
        .write_tag(
            Tag::ModelTiepointTag,
            &[0.0, 0.0, 0.0, bounds.west, bounds.north, 0.0][..],
        )
        .unwrap();
    image.write_data(&pixels).unwrap();
}

fn write_dynamic_preparation_tile(terrain: &TerrainManager, pixels: [f32; 4]) {
    let config = terrain.config();
    let key = terrain.inner.us3dep.three_dep_key(47.61, -122.33, &config);
    let b = terrain.inner.us3dep.three_dep_bounds_for_key(key, &config);
    write_preparation_tile(
        &terrain.cache_dir().join("3dep").join(format!(
            "3dep_v2_{:.5}_{:.5}_{:.5}_{:.5}.tif",
            b.west, b.south, b.east, b.north
        )),
        b,
        pixels,
    );
}

fn dynamic_preparation_job(terrain: &TerrainManager) -> CoverageTerrainJob {
    let config = terrain.config();
    CoverageTerrainJob::new(
        ElevationSource::Us3dep,
        terrain.inner.us3dep.three_dep_key(47.61, -122.33, &config),
        &config,
    )
}

// Both cold reads below require immediate results. The production scene
// decoder deliberately returns Pending instead of waiting on another worker.
static COLD_SCENE: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn viewshed_uses_cold_terrain_and_loaded_labels_without_requesting_data() {
    let _decoder = COLD_SCENE.lock().unwrap_or_else(|e| e.into_inner());
    use crate::{
        amateur::{HamLicense, HamMarker},
        analysis::viewshed::{Options, Sources},
        engine::landcover::LandCoverManager,
        graph::{models::NodeProfile, routing::MeshNetwork},
    };
    let root = tempfile::tempdir().unwrap();
    let terrain = TerrainManager::with_config_prepared(
        Some(root.path().to_path_buf()),
        TerrainManagerConfig {
            enable_3dep: true,
            enable_3dep_s3_mirror: false,
            enable_gedtm30: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        },
    );
    write_dynamic_preparation_tile(&terrain, [40.; 4]);
    let land = LandCoverManager::new(Some(root.path().join("land")));
    let mut network = MeshNetwork::new();
    let lat = 47.61;
    let lon = -122.329;
    network.add_node(NodeProfile {
        id: 1,
        lat,
        lon,
        name: "Visible".into(),
        ..Default::default()
    });
    let station = HamLicense {
        uls_id: 1,
        callsign: "TEST1".into(),
        lat,
        lon,
        grant_date: None,
        first_seen_date: None,
        expired_date: None,
        status: String::new(),
        operator_class: String::new(),
        entity_name: String::new(),
        street: String::new(),
        city: String::new(),
        state: String::new(),
        zip: String::new(),
        location_quality: String::new(),
    };
    let point = HamMarker {
        lat,
        lon,
        west: lon,
        east: lon,
        north: lat,
        south: lat,
        license_count: 1,
        address_count: 1,
        location_count: 1,
        representative_callsign: station.callsign.clone(),
        representative_operator_class: String::new(),
        single: Some(station),
    };
    let cluster = HamMarker {
        single: None,
        license_count: 2,
        ..point.clone()
    };
    let mut options = Options::at(GeoPoint { lat, lon: -122.33 });
    options.radius_cells = 16;
    options.radius_m = 150.;
    let run = |settings| {
        Sources {
            terrain: &terrain,
            land: &land,
            clutter: &Default::default(),
            propagation: &Default::default(),
            network: &network,
            catalog: &[point.clone(), cluster.clone()],
        }
        .compute(settings, &std::sync::atomic::AtomicBool::new(false))
    };
    let result = run(options).unwrap();
    assert_eq!(result.labels.len(), 2);
    assert!(result.labels.iter().any(|s| s.catalog && s.name == "TEST1"));
    assert!(
        result
            .labels
            .iter()
            .any(|s| !s.catalog && s.name == "Visible")
    );
    options.observer.lon = -122.93;
    assert!(run(options).is_err());
    assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
    assert_eq!(
        land.download_attempts
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}

#[test]
fn scene_sampler_reads_cold_elevation_and_never_acquires_missing_tiles() {
    let _decoder = COLD_SCENE.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempfile::tempdir().unwrap();
    for downloads_offline in [false, true] {
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: true,
                enable_3dep_s3_mirror: false,
                enable_gedtm30: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                three_dep_vertical_offset_m: 13.5,
                downloads_offline,
                ..Default::default()
            },
        );
        write_dynamic_preparation_tile(&terrain, [6.0; 4]);
        let mut sampler = terrain.scene_sampler(30.0);
        assert_eq!(
            sampler.sample(47.61, -122.33),
            SceneElevation::Measured(19.5)
        );
        assert_eq!(sampler.sample(47.61, -122.93), SceneElevation::Unavailable);
        // A wide network may visit more than a batch of missing rasters
        // before reaching a site whose antenna can be placed.
        let mut sites = terrain.scene_sampler(1.0);
        for i in 0..48 {
            sites.sample_site(47.61, -121.0 + f64::from(i) * 0.25);
        }
        assert_eq!(
            sites.sample_site(47.61, -122.33),
            SceneElevation::Measured(19.5)
        );
        assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
    }
}

#[test]
fn link_workers_honor_the_configured_manual_cache_allowance() {
    let root = tempfile::tempdir().unwrap();
    let terrain = TerrainManager::with_config_prepared(
        Some(root.path().to_path_buf()),
        TerrainManagerConfig {
            tile_cache_budget_mb: 30_000,
            tile_cache_auto: Some(false),
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            ..Default::default()
        },
    );
    let worker = terrain.fork_for_link_cache();
    assert_eq!(
        worker.config().tile_cache_budget_mb,
        30_000,
        "link processing must not silently replace the user's cache allowance with 2 GiB"
    );
    assert!(!worker.config().automatic_tile_cache());
}

#[test]
fn coverage_dependencies_keep_cached_tiles_without_warming_the_selection() {
    let root = tempfile::tempdir().unwrap();
    let terrain = preparation_manager(root.path(), true);
    write_dynamic_preparation_tile(&terrain, [120.0; 4]);
    let jobs = terrain.coverage_dependency_jobs(
        &[(47.61, -122.33, 100.0), (47.61, -122.33, 100.0)],
        &AtomicU64::new(1),
        1,
    );
    assert_eq!(jobs[0], vec![dynamic_preparation_job(&terrain)]);
    assert_eq!(jobs[0], jobs[1]);
    assert_eq!(terrain.inner.us3dep.ready_generation(), 0);
    assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
    assert!(
        terrain.coverage_dependency_jobs(&[(47.61, -122.33, 100.0)], &AtomicU64::new(2), 1)[0]
            .is_empty()
    );
}

#[test]
fn coverage_dependencies_revalidate_a_tile_evicted_between_windows() {
    let root = tempfile::tempdir().unwrap();
    let terrain = preparation_manager(root.path(), true);
    write_dynamic_preparation_tile(&terrain, [120.0; 4]);
    let job = dynamic_preparation_job(&terrain);
    assert!(!terrain.coverage_resident_jobs().contains(&job));
    terrain.prepare_coverage_dependency(job);
    assert!(terrain.coverage_resident_jobs().contains(&job));
    let config = terrain.config();
    let bounds = terrain
        .inner
        .us3dep
        .three_dep_bounds_for_key(job.key, &config);
    terrain.inner.us3dep.forget_tile(bounds, &config);
    assert!(!terrain.coverage_resident_jobs().contains(&job));
    crate::engine::download_tracker::with_download_generation(u64::MAX, || {
        terrain.prepare_coverage_dependency(job);
    });
    assert!(terrain.coverage_resident_jobs().contains(&job));
    assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
}

#[test]
fn release_coverage_job_grace_allows_immediate_eviction_of_finished_tiles() {
    let root = tempfile::tempdir().unwrap();
    let terrain = TerrainManager::with_config_prepared(
        Some(root.path().to_path_buf()),
        TerrainManagerConfig {
            enable_3dep: true,
            enable_legacy_skadi_fallback: false,
            tile_cache_auto: Some(false),
            ..Default::default()
        },
    );
    write_dynamic_preparation_tile(&terrain, [120.0; 4]);
    let job = dynamic_preparation_job(&terrain);
    terrain.prepare_coverage_dependency(job);
    assert!(terrain.coverage_resident_jobs().contains(&job));

    // While the tile is inside EVICTION_GRACE_SECS, lowering the budget and
    // trimming keeps it resident.
    terrain.inner.us3dep.set_budget_bytes_for_test(0);
    terrain.inner.us3dep.trim_idle_for_test();
    assert!(terrain.coverage_resident_jobs().contains(&job));

    // Releasing grace after a coverage node finishes lets trim evict it immediately.
    terrain.release_coverage_job_grace(job);
    terrain.inner.us3dep.trim_idle_for_test();
    assert!(!terrain.coverage_resident_jobs().contains(&job));
}

#[test]
fn coverage_preparation_cached_complete_dependencies_need_no_download_worker() {
    let root = tempfile::tempdir().unwrap();
    let terrain = preparation_manager(root.path(), true);
    let mut config = terrain.config();
    config.enable_gedtm30 = true;
    terrain.update_config(config);
    write_dynamic_preparation_tile(&terrain, [120.0; 4]);
    let jobs = terrain.coverage_preparation_jobs(
        &[(47.61, -122.33, 100.0), (47.61, -122.33, 100.0)],
        &AtomicU64::new(1),
        1,
        true,
    );
    assert_eq!(jobs, vec![vec![], vec![]]);
    assert!(terrain.inner.us3dep.ready_generation() > 0);
    assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
    assert_eq!(terrain.inner.us3dep_s3.ready_generation(), 0);
    assert_eq!(terrain.inner.glo30.ready_generation(), 0);
}

#[test]
fn coverage_preparation_cached_blank_primary_and_complete_fallback_are_ready() {
    let root = tempfile::tempdir().unwrap();
    let terrain = preparation_manager(root.path(), true);
    write_dynamic_preparation_tile(&terrain, [f32::NAN; 4]);
    write_preparation_tile(
        &root.path().join("3dep13/USGS_13_n48w123.tif"),
        RasterBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        },
        [80.0; 4],
    );
    assert!(
        terrain.coverage_preparation_jobs(&[(47.61, -122.33, 100.0)], &AtomicU64::new(1), 1, false)
            [0]
        .is_empty()
    );
    assert!(terrain.inner.us3dep_s3.ready_generation() > 0);
    assert_eq!(terrain.inner.glo30.download_attempts(), 0);
}

#[test]
fn coverage_preparation_nominal_cells_ignore_neighbor_raster_overlap() {
    let root = tempfile::tempdir().unwrap();
    let terrain = preparation_manager(root.path(), false);
    write_preparation_tile(
        &root.path().join("3dep13/USGS_13_n48w123.tif"),
        RasterBounds {
            west: -123.0,
            south: 47.0,
            east: -121.5,
            north: 48.0,
        },
        [80.0; 4],
    );
    let jobs =
        terrain.coverage_preparation_jobs(&[(47.5, -122.0, 100.0)], &AtomicU64::new(1), 1, false);
    assert_eq!(jobs[0].len(), 1);
    assert_eq!(jobs[0][0].source, ElevationSource::Us3depS3);
    assert_eq!(jobs[0][0].key, (-122, 47));
}

#[test]
fn coverage_preparation_corrupt_cached_tiles_remain_repairable() {
    let root = tempfile::tempdir().unwrap();
    let terrain = preparation_manager(root.path(), true);
    write_dynamic_preparation_tile(&terrain, [120.0; 4]);
    let dir = root.path().join("3dep");
    let path = std::fs::read_dir(&dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(&path, b"broken TIFF").unwrap();
    let jobs =
        terrain.coverage_preparation_jobs(&[(47.61, -122.33, 100.0)], &AtomicU64::new(1), 1, false);
    assert_eq!(jobs[0].len(), 1);
    assert!(!path.exists());
    assert!(
        terrain
            .inner
            .us3dep
            .tile_statuses(&terrain.config())
            .is_empty()
    );
    assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
}

#[test]
fn coverage_preparation_disc_geometry_matches_spherical_edges_and_wraps() {
    let cancel = AtomicU64::new(1);
    assert_eq!(
        coverage_disc_tile_keys((0.5, 0.5, 55_610.0), 1.0, None, &cancel, 1),
        vec![(-1, 0), (0, -1), (0, 0), (0, 1), (1, 0)]
    );
    assert_eq!(
        coverage_disc_tile_keys((0.5, 179.999, 400.0), 1.0, None, &cancel, 1),
        vec![(-180, 0), (179, 0)]
    );
    assert_eq!(
        coverage_disc_tile_keys((89.8, 170.0, 30_000.0), 1.0, None, &cancel, 1).len(),
        360
    );
}

#[test]
fn coverage_preparation_honors_disabled_sources_and_worker_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let terrain = preparation_manager(root.path(), true);
    write_dynamic_preparation_tile(&terrain, [120.0; 4]);
    crate::engine::download_tracker::with_task_cancellation(Arc::new(AtomicU64::new(0)), || {
        terrain.prepare_coverage_job(dynamic_preparation_job(&terrain));
    });
    assert_eq!(terrain.inner.us3dep.ready_generation(), 0);
    {
        let mut config = terrain.inner.config.write().unwrap();
        let config = Arc::make_mut(&mut config);
        config.enable_3dep = false;
        config.enable_3dep_s3_mirror = false;
        config.enable_glo30 = false;
    }
    terrain.prepare_coverage_job(dynamic_preparation_job(&terrain));
    assert!(
        terrain.coverage_preparation_jobs(&[(47.61, -122.33, 100.0)], &AtomicU64::new(1), 1, false)
            [0]
        .is_empty()
    );
    assert_eq!(terrain.inner.us3dep.ready_generation(), 0);
    assert_eq!(terrain.inner.glo30.download_attempts(), 0);
}

#[test]
fn coverage_preparation_cached_sampling_honors_only_confirmed_ocean_policy() {
    let root = tempfile::tempdir().unwrap();
    let terrain = TerrainManager::with_config_prepared(
        Some(root.path().to_path_buf()),
        TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: true,
            ..Default::default()
        },
    );
    assert_eq!(
        terrain.get_elevation_sample_cached_worker(0.5, 20.5).source,
        ElevationSource::Fallback,
        "a fresh cache miss is not a confirmed ocean tile"
    );
    write_preparation_tile(
        &root
            .path()
            .join("glo30/Copernicus_DSM_COG_10_N00_00_E020_00_DEM.tif"),
        RasterBounds {
            west: 20.0,
            south: 0.0,
            east: 21.0,
            north: 1.0,
        },
        [f32::NAN; 4],
    );
    terrain.prepare_coverage_job(CoverageTerrainJob::new(
        ElevationSource::Glo30,
        (20, 0),
        &terrain.config(),
    ));
    let ocean = terrain.get_elevation_sample_cached_worker(0.5, 20.5);
    assert_eq!(ocean.source, ElevationSource::Glo30);
    assert_eq!(ocean.elevation_m, 0.0);
    Arc::make_mut(&mut terrain.inner.config.write().unwrap())
        .assume_missing_glo30_tiles_are_ocean = false;
    assert_eq!(
        terrain.get_elevation_sample_cached_worker(0.5, 20.5).source,
        ElevationSource::Fallback
    );
    assert_eq!(terrain.inner.glo30.download_attempts(), 0);
}

#[test]
fn coverage_preparation_plans_nominal_cells_and_shared_dependencies() {
    let root = tempfile::tempdir().unwrap();
    let terrain = preparation_manager(root.path(), false);
    let cancel = AtomicU64::new(7);
    let jobs = terrain.coverage_preparation_jobs(
        &[(47.0, -122.0, 100.0), (47.0, -122.0, 100.0)],
        &cancel,
        7,
        false,
    );
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0], jobs[1]);
    assert_eq!(
        jobs[0].len(),
        4,
        "all four touching nominal cells are needed"
    );
    let unique: std::collections::HashSet<_> = jobs.into_iter().flatten().collect();
    assert_eq!(unique.len(), 4, "shared nodes must share dependency keys");
}

#[test]
fn coverage_preparation_has_no_background_prefetch_cap() {
    let root = tempfile::tempdir().unwrap();
    let terrain = preparation_manager(root.path(), true);
    let jobs = terrain.coverage_preparation_jobs(
        &[(47.61, -122.33, 150_000.0)],
        &AtomicU64::new(1),
        1,
        false,
    );
    assert!(
        jobs[0].len() > 512,
        "an explicit solve must prepare its entire disc"
    );
    assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
}

#[test]
fn coverage_preparation_keeps_complete_preferred_tiles_without_loading_fallbacks() {
    let root = tempfile::tempdir().unwrap();
    let terrain = preparation_manager(root.path(), true);
    write_dynamic_preparation_tile(&terrain, [120.0; 4]);
    write_preparation_tile(
        &root.path().join("3dep13/USGS_13_n48w123.tif"),
        RasterBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        },
        [80.0; 4],
    );
    terrain.prepare_coverage_job(dynamic_preparation_job(&terrain));
    assert!(terrain.inner.us3dep.ready_generation() > 0);
    assert_eq!(terrain.inner.us3dep_s3.ready_generation(), 0);
    assert_eq!(terrain.inner.glo30.ready_generation(), 0);
    assert_eq!(terrain.inner.glo30.download_attempts(), 0);
}

#[test]
fn coverage_preparation_fills_blank_primary_pixels_on_download_worker() {
    let root = tempfile::tempdir().unwrap();
    let terrain = preparation_manager(root.path(), true);
    write_dynamic_preparation_tile(&terrain, [f32::NAN; 4]);
    write_preparation_tile(
        &root.path().join("3dep13/USGS_13_n48w123.tif"),
        RasterBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        },
        [80.0; 4],
    );
    terrain.prepare_coverage_job(dynamic_preparation_job(&terrain));
    assert!(terrain.inner.us3dep_s3.ready_generation() > 0);
    assert_eq!(terrain.inner.glo30.ready_generation(), 0);
    assert_eq!(terrain.inner.glo30.download_attempts(), 0);
    assert_eq!(terrain.inner.us3dep.download_attempts(), 0);
    let sample = terrain.get_elevation_sample_cached_worker(47.61, -122.33);
    assert_eq!(sample.source, ElevationSource::Us3depS3);
    assert_eq!(sample.elevation_m, 80.0);
}

#[test]
fn prefetch_loads_fallback_when_the_requested_tile_has_no_data() {
    let root = tempfile::tempdir().unwrap();
    let terrain = preparation_manager(root.path(), true);
    write_dynamic_preparation_tile(&terrain, [f32::NAN; 4]);
    write_preparation_tile(
        &root.path().join("3dep13/USGS_13_n48w123.tif"),
        RasterBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        },
        [80.0; 4],
    );
    let primary = dynamic_preparation_job(&terrain);
    terrain.run_job(
        PrefetchJob::ThreeDep(primary.key),
        &terrain.config_snapshot(),
        crate::engine::download_tracker::cancel_all_generation(),
    );
    assert!(terrain.inner.us3dep_s3.ready_generation() > 0);
    assert_eq!(terrain.inner.glo30.ready_generation(), 0);
    assert_eq!(terrain.inner.glo30.download_attempts(), 0);
    let sample = terrain.get_elevation_sample_cached_worker(47.61, -122.33);
    assert_eq!(sample.source, ElevationSource::Us3depS3);
    assert_eq!(sample.elevation_m, 80.0);
}

#[test]
fn coverage_preparation_local_first_avoids_remote_tiles_and_respects_cancellation() {
    use crate::engine::local_raster::{LocalRaster, LocalRasterSource, RasterRole};

    let root = tempfile::tempdir().unwrap();
    let terrain = preparation_manager(root.path(), true);
    let bounds = RasterBounds {
        west: -123.0,
        south: 47.0,
        east: -122.0,
        north: 48.0,
    };
    let source = LocalRasterSource {
        sha256: "preparation-local-dem".into(),
        name: "survey".into(),
        original_path: root.path().join("survey.tif"),
        cached_path: root.path().join("survey.tif"),
        role: RasterRole::BareEarthDem,
        bounds,
        width: 2,
        height: 2,
        vertical_units: "metres".into(),
        vertical_datum: "survey datum".into(),
        vertical_offset_m: 0.0,
        enabled: true,
    };
    terrain
        .local_source_store()
        .insert(LocalRaster {
            source: source.clone(),
            tile: Arc::new(TerrainTile {
                bounds,
                width: 2,
                height: 2,
                storage: crate::engine::terrain::TerrainStorage::Dense(vec![42.0; 4]),
            }),
        })
        .unwrap();
    Arc::make_mut(&mut terrain.inner.config.write().unwrap())
        .local_dem_sources
        .push(source);
    let other_root = tempfile::tempdir().unwrap();
    let replacement = terrain
        .prepare_cache_replacement(other_root.path().to_path_buf(), terrain.config())
        .unwrap();
    let retained = replacement.get_elevation_sample_cached_worker(47.61, -122.33);
    assert_eq!(retained.source, ElevationSource::LocalDem);
    assert_eq!(retained.elevation_m, 42.0);
    let discs = [(47.61, -122.33, 100.0)];
    assert!(terrain.coverage_preparation_jobs(&discs, &AtomicU64::new(1), 1, false)[0].is_empty());
    Arc::make_mut(&mut terrain.inner.config.write().unwrap()).local_dem_first = false;
    assert!(!terrain.coverage_preparation_jobs(&discs, &AtomicU64::new(1), 1, false)[0].is_empty());
    Arc::make_mut(&mut terrain.inner.config.write().unwrap()).local_dem_first = true;
    // A larger disc crosses the survey boundary. Nominal remote jobs in
    // the surveyed part must still be excluded before disk decoding.
    write_dynamic_preparation_tile(&terrain, [120.0; 4]);
    let partial = terrain.coverage_preparation_jobs(
        &[(47.61, -122.33, 40_000.0)],
        &AtomicU64::new(1),
        1,
        false,
    );
    assert!(!partial[0].is_empty());
    assert_eq!(
        terrain.inner.us3dep.ready_generation(),
        0,
        "remote data inside the survey is unused and must not be decoded"
    );
    assert!(terrain.coverage_preparation_jobs(&discs, &AtomicU64::new(2), 1, false)[0].is_empty());
}

#[test]
fn test_geodesic_destination_matches_haversine() {
    let test_cases = [
        (47.6062, -122.3321), // Seattle
        (0.0, 0.0),           // Equator
        (80.0, 10.0),         // High North
        (-45.0, 170.0),       // South Pacific
    ];
    let distances = [0.0, 100.0, 1_000.0, 50_000.0, 200_000.0];
    let bearings = [
        0.0,
        std::f64::consts::FRAC_PI_4,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
        std::f64::consts::PI * 1.5,
    ];

    for &(lat, lon) in &test_cases {
        for &dist in &distances {
            for &bearing in &bearings {
                let (dlat, dlon) = geodesic_destination(lat, lon, bearing, dist);
                if dist == 0.0 {
                    assert_eq!((dlat, dlon), (lat, lon));
                } else {
                    let measured = haversine_distance_m(lat, lon, dlat, dlon);
                    assert!(
                        (measured - dist).abs() < 1e-3,
                        "Mismatch at ({lat}, {lon}) bearing {bearing} dist {dist}: got {measured}"
                    );
                }
            }
        }
    }
}

#[test]
fn coverage_cache_estimate_flags_and_shrinks_oversized_requests() {
    // The shape that thrashed in practice: a 50 km disc over Seattle spans
    // four 1° bulk cells (~467 MB each) against a 1 GB budget.
    let config = TerrainManagerConfig {
        enable_3dep: false,
        enable_3dep_s3_mirror: true,
        enable_glo30: false,
        enable_legacy_skadi_fallback: false,
        tile_cache_budget_mb: 1024,
        ..Default::default()
    };
    let tm = TerrainManager::with_config_prepared(
        Some(std::env::temp_dir().join("ridgecast-coverage-estimate-test")),
        config,
    );

    let oversized = tm.coverage_cache_estimate(&[(47.61, -122.33, 50_000.0)], false);
    assert!(
        oversized.exceeds_budget(),
        "a 50 km disc spanning four bulk tiles ({:.1} GB) must not fit a {:.1} GB budget",
        oversized.required_gb(),
        oversized.budget_gb()
    );

    let radius = oversized
        .fitted_radius_m
        .expect("some smaller radius fits, so one must be offered");
    assert!(radius < 50_000.0, "the suggestion must actually be smaller");

    let fitted = tm.coverage_cache_estimate(&[(47.61, -122.33, radius)], false);
    assert!(
        !fitted.exceeds_budget(),
        "the suggested {:.1} km radius still needs {:.1} GB",
        radius / 1000.0,
        fitted.required_gb()
    );
    assert!(
        fitted.fitted_radius_m.is_none(),
        "a request that fits should not suggest shrinking"
    );
}

#[test]
fn coverage_cache_estimate_accepts_requests_that_fit() {
    let config = TerrainManagerConfig {
        enable_3dep: false,
        enable_3dep_s3_mirror: true,
        enable_glo30: false,
        enable_legacy_skadi_fallback: false,
        tile_cache_budget_mb: 1024,
        ..Default::default()
    };
    let tm = TerrainManager::with_config_prepared(
        Some(std::env::temp_dir().join("ridgecast-coverage-estimate-test")),
        config,
    );

    // Well inside one 1° cell: a single bulk tile, comfortably under budget.
    let small = tm.coverage_cache_estimate(&[(47.61, -122.33, 5_000.0)], false);
    assert!(!small.exceeds_budget());
}

#[test]
fn site_finder_request_message_names_resolution_and_count() {
    let estimate = TerrainRequestEstimate {
        requirements: vec![TerrainResolutionRequirement {
            resolution_m: 3.0,
            count: 5,
        }],
        capped: false,
    };
    assert_eq!(
        estimate.site_finder_message(),
        "Site Finder will need to request 5 more 3m tiles to complete."
    );
}

#[test]
fn site_finder_estimate_uses_the_configured_preferred_resolution() {
    let cache_dir = std::env::temp_dir().join(format!(
        "test_site_finder_estimate_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let config = TerrainManagerConfig {
        enable_3dep: true,
        three_dep_target_resolution_m: 3.0,
        ..Default::default()
    };
    let terrain = TerrainManager::with_config_prepared(Some(cache_dir.clone()), config);
    let estimate = terrain.estimate_site_finder_terrain(RasterBounds {
        west: -122.10,
        south: 47.35,
        east: -122.00,
        north: 47.42,
    });
    assert!(estimate.total_tiles() > 0);
    assert!(!estimate.capped);
    assert_eq!(estimate.requirements.len(), 1);
    assert_eq!(estimate.requirements[0].resolution_m, 3.0);
    let _ = std::fs::remove_dir_all(cache_dir);
}

#[test]
fn stale_site_finder_estimate_stops_before_enumerating_the_view() {
    let cache_dir = std::env::temp_dir().join(format!(
        "test_site_finder_estimate_cancel_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let terrain = TerrainManager::with_config_prepared(Some(cache_dir.clone()), Default::default());
    let generation = std::sync::atomic::AtomicU64::new(2);
    let estimate = terrain.estimate_site_finder_terrain_cancellable(
        RasterBounds {
            west: -180.0,
            south: -85.0,
            east: 180.0,
            north: 85.0,
        },
        &generation,
        1,
    );
    assert!(estimate.is_none());
    let _ = std::fs::remove_dir_all(cache_dir);
}

#[test]
fn test_default_source_is_10m_mirror_and_config_roundtrips() {
    // 10m S3 mirror is the first-run default; dynamic 3m is opt-in.
    let default = TerrainManagerConfig::default();
    assert!(
        default.enable_3dep_s3_mirror,
        "10m S3 mirror should default on"
    );
    assert!(!default.enable_3dep, "dynamic 3m 3DEP should default off");
    assert!(
        default.enable_glo30,
        "GLO-30 global fallback should default on"
    );

    // The persistence layer round-trips the config through JSON; a user's
    // custom selection must survive save+load unchanged.
    let custom = TerrainManagerConfig {
        enable_3dep: true,
        enable_glo30: false,
        three_dep_target_resolution_m: 1.0,
        ..Default::default()
    };
    let json = serde_json::to_string(&custom).unwrap();
    let restored: TerrainManagerConfig = serde_json::from_str(&json).unwrap();
    assert!(restored.enable_3dep);
    assert!(!restored.enable_glo30);
    assert!(restored.enable_3dep_s3_mirror);
    assert_eq!(restored.three_dep_target_resolution_m, 1.0);
}

#[test]
fn test_area_tile_enumeration_and_cap() {
    // count_area_missing_tiles only enumerates + checks disk; no network.
    let cache_dir = std::env::temp_dir().join(format!(
        "test_area_enum_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    // Enable the dynamic 3DEP grid so a continental area enumerates enough
    // fine tiles to exceed the per-request cap.
    let config = TerrainManagerConfig {
        enable_3dep: true,
        ..Default::default()
    };
    let tm = TerrainManager::with_config_prepared(Some(cache_dir.clone()), config);

    // A small US viewport with a fresh cache: some missing tiles, not capped.
    let small = RasterBounds {
        west: -122.10,
        south: 47.35,
        east: -122.00,
        north: 47.42,
    };
    let (count, capped) = tm.count_area_missing_tiles(small);
    assert!(
        count > 0,
        "expected missing tiles for a fresh small US area"
    );
    assert!(!capped, "a small area must not hit the tile cap");
    let config = tm.config();
    let (jobs, jobs_capped) = tm.enumerate_area_jobs(small, &config);
    assert_eq!(count, jobs.len());
    assert_eq!(capped, jobs_capped);

    // The whole conterminous US must exceed the per-request cap.
    let huge = RasterBounds {
        west: -125.0,
        south: 24.0,
        east: -66.0,
        north: 50.0,
    };
    let (count, capped) = tm.count_area_missing_tiles(huge);
    assert!(capped, "a continental area must be capped");
    assert_eq!(count, MAX_AREA_TILES, "capped count should equal the cap");

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn test_cache_only_never_downloads() {
    // A fresh cache dir + a point that has never been fetched: the
    // cache-only path must return immediately with the fallback elevation
    // and must not create any tile files on disk (i.e. no download).
    let cache_dir = std::env::temp_dir().join(format!(
        "test_cache_only_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let config = TerrainManagerConfig::default();
    let fallback = config.fallback_elevation_m;
    let tm = TerrainManager::with_config_prepared(Some(cache_dir.clone()), config);

    let start = std::time::Instant::now();
    let z = tm.get_elevation_cached_only(40.0, -111.0);
    let elapsed = start.elapsed();

    assert_eq!(
        z, fallback,
        "cache-only miss should read the fallback elevation"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "cache-only query took {:?}; it must not have performed a network download",
        elapsed
    );

    // Give any (erroneously) spawned background download a moment, then
    // confirm nothing landed on disk.
    std::thread::sleep(Duration::from_secs(3));
    for sub in ["3dep", "3dep13", "glo30", "legacy_hgt"] {
        let dir = cache_dir.join(sub);
        let count = std::fs::read_dir(&dir)
            .map(|d| {
                d.flatten()
                    .filter(|e| {
                        let n = e.file_name();
                        let n = n.to_string_lossy();
                        n.ends_with(".tif") || n.ends_with(".hgt")
                    })
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(count, 0, "cache-only query downloaded tiles into {}", sub);
    }

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn test_terrain_data_version_advances_on_load() {
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    // A fresh manager with an empty cache reports version 0; after a
    // blocking sample loads a tile, the version must advance so the UI
    // knows higher-detail data arrived.
    let tm = TerrainManager::with_config_prepared(None, Default::default());
    let before = tm.terrain_data_version();

    // Downtown Seattle uses a real 3DEP tile. ExportImage and mirror tiles
    // are exercised separately. This sample can also load from disk cache.
    let sample = tm.get_elevation_sample_blocking(47.61, -122.33);
    assert!(
        matches!(
            sample.source,
            ElevationSource::Us3dep | ElevationSource::Us3depS3
        ),
        "Expected a 3DEP source for downtown Seattle, got {:?}",
        sample.source
    );

    let after = tm.terrain_data_version();
    assert!(
        after > before,
        "terrain_data_version should advance after a tile loads ({} -> {})",
        before,
        after
    );
}

#[test]
#[ignore = "downloads live 3DEP tiles through the dynamic exportImage path"]
fn test_coverage_prefetch_downloads_missing_tiles() {
    let cache_dir = std::env::temp_dir().join(format!(
        "test_coverage_prefetch_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));

    // Exercise the dynamic exportImage path specifically (small tiles into
    // the "3dep" dir); disable the 10m mirror so the test doesn't pull a
    // ~400 MB bulk tile.
    let config = TerrainManagerConfig {
        enable_3dep: true,
        enable_3dep_s3_mirror: false,
        ..Default::default()
    };
    let tm = TerrainManager::with_config(Some(cache_dir.clone()), config);

    // A tiny disc so the pass downloads only the tile(s) under the point.
    tm.prefetch_coverage_tiles(&[(47.61, -122.33, 100.0)]);

    let tile_dir = cache_dir.join("3dep");
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    loop {
        let cached = std::fs::read_dir(&tile_dir)
            .map(|d| {
                d.flatten()
                    .filter(|e| e.file_name().to_string_lossy().ends_with(".tif"))
                    .count()
            })
            .unwrap_or(0);
        if cached >= 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Prefetch did not download any 3DEP tiles within the deadline"
        );
        std::thread::sleep(Duration::from_millis(500));
    }

    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// A thread that never registered must be free to download and to use
/// Rayon. This is asserted because the failure mode is silent: a headless
/// caller that registered its own thread would see empty terrain and no
/// error, rather than anything that looks like a bug.
#[test]
fn a_thread_that_did_not_register_is_not_treated_as_the_ui_thread() {
    let answer = std::thread::spawn(is_main_thread)
        .join()
        .expect("probe thread should not panic");
    assert!(
        !answer,
        "an unregistered thread must be allowed to block on downloads"
    );
}

#[test]
fn cached_min_elevation_in_bounds_checks_completeness_and_offsets() {
    let root = tempfile::tempdir().unwrap();
    let bounds = RasterBounds {
        south: 39.0,
        north: 40.0,
        west: -106.0,
        east: -104.0,
    };
    let path = root.path().join("plateau.tif");
    let source = crate::engine::local_raster::LocalRasterSource {
        sha256: "1".repeat(64),
        name: "Plateau".into(),
        original_path: path.clone(),
        cached_path: path,
        role: crate::engine::local_raster::RasterRole::BareEarthDem,
        bounds,
        width: 4,
        height: 4,
        vertical_units: "m".into(),
        vertical_datum: "fixture".into(),
        vertical_offset_m: 10.0,
        enabled: true,
    };
    let mut pixels = vec![1600.0_f32; 16];
    pixels[5] = 1525.0;
    let tm = TerrainManager::with_config_prepared(
        Some(root.path().join("terrain")),
        TerrainManagerConfig {
            local_dem_sources: vec![crate::engine::local_raster::LocalRasterSource {
                vertical_offset_m: 25.0,
                ..source.clone()
            }],
            local_dem_first: true,
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        },
    );
    tm.local_source_store()
        .insert(crate::engine::local_raster::LocalRaster {
            source: source.clone(),
            tile: Arc::new(TerrainTile::from_dense(bounds, 4, 4, pixels.clone())),
        })
        .unwrap();
    let query = RasterBounds {
        south: 39.2,
        north: 39.8,
        west: -105.8,
        east: -104.2,
    };
    assert_eq!(
        tm.cached_min_elevation_in_bounds(query),
        Some(1525.0 - 10.0 + 25.0)
    );

    // Any NaN hole inside the query support invalidates the certified floor.
    pixels[5] = f32::NAN;
    tm.local_source_store()
        .insert(crate::engine::local_raster::LocalRaster {
            source,
            tile: Arc::new(TerrainTile::from_dense(bounds, 4, 4, pixels)),
        })
        .unwrap();
    assert_eq!(tm.cached_min_elevation_in_bounds(query), None);
}

#[test]
fn min_elevation_grid_captures_bilinear_halo_across_cell_boundaries() {
    let bounds = RasterBounds {
        south: 0.0,
        north: 1.0,
        west: 0.0,
        east: 1.0,
    };
    // 8x8 source grid reduced to 2x2 coarse cells: cell boundary is at x=4, y=4.
    // Put a low 10 m trench at pixel (4, 1) in the upper half right on the x=4 column;
    // bilinear sampling just left of lon=0.5 (in the left-top coarse cell) touches x=4,
    // while the bottom-left cell (y >= 4 minus 1-px halo = y >= 2) stays 1000 m.
    let mut pixels = vec![1000.0_f32; 64];
    pixels[8 + 4] = 10.0;
    let tile = TerrainTile::from_dense(bounds, 8, 8, pixels);
    let grid = MinElevationGrid::from_dense_tile(&tile, 2).unwrap();
    // Both left-top and right-top coarse cells must see the 10 m halo pixel.
    assert_eq!(grid.min_at(0.75, 0.49), Some(10.0));
    assert_eq!(grid.min_at(0.75, 0.51), Some(10.0));
    assert_eq!(grid.min_at(0.25, 0.25), Some(1000.0));
    assert_eq!(
        grid.min_in_bounds(RasterBounds {
            west: 0.1,
            east: 0.4,
            south: 0.1,
            north: 0.4,
        }),
        Some(1000.0)
    );
    assert_eq!(
        grid.min_in_bounds(RasterBounds {
            west: 0.1,
            east: 0.45,
            south: 0.6,
            north: 0.9,
        }),
        Some(10.0)
    );
}
