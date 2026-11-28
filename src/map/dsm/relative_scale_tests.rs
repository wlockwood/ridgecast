use super::*;
use crate::engine::{
    local_raster::{LocalSurfacePair, RasterRole, SURFACE_RASTERS, TestSurfaceStoreRestore},
    propagation::PropagationSettings,
    terrain::{RasterBounds, TerrainStorage, TerrainTile},
};
use crate::map::opacity_test_support::raster;

fn fixture() -> ([TileId; 2], RasterBounds, PropagationSettings) {
    let (x, y) = crate::map::tiles::lat_lon_to_tile(-122.08, 47.34, 18);
    let left = TileId { x, y, zoom: 18 };
    let right = TileId { x: x + 1, ..left };
    let (west, north) = DsmTiles::tile_to_lonlat(x, y, 18);
    let (east, south) = DsmTiles::tile_to_lonlat(x + 2, y + 1, 18);
    let bounds = RasterBounds {
        west,
        east,
        north,
        south,
    };
    let roof = [0., 12., 12., 12., 12., 12., 12., 40.];
    let heights: Vec<f32> = [vec![0.; 8], roof.to_vec(), roof.to_vec(), vec![0.; 8]].concat();
    let make = |name, role, data: Vec<f32>| {
        let mut local = raster(name, role, bounds, data.clone());
        local.source.width = 8;
        local.tile = Arc::new(TerrainTile {
            bounds,
            width: 8,
            height: 4,
            storage: TerrainStorage::Dense(data),
        });
        local
    };
    let height = make(
        "viewport-roof-height",
        RasterRole::ObstructionHeight,
        heights,
    );
    let ground = make(
        "viewport-roof-ground",
        RasterRole::SurfaceDtm,
        vec![100.; 32],
    );
    let pair = LocalSurfacePair {
        dsm: height.source.clone(),
        dtm: ground.source.clone(),
        derived: Some(height.source.clone()),
        enabled: true,
    };
    SURFACE_RASTERS.replace(vec![height, ground]).unwrap();
    let mut settings = PropagationSettings::default();
    settings.itm_dsm.local_surfaces = vec![pair];
    ([left, right], bounds, settings)
}

fn save_view(tiles: &DsmTiles, ids: [TileId; 2], name: &str) {
    let Some(directory) = std::env::var_os("RIDGECAST_DSM_SCALE_ARTIFACT_DIR") else {
        return;
    };
    let directory = std::path::PathBuf::from(directory);
    std::fs::create_dir_all(&directory).unwrap();
    let mut image = image::RgbaImage::new(512, 256);
    for (column, id) in ids.iter().enumerate() {
        let bytes = tiles.tiles.test_pixels(*id).unwrap();
        for row in 0..256 {
            for x in 0..256 {
                let i = (row * 256 + x) * 4;
                image.put_pixel(
                    (column * 256 + x) as u32,
                    row as u32,
                    image::Rgba(bytes[i..i + 4].try_into().unwrap()),
                );
            }
        }
    }
    image.save(directory.join(name)).unwrap();
}

fn viewport(bounds: RasterBounds, east_fraction: f64) -> GeoBounds {
    GeoBounds {
        west: bounds.west,
        east: bounds.west + (bounds.east - bounds.west) * east_fraction,
        north: bounds.north,
        south: bounds.south,
    }
}

