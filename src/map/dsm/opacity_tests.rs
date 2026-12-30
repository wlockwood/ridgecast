use super::*;
use crate::engine::{
    local_raster::{LocalSurfacePair, RasterRole, SURFACE_RASTERS, TestSurfaceStoreRestore},
    propagation::{PropagationSettings, enter_settings_snapshot},
    terrain::RasterBounds,
};
use crate::map::opacity_test_support::{compare, count, id, opacities, raster, wait_tile};
fn fixture(tile: TileId) -> PropagationSettings {
    surface(
        tile,
        (0..16)
            .map(|i| if i == 5 { f32::NAN } else { i as f32 * 3. })
            .collect(),
    )
}
fn surface(tile: TileId, heights: Vec<f32>) -> PropagationSettings {
    let (west, north) = DsmTiles::tile_to_lonlat(tile.x, tile.y, tile.zoom);
    let (east, south) = DsmTiles::tile_to_lonlat(tile.x + 1, tile.y + 1, tile.zoom);
    let bounds = RasterBounds {
        west,
        east,
        north,
        south,
    };
    let height = raster(
        "pa08-height",
        RasterRole::ObstructionHeight,
        bounds,
        heights,
    );
    let ground = raster(
        "pa08-ground",
        RasterRole::SurfaceDtm,
        bounds,
        vec![100.; 16],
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
    settings
}
#[test]
fn pa08_dsm_all_modes_alpha_and_nodata_match_frozen_renderer() {
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _restore = TestSurfaceStoreRestore::isolate();
    let id = id(-31.23, 14.72, 11);
    let settings = fixture(id);
    let _settings = enter_settings_snapshot(settings.clone());
    let version = Arc::new(AtomicUsize::new(0));
    for mode in DsmDrawMode::ALL {
        let content = DsmTiles::render_tile(id, 1., mode, version.clone(), 0, &settings).unwrap();
        assert!(content.pixels.iter().any(|p| p.a() == 255));
        for opacity in opacities() {
            compare(
                &content,
                opacity,
                true,
                DsmTiles::render_tile(id, opacity, mode, version.clone(), 0, &settings).unwrap(),
            );
        }
    }
    SURFACE_RASTERS.replace(Vec::new()).unwrap();
    for mode in DsmDrawMode::ALL {
        let content = DsmTiles::render_tile(id, 1., mode, version.clone(), 0, &settings).unwrap();
        assert!(content.pixels.iter().all(|p| p.a() == 0));
        for opacity in [0., 0.001, 0.5, 1.] {
            compare(
                &content,
                opacity,
                true,
                super::opacity_oracle::render(id, opacity, mode, version.clone(), 0).unwrap(),
            );
            compare(
                &content,
                opacity,
                true,
                DsmTiles::render_tile(id, opacity, mode, version.clone(), 0, &settings).unwrap(),
            );
        }
    }
}
#[test]
fn uniform_surface_matches_frozen_opacity_and_shading() {
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _restore = TestSurfaceStoreRestore::isolate();
    let id = id(-31.23, 14.72, 11);
    let version = Arc::new(AtomicUsize::new(0));
    // The old renderer interpolated latitude linearly. A uniform surface
    // isolates alpha and shading from the change to Mercator sampling.
    let settings = surface(id, vec![16.; 16]);
    let _constant = enter_settings_snapshot(settings.clone());
    for mode in DsmDrawMode::ALL {
        let content = DsmTiles::render_tile(id, 1., mode, version.clone(), 0, &settings).unwrap();
        assert!(content.pixels.iter().any(|p| p.a() == 255));
        for opacity in [0., 0.001, 0.5, 1.] {
            compare(
                &content,
                opacity,
                true,
                super::opacity_oracle::render(id, opacity, mode, version.clone(), 0).unwrap(),
            );
        }
    }
}
#[test]
fn pa08_dsm_native_reuse_modes_same_count_replacement_and_removal() {
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _restore = TestSurfaceStoreRestore::isolate();
    let id = id(-31.24, 14.72, 13);
    let settings = fixture(id);
    let mut tiles = DsmTiles::new(Context::default());
    tiles.set_sources(&settings);
    tiles.set_draw_mode(DsmDrawMode::ClutterAbsolute);
    count("dsm", id);
    count("dsm_clutter", id);
    tiles.set_visible_tiles(HashSet::from([id]));
    wait_tile(&mut tiles, id);
    assert_eq!(count("dsm", id), 67_600);
    assert_eq!(count("dsm_clutter", id), 67_600);
    tiles.set_opacity(0.007);
    tiles.set_visible_tiles(HashSet::from([id]));
    wait_tile(&mut tiles, id);
    assert_eq!(count("dsm", id), 67_600);
    assert_eq!(count("dsm_clutter", id), 67_600);
    let old = tiles.tiles.test_pixels(id).unwrap();
    let mut replacement = SURFACE_RASTERS
        .get(settings.itm_dsm.local_surfaces[0].derived.as_ref().unwrap())
        .unwrap()
        .as_ref()
        .clone();
    replacement.tile = Arc::new(crate::engine::terrain::TerrainTile {
        bounds: replacement.source.bounds,
        width: 4,
        height: 4,
        storage: crate::engine::terrain::TerrainStorage::Dense(vec![35.; 16]),
    });
    SURFACE_RASTERS.insert(replacement).unwrap();
    tiles.set_visible_tiles(HashSet::from([id]));
    assert!(tiles.tiles.test_pixels(id).is_none());
    wait_tile(&mut tiles, id);
    assert_eq!(count("dsm", id), 135_200);
    assert_ne!(old, tiles.tiles.test_pixels(id).unwrap());
    // Same-count selected-source replacement: keep two slots but replace the selected height by another identity.
    let pair = &settings.itm_dsm.local_surfaces[0];
    let ground = SURFACE_RASTERS.get(&pair.dtm).unwrap().as_ref().clone();
    let unrelated = raster(
        "unselected",
        RasterRole::ObstructionHeight,
        pair.dtm.bounds,
        vec![1.; 16],
    );
    SURFACE_RASTERS.replace(vec![ground, unrelated]).unwrap();
    tiles.set_visible_tiles(HashSet::from([id]));
    wait_tile(&mut tiles, id);
    assert!(
        tiles
            .tiles
            .test_pixels(id)
            .unwrap()
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[3] == 0)
    );
    let revision = SURFACE_RASTERS.revision();
    SURFACE_RASTERS.retain(&[]);
    assert!(SURFACE_RASTERS.revision() > revision);
    tiles.set_visible_tiles(HashSet::from([id]));
    assert!(tiles.tiles.test_pixels(id).is_none());
    wait_tile(&mut tiles, id);
    let mut off = settings.clone();
    off.itm_dsm.local_surfaces[0].enabled = false;
    tiles.set_sources(&off);
    assert!(tiles.tiles.test_pixels(id).is_none());
    tiles.set_draw_mode(DsmDrawMode::ClutterXRay);
    let generation = tiles.tiles.generation_version.load(Ordering::Relaxed);
    tiles.set_draw_mode(DsmDrawMode::Hillshade);
    assert!(tiles.tiles.generation_version.load(Ordering::Relaxed) > generation);
}
#[test]
fn pa08_failed_local_restore_removal_publishes_revision() {
    use crate::engine::local_raster::LocalRasterStore;
    let store = LocalRasterStore::default();
    let item = raster(
        "missing",
        RasterRole::BareEarthDem,
        RasterBounds {
            west: 0.,
            east: 1.,
            south: 0.,
            north: 1.,
        },
        vec![1.; 16],
    );
    let source = item.source.clone();
    store.insert(item).unwrap();
    let revision = store.revision();
    let errors = store.restore(
        std::slice::from_ref(&source),
        &crate::export_job::ExportControl::default(),
    );
    assert!(!errors.is_empty());
    assert!(store.get(&source).is_none());
    assert!(store.revision() > revision);
}
