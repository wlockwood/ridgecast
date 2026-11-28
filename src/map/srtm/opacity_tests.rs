use super::*;
use crate::engine::{
    local_raster::RasterRole,
    terrain::{RasterBounds, TerrainManagerConfig},
};
use crate::map::opacity_test_support::{compare, count, id, opacities, raster, wait_tile};
fn fixture(dir: &std::path::Path, id: TileId) -> Arc<TerrainManager> {
    let (west, north) = SrtmTiles::tile_to_lonlat(id.x, id.y, id.zoom);
    let (east, south) = SrtmTiles::tile_to_lonlat(id.x + 1, id.y + 1, id.zoom);
    let raster = raster(
        "terrain",
        RasterRole::BareEarthDem,
        RasterBounds {
            west,
            east,
            north,
            south,
        },
        (0..16)
            .map(|i| {
                if i == 5 {
                    f32::NAN
                } else {
                    -90. + i as f32 * 173.
                }
            })
            .collect(),
    );
    let manager = Arc::new(TerrainManager::with_config_prepared(
        Some(dir.to_path_buf()),
        TerrainManagerConfig {
            local_dem_sources: vec![raster.source.clone()],
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            ..Default::default()
        },
    ));
    manager.local_source_store().insert(raster).unwrap();
    manager
}
fn modes() -> [SrtmDrawMode; 6] {
    [
        SrtmDrawMode::GrayScaledSlope,
        SrtmDrawMode::ColoredSlopeAbsolute,
        SrtmDrawMode::ColoredSlopeRelative,
        SrtmDrawMode::XRay,
        SrtmDrawMode::XRayInverted,
        SrtmDrawMode::Rainbow,
    ]
}

#[test]
fn arriving_terrain_keeps_stationary_tiles_visible_and_workers_running() {
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let ready = id(37.24, -116.61, 10);
    let pending = TileId {
        x: ready.x + 1,
        ..ready
    };
    let terrain = fixture(dir.path(), ready);
    let mut tiles = SrtmTiles::new(terrain.clone(), Context::default());
    let visible = HashSet::from([ready, pending]);
    tiles.set_visible_tiles(visible.clone());
    wait_tile(&mut tiles, ready);
    let old = tiles.tiles.test_pixels(ready).unwrap();

    let (started, token) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    tiles.tiles.at(pending, 255, move |cancel, _| {
        started.send(cancel).unwrap();
        resume.recv_timeout(Duration::from_secs(10)).unwrap();
        Some(egui::ColorImage::filled([256, 256], egui::Color32::WHITE))
    });
    let cancel = token.recv_timeout(Duration::from_secs(10)).unwrap();
    for elevation in [200., 300., 400.] {
        terrain
            .local_source_store()
            .insert(raster(
                "terrain",
                RasterRole::BareEarthDem,
                terrain.config().local_dem_sources[0].bounds,
                vec![elevation; 16],
            ))
            .unwrap();
        tiles.set_visible_tiles(visible.clone());
    }
    let cancelled = cancel.load(Ordering::Relaxed);
    release.send(()).unwrap();
    assert_eq!(
        cancelled, 0,
        "source arrivals must not restart admitted workers"
    );
    assert!(
        tiles.get_tile(&ready).is_some(),
        "ready tiles must not blink out"
    );
    assert_eq!(tiles.tiles.test_pixels(ready).unwrap(), old);

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        tiles.set_visible_tiles(visible.clone());
        tiles.at(ready);
        tiles.at(pending);
        if tiles
            .tiles
            .test_pixels(ready)
            .is_some_and(|pixels| pixels != old)
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "new terrain was not rendered"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let fresh = tiles.tiles.test_pixels(ready).unwrap();
    for _ in 0..10 {
        tiles.set_visible_tiles(visible.clone());
        assert!(tiles.at(ready).is_some());
        assert!(
            Arc::ptr_eq(&fresh, &tiles.tiles.test_pixels(ready).unwrap()),
            "an unchanged view must reuse the finished tile"
        );
    }
}

