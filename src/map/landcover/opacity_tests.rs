use super::*;
use crate::map::opacity_test_support::{count, wait_tile};
#[test]
fn pa08_opacity_reuses_actual_land_cover_samples() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(LandCoverManager::new(Some(dir.path().to_path_buf())));
    let mut tiles = LandCoverTiles::new(manager, Context::default());
    let id = TileId {
        x: 601,
        y: 415,
        zoom: 10,
    };
    assert_eq!(count("landcover", id), 0);
    tiles.set_visible_tiles(HashSet::from([id]));
    wait_tile(&mut tiles, id);
    assert_eq!(count("landcover", id), 65_536);
    tiles.set_opacity(0.125);
    tiles.set_visible_tiles(HashSet::from([id]));
    wait_tile(&mut tiles, id);
    assert_eq!(
        count("landcover", id),
        65_536,
        "opacity alone must not repeat 65,536 categorical samples"
    );
}

#[test]
fn pa08_landcover_all_alpha_pixels_match_frozen_renderer() {
    use crate::map::opacity_test_support::{compare, id, land_cover, opacities};
    let dir = tempfile::tempdir().unwrap();
    let manager = land_cover(dir.path(), 36, -117, 0);
    let id = id(36.24, -116.82, 10);
    let version = Arc::new(AtomicUsize::new(0));
    let content = LandCoverTiles::render_tile(id, manager.clone(), 1., version.clone(), 0).unwrap();
    assert!(content.pixels.iter().any(|p| p.a() == 0));
    assert!(content.pixels.iter().any(|p| p.a() == 255));
    for opacity in opacities() {
        let original = super::opacity_oracle::Legacy::render_tile(
            id,
            manager.clone(),
            opacity,
            version.clone(),
            0,
        )
        .unwrap();
        compare(&content, opacity, true, original);
    }
    assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
}
#[test]
fn pa08_landcover_new_data_invalidates_normal_and_multiply_and_content() {
    use crate::map::opacity_test_support::{id, land_cover};
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(LandCoverManager::new(Some(dir.path().to_path_buf())));
    let id = id(36.28, -116.71, 10);
    let mut tiles = LandCoverTiles::new(manager.clone(), Context::default());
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
    let _writer = land_cover(dir.path(), 36, -117, 3);
    manager.load_cached_tile_for_point(36.5, -116.5);
    assert!(manager.loaded_tile_for_point(36.5, -116.5).is_some());
    tiles.set_visible_tiles(HashSet::from([id]));
    assert!(tiles.tiles.test_pixels(id).is_none());
    wait_tile(&mut tiles, id);
    assert!(
        tiles
            .tiles
            .test_pixels(id)
            .unwrap()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[3] > 0)
    );
}
