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

/// Per-tile render cost by zoom: sampling, water masking, shading and recoloring.
#[test]
#[ignore = "manual timing benchmark; run with --release -- --ignored --nocapture"]
fn render_tile_cost_by_zoom() {
    use std::time::Instant;
    for zoom in [5u8, 7, 9, 10, 12, 15] {
        let dir = tempfile::tempdir().unwrap();
        let tile = id(47.37, -122.03, zoom);
        let terrain = fixture(dir.path(), tile);
        let render = || {
            let zero = Arc::new(AtomicUsize::new(0));
            let started = Instant::now();
            let image = SrtmTiles::render_tile(
                tile,
                SrtmRenderOptions::default(),
                TerrainRenderData {
                    terrain: terrain.clone(),
                    land_cover: None,
                    water: None,
                },
                zero.clone(),
                0,
            )
            .unwrap();
            let rendered = started.elapsed().as_secs_f64() * 1000.;
            let started = Instant::now();
            crate::map::opacity_tiles::recolor(&image, 128, &zero, &zero, 0).unwrap();
            (rendered, started.elapsed().as_secs_f64() * 1000.)
        };
        render();
        let mut runs: Vec<_> = (0..7).map(|_| render()).collect();
        runs.sort_by(|a, b| a.0.total_cmp(&b.0));
        eprintln!(
            "z{zoom}: render_tile median {:.2} ms, recolor {:.2} ms",
            runs[3].0, runs[3].1
        );
    }
}

/// Renders a real regional view twice, from ~100 m overviews and from the full 10 m tiles, and
/// writes both as PNGs plus their numeric difference. Needs the on-disk terrain cache:
/// `RIDGECAST_OVERLAY_DIR=<out> RIDGECAST_OVERLAY_AT=lat,lon,zoom cargo test --release --lib
/// real_terrain_overview_vs_full -- --ignored --nocapture`.
#[test]
#[ignore = "manual: needs a populated terrain cache"]
fn real_terrain_overview_vs_full() {
    use crate::headless::{Engine, EngineOptions, NetworkAccess};
    let Some(out) = std::env::var_os("RIDGECAST_OVERLAY_DIR") else {
        return;
    };
    let at: Vec<f64> = std::env::var("RIDGECAST_OVERLAY_AT")
        .unwrap_or_else(|_| "47.3,-121.9,10".into())
        .split(',')
        .filter_map(|v| v.trim().parse().ok())
        .collect();
    let (lat, lon, zoom) = (at[0], at[1], at[2] as u8);
    let engine = Engine::new(EngineOptions {
        cache_dir: None,
        access: NetworkAccess::Offline,
        use_gpu: false,
        workspace: Some(std::path::PathBuf::from(".")),
    })
    .expect("engine");
    let terrain = engine.terrain().clone();
    let centre = id(lat, lon, zoom);
    let (across, down) = (6u32, 4u32);
    let ids: Vec<_> = (0..down)
        .flat_map(|row| {
            (0..across).map(move |col| TileId {
                x: centre.x + col - across / 2,
                y: centre.y + row - down / 2,
                zoom,
            })
        })
        .collect();
    let render = |tile: TileId| {
        let zero = Arc::new(AtomicUsize::new(0));
        SrtmTiles::render_tile(
            tile,
            SrtmRenderOptions::default(),
            TerrainRenderData {
                terrain: terrain.clone(),
                land_cover: None,
                water: None,
            },
            zero,
            0,
        )
        .unwrap()
    };
    let compose = |images: &[egui::ColorImage]| {
        let mut canvas = image::RgbaImage::from_pixel(
            across * 256,
            down * 256,
            image::Rgba([255, 255, 255, 255]),
        );
        for (index, tile) in images.iter().enumerate() {
            let (col, row) = (index as u32 % across, index as u32 / across);
            for (i, pixel) in tile.pixels.iter().enumerate() {
                let alpha = pixel.a() as u32;
                let blend = |c: u8| ((c as u32 * alpha + 255 * (255 - alpha)) / 255) as u8;
                canvas.put_pixel(
                    col * 256 + i as u32 % 256,
                    row * 256 + i as u32 / 256,
                    image::Rgba([blend(pixel.r()), blend(pixel.g()), blend(pixel.b()), 255]),
                );
            }
        }
        canvas
    };
    let out = std::path::PathBuf::from(out);
    std::fs::create_dir_all(&out).unwrap();

    // Overview pass: re-render until the data version stops moving.
    let started = std::time::Instant::now();
    let mut version = u64::MAX;
    let mut quiet_since = std::time::Instant::now();
    let overview: Vec<_> = loop {
        let images: Vec<_> = ids.iter().map(|tile| render(*tile)).collect();
        let now = terrain.terrain_data_version();
        if now != version {
            version = now;
            quiet_since = std::time::Instant::now();
        } else if quiet_since.elapsed() > std::time::Duration::from_secs(2) {
            break images;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    eprintln!("overview view ready in {:.1?}", started.elapsed());
    compose(&overview)
        .save(out.join(format!("z{zoom}_overview.png")))
        .unwrap();

    // Full-resolution pass for comparison (slow; decodes the 10 m tiles).
    FORCE_FULL_DETAIL.store(true, Ordering::Relaxed);
    let started = std::time::Instant::now();
    version = u64::MAX;
    let full: Vec<_> = loop {
        let images: Vec<_> = ids.iter().map(|tile| render(*tile)).collect();
        let now = terrain.terrain_data_version();
        if now != version {
            version = now;
            quiet_since = std::time::Instant::now();
        } else if quiet_since.elapsed() > std::time::Duration::from_secs(3) {
            break images;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    FORCE_FULL_DETAIL.store(false, Ordering::Relaxed);
    eprintln!("full-detail view ready in {:.1?}", started.elapsed());
    compose(&full)
        .save(out.join(format!("z{zoom}_full.png")))
        .unwrap();

    let (mut squared, mut count, mut sum_a, mut sum_b) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    for (a, b) in overview.iter().zip(&full) {
        for (p, q) in a.pixels.iter().zip(&b.pixels) {
            if p.a() > 0 && q.a() > 0 {
                squared += (p.r() as f64 - q.r() as f64).powi(2);
                sum_a += p.r() as f64;
                sum_b += q.r() as f64;
                count += 1.0;
            }
        }
    }
    eprintln!(
        "grey RMSE overview vs full: {:.2}/255 over {count} px; mean {:.1} vs {:.1}",
        (squared / count.max(1.0)).sqrt(),
        sum_a / count.max(1.0),
        sum_b / count.max(1.0)
    );
}