#[test]
fn cached_tile_sampler_pins_rasters_and_preserves_offsets_and_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let tile = id(38.71, -114.61, 12);
    let terrain = fixture(dir.path(), tile);
    let mut source = terrain.config().local_dem_sources[0].clone();
    let dem = raster(
        "terrain",
        RasterRole::BareEarthDem,
        source.bounds,
        vec![20.; 16],
    );
    terrain.local_source_store().insert(dem.clone()).unwrap();
    source.vertical_offset_m = 7.;
    let mut config = terrain.config();
    config.local_dem_sources = vec![source.clone()];
    config.local_dem_first = false;
    config.fallback_elevation_m = 123.;
    terrain.update_config(config.clone());
    let lat = (source.bounds.north + source.bounds.south) / 2.;
    let lon = (source.bounds.east + source.bounds.west) / 2.;
    let frozen = terrain.cached_sampler();
    assert_eq!(frozen.elevation(lat, lon), 27.);
    assert_eq!(frozen.elevation(lat, lon + 20.), 123.);
    let mut replacement = dem;
    replacement.tile = Arc::new(crate::engine::terrain::TerrainTile {
        bounds: source.bounds,
        width: 4,
        height: 4,
        storage: crate::engine::terrain::TerrainStorage::Dense(vec![40.; 16]),
    });
    terrain.local_source_store().insert(replacement).unwrap();
    config.local_dem_sources[0].vertical_offset_m = 9.;
    config.fallback_elevation_m = 456.;
    terrain.update_config(config);
    assert_eq!(frozen.elevation(lat, lon), 27.);
    assert_eq!(terrain.cached_sampler().elevation(lat, lon), 49.);
    assert_eq!(terrain.cached_sampler().elevation(lat, lon + 20.), 456.);
    terrain.local_source_store().retain(&[]);
    assert_eq!(terrain.cached_sampler().elevation(lat, lon), 456.);

    let mut dem = raster(
        "terrain",
        RasterRole::BareEarthDem,
        source.bounds,
        vec![20.; 16],
    );
    dem.source.vertical_offset_m = 0.1;
    terrain.local_source_store().insert(dem.clone()).unwrap();
    let mut config = terrain.config();
    config.local_dem_sources = vec![dem.source];
    config.local_dem_sources[0].vertical_offset_m = 0.2;
    terrain.update_config(config);
    assert_eq!(terrain.get_elevation_cached_only(lat, lon), 20.2);
    assert_eq!(terrain.cached_sampler().elevation(lat, lon), 20.2);
}