fn wait_view(tiles: &mut DsmTiles, ids: [TileId; 2]) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        tiles.set_visible_tiles(HashSet::from(ids));
        for id in ids {
            let _ = tiles.at(id);
        }
        if tiles.relative_scale.range().is_some()
            && ids.iter().all(|id| tiles.get_tile(id).is_some())
        {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "visible scale timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

fn roof_pixel(tiles: &DsmTiles, id: TileId) -> [u8; 4] {
    let bytes = tiles.tiles.test_pixels(id).unwrap();
    let i = (128 * 256 + 248) * 4;
    bytes[i..i + 4].try_into().unwrap()
}

#[test]
fn a_roof_crossing_tiles_uses_one_visible_height_scale() {
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let root = tempfile::tempdir().unwrap();
    let _root = crate::engine::lidar::cache::TestRootRestore::replace(root.path());
    let _rasters = TestSurfaceStoreRestore::isolate();
    let (ids, _, settings) = fixture();
    for mode in [DsmDrawMode::ClutterRelative, DsmDrawMode::ClutterXRay] {
        let mut tiles = DsmTiles::new(Context::default());
        tiles.set_sources(&settings);
        tiles.set_draw_mode(mode);
        tiles.set_visible_tiles(HashSet::from(ids));
        wait_view(&mut tiles, ids);
        save_view(&tiles, ids, &format!("{mode:?}.png"));
        let left = tiles.tiles.test_pixels(ids[0]).unwrap();
        let right = tiles.tiles.test_pixels(ids[1]).unwrap();
        let left_i = (128 * 256 + 248) * 4;
        let right_i = (128 * 256 + 7) * 4;
        assert_eq!(
            &left[left_i..left_i + 4],
            &right[right_i..right_i + 4],
            "the same 12 m roof must keep its color across the tile boundary in {mode:?}"
        );
    }
}

#[test]
fn relative_scale_tracks_clipped_viewport_even_when_tile_ids_stay_the_same() {
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let root = tempfile::tempdir().unwrap();
    let _root = crate::engine::lidar::cache::TestRootRestore::replace(root.path());
    let _rasters = TestSurfaceStoreRestore::isolate();
    let (ids, bounds, settings) = fixture();
    for mode in [DsmDrawMode::ClutterRelative, DsmDrawMode::ClutterXRay] {
        let mut tiles = DsmTiles::new(Context::default());
        tiles.set_sources(&settings);
        tiles.set_draw_mode(mode);
        // The 40 m object is cached in the second tile but clipped offscreen.
        tiles.set_viewport_bounds(viewport(bounds, 0.8));
        tiles.set_visible_tiles(HashSet::from(ids));
        wait_view(&mut tiles, ids);
        let before = roof_pixel(&tiles, ids[0]);
        assert_eq!(tiles.relative_scale.range().unwrap().high, 12.0);
        tiles.set_viewport_bounds(viewport(bounds, 1.0));
        tiles.set_visible_tiles(HashSet::from(ids));
        wait_view(&mut tiles, ids);
        assert_eq!(tiles.relative_scale.range().unwrap().high, 40.0);
        assert_ne!(
            roof_pixel(&tiles, ids[0]),
            before,
            "visible taller objects must adjust the whole scale"
        );
        tiles.set_viewport_bounds(viewport(bounds, 0.8));
        tiles.set_visible_tiles(HashSet::from(ids));
        wait_view(&mut tiles, ids);
        assert_eq!(
            roof_pixel(&tiles, ids[0]),
            before,
            "pan-back must not reuse a stale scale"
        );
    }
}

#[test]
fn a_cancelled_viewport_reduction_cannot_publish_its_scale_to_a_new_view() {
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let root = tempfile::tempdir().unwrap();
    let _root = crate::engine::lidar::cache::TestRootRestore::replace(root.path());
    let _rasters = TestSurfaceStoreRestore::isolate();
    let (ids, bounds, settings) = fixture();
    let mut tiles = DsmTiles::new(Context::default());
    tiles.set_sources(&settings);
    tiles.set_draw_mode(DsmDrawMode::ClutterRelative);
    let pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap(),
    );
    let (started, ready) = std::sync::mpsc::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    pool.spawn(move || {
        let _ = started.send(());
        let _ = blocked.recv();
    });
    ready
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    tiles.tiles.pool = Some(pool);
    tiles.set_viewport_bounds(viewport(bounds, 0.8));
    tiles.set_visible_tiles(HashSet::from(ids));
    // Cancel the queued 12 m view before its worker starts.
    tiles.set_viewport_bounds(viewport(bounds, 1.0));
    tiles.set_visible_tiles(HashSet::from(ids));
    release.send(()).unwrap();
    wait_view(&mut tiles, ids);
    assert_eq!(tiles.relative_scale.range().unwrap().high, 40.0);
    let roof = roof_pixel(&tiles, ids[0]);
    assert!(
        roof[1] > roof[0],
        "the newest 40 m range must color this 12 m roof teal"
    );
}

#[test]
fn opacity_can_recolor_retained_tiles_while_a_new_scale_is_pending() {
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let root = tempfile::tempdir().unwrap();
    let _root = crate::engine::lidar::cache::TestRootRestore::replace(root.path());
    let _rasters = TestSurfaceStoreRestore::isolate();
    let (ids, bounds, settings) = fixture();
    let mut tiles = DsmTiles::new(Context::default());
    tiles.set_sources(&settings);
    tiles.set_draw_mode(DsmDrawMode::ClutterRelative);
    tiles.set_viewport_bounds(viewport(bounds, 1.0));
    tiles.set_visible_tiles(HashSet::from(ids));
    crate::map::opacity_test_support::count("dsm", ids[0]);
    wait_view(&mut tiles, ids);
    let sampled = crate::map::opacity_test_support::count("dsm", ids[0]);
    let blocked_pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap(),
    );
    let (started, ready) = std::sync::mpsc::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    blocked_pool.spawn(move || {
        let _ = started.send(());
        let _ = blocked.recv();
    });
    ready
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    tiles.tiles.pool = Some(blocked_pool.clone());
    tiles.set_viewport_bounds(viewport(bounds, 0.8));
    tiles.set_visible_tiles(HashSet::from(ids));
    assert!(tiles.relative_scale.range().is_none());
    // Recoloring has worker capacity even while the queued range job is blocked.
    tiles.tiles.pool = Some(Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap(),
    ));
    tiles.set_opacity(0.3);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while ids.iter().any(|id| tiles.get_tile(id).is_none()) {
        tiles.set_visible_tiles(HashSet::from(ids));
        for id in ids {
            let _ = tiles.at(id);
        }
        assert!(
            std::time::Instant::now() < deadline,
            "retained content did not recolor"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(roof_pixel(&tiles, ids[0])[3], 77);
    assert!(
        tiles.relative_scale.range().is_none(),
        "recoloring must not wait for a new scale"
    );
    assert_eq!(
        crate::map::opacity_test_support::count("dsm", ids[0]),
        sampled,
        "opacity changes must not resample retained LiDAR"
    );
    release.send(()).unwrap();
    wait_view(&mut tiles, ids);
}