/// Real sampling, water masking, shading and recoloring, with synthetic decoded rasters.
/// Excludes downloads, disk decoding, the frame scheduler and GPU uploads.
#[test]
#[ignore = "manual map render throughput benchmark"]
fn map_render_worker_benchmark() {
    use rayon::prelude::*;
    use std::time::Instant;
    let dir = tempfile::tempdir().unwrap();
    let center = id(47.37, -122.03, 15);
    let terrain = fixture(dir.path(), center);
    let lc = crate::map::opacity_test_support::land_cover(&dir.path().join("lc"), 47, -123, 4);
    let ids: Vec<_> = (0..6)
        .flat_map(|x| {
            (0..6).map(move |y| TileId {
                x: center.x + x,
                y: center.y + y,
                zoom: center.zoom,
            })
        })
        .collect();
    // Cover the complete viewport with a smoothly varying decoded DEM.
    let (west, north) = SrtmTiles::tile_to_lonlat(center.x, center.y, center.zoom);
    let (east, south) = SrtmTiles::tile_to_lonlat(center.x + 6, center.y + 6, center.zoom);
    let dem = raster(
        "terrain",
        RasterRole::BareEarthDem,
        RasterBounds {
            west,
            east,
            north,
            south,
        },
        (0..16).map(|i| 50. + i as f32 * 17.).collect(),
    );
    terrain.local_source_store().insert(dem.clone()).unwrap();
    let mut config = terrain.config();
    config.local_dem_sources = vec![dem.source];
    terrain.update_config(config);
    let render = |tile| {
        let zero = Arc::new(AtomicUsize::new(0));
        let image = SrtmTiles::render_tile(
            tile,
            SrtmRenderOptions::default(),
            TerrainRenderData {
                terrain: terrain.clone(),
                land_cover: Some(lc.clone()),
                water: None,
            },
            zero.clone(),
            0,
        )
        .unwrap();
        let (_, bytes) = crate::map::opacity_tiles::recolor(&image, 128, &zero, &zero, 0).unwrap();
        bytes.iter().map(|b| *b as u64).sum::<u64>()
    };
    let expected: Vec<_> = ids.iter().copied().map(render).collect();
    for workers in [2, 4, 8, 10, 16, 32] {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .unwrap();
        // Warm each worker's thread-local terrain state.
        pool.install(|| {
            ids.par_iter().copied().for_each(|tile| {
                render(tile);
            });
        });
        let mut times = Vec::new();
        for _ in 0..5 {
            let started = Instant::now();
            let actual: Vec<_> = pool.install(|| ids.par_iter().copied().map(render).collect());
            times.push(started.elapsed().as_secs_f64() * 1000.);
            assert_eq!(actual, expected);
        }
        times.sort_by(f64::total_cmp);
        eprintln!(
            "map render: workers={workers}, tiles={}, median_ms={:.2}, trials={times:?}",
            ids.len(),
            times[2]
        );
    }
    // Include admission, completion polling and CPU texture creation at 60 Hz.
    fn viewport(tiles: &mut SrtmTiles, ids: &[TileId]) -> f64 {
        let started = Instant::now();
        let visible: HashSet<_> = ids.iter().copied().collect();
        loop {
            assert!(started.elapsed().as_secs() < 30, "viewport timed out");
            let frame = Instant::now();
            tiles.set_visible_tiles(visible.clone());
            if ids.iter().filter(|tile| tiles.at(**tile).is_some()).count() == ids.len() {
                return started.elapsed().as_secs_f64() * 1000.;
            }
            std::thread::sleep(
                std::time::Duration::from_secs_f64(1. / 60.).saturating_sub(frame.elapsed()),
            );
        }
    }
    let shifted: Vec<_> = ids
        .iter()
        .map(|tile| TileId {
            x: tile.x + 1,
            ..*tile
        })
        .collect();
    for workers in [2, 10] {
        let mut cold = Vec::new();
        let mut back = Vec::new();
        for _ in 0..5 {
            let ctx = Context::default();
            let mut tiles = SrtmTiles::new(terrain.clone(), ctx.clone());
            tiles.tiles =
                crate::map::opacity_tiles::OpacityTiles::with_worker_count(ctx, 0, workers);
            cold.push(viewport(&mut tiles, &ids));
            viewport(&mut tiles, &shifted);
            back.push(viewport(&mut tiles, &ids));
        }
        cold.sort_by(f64::total_cmp);
        back.sort_by(f64::total_cmp);
        eprintln!(
            "map viewport: workers={workers}, tiles={}, cold_median_ms={:.2}, pan_back_median_ms={:.2}",
            ids.len(),
            cold[2],
            back[2]
        );
    }
}
#[test]
fn pa08_srtm_all_modes_alpha_contours_water_match_frozen_renderer() {
    let dir = tempfile::tempdir().unwrap();
    let id = id(43.8, -78.7, 10);
    let terrain = fixture(dir.path(), id);
    let lc = crate::map::opacity_test_support::land_cover(&dir.path().join("lc"), 43, -79, 4);
    let version = Arc::new(AtomicUsize::new(0));
    for draw_mode in modes() {
        let mut options = SrtmRenderOptions {
            draw_mode,
            opacity: 1.,
            bottom_elevation_m: -100.,
            top_elevation_m: 1800.,
            contour_10m: true,
            contour_100m: true,
            contour_500m: true,
            contour_custom: Some(17.),
            ..Default::default()
        };
        let data = || TerrainRenderData {
            terrain: terrain.clone(),
            land_cover: Some(lc.clone()),
            water: None,
        };
        let content =
            SrtmTiles::render_tile(id, options.clone(), data(), version.clone(), 0).unwrap();
        assert!(content.pixels.iter().any(|p| p.a() == 0));
        assert!(content.pixels.iter().any(|p| p.a() == 255));
        for opacity in opacities() {
            options.opacity = opacity;
            compare(
                &content,
                opacity,
                false,
                super::opacity_oracle::Legacy::render_tile(
                    id,
                    options.clone(),
                    data(),
                    version.clone(),
                    0,
                )
                .unwrap(),
            );
        }
    }
    assert_eq!(lc.download_attempts.load(Ordering::Relaxed), 0);
}
#[test]
fn pa08_srtm_native_opacity_reuse_and_every_option_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let id = id(36.22, -116.53, 10);
    let terrain = fixture(dir.path(), id);
    let mut tiles = SrtmTiles::new(terrain.clone(), Context::default());
    count("srtm", id);
    tiles.set_visible_tiles(HashSet::from([id]));
    wait_tile(&mut tiles, id);
    assert_eq!(count("srtm", id), 65_536);
    let mut options = tiles.options.clone();
    options.opacity = 0.013;
    tiles.set_options(options.clone());
    tiles.set_visible_tiles(HashSet::from([id]));
    wait_tile(&mut tiles, id);
    assert_eq!(count("srtm", id), 65_536);
    let old = tiles.tiles.test_pixels(id).unwrap();
    options.brightness_pct += 17.;
    tiles.set_options(options);
    assert!(tiles.tiles.test_pixels(id).is_none());
    tiles.set_visible_tiles(HashSet::from([id]));
    wait_tile(&mut tiles, id);
    assert_eq!(count("srtm", id), 131_072);
    assert_ne!(tiles.tiles.test_pixels(id).unwrap(), old);
    let config = terrain.config();
    terrain.update_config(config);
    tiles.set_visible_tiles(HashSet::from([id]));
    assert!(tiles.tiles.test_pixels(id).is_none());
    wait_tile(&mut tiles, id);
    assert_eq!(count("srtm", id), 196_608);
    let replacement = raster(
        "terrain",
        RasterRole::BareEarthDem,
        terrain.config().local_dem_sources[0].bounds,
        vec![400.; 16],
    );
    terrain.local_source_store().insert(replacement).unwrap();
    tiles.set_visible_tiles(HashSet::from([id]));
    let previous = tiles.tiles.test_pixels(id).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while Arc::ptr_eq(&previous, &tiles.tiles.test_pixels(id).unwrap()) {
        tiles.set_visible_tiles(HashSet::from([id]));
        assert!(tiles.at(id).is_some());
        assert!(
            std::time::Instant::now() < deadline,
            "terrain refresh timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(count("srtm", id), 262_144);
    let mut variants = Vec::new();
    macro_rules! changed {
        ($field:ident,$value:expr) => {{
            let mut v = tiles.options.clone();
            v.$field = $value;
            variants.push(v);
        }};
    }
    changed!(draw_mode, SrtmDrawMode::Rainbow);
    changed!(bottom_elevation_m, -400.);
    changed!(top_elevation_m, 9999.);
    changed!(contrast_pct, 77.);
    changed!(brightness_pct, 88.);
    changed!(light_azimuth_deg, 20.);
    changed!(contour_10m, true);
    changed!(contour_100m, true);
    changed!(contour_500m, true);
    changed!(contour_custom, Some(13.));
    for options in variants {
        let generation = tiles.tiles.generation_version.load(Ordering::Relaxed);
        tiles.set_options(options);
        assert!(tiles.tiles.generation_version.load(Ordering::Relaxed) > generation);
    }
}
