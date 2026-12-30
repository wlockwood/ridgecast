use super::*;

#[test]
fn cached_profile_reuses_both_blocks_across_a_primary_data_gap() {
    let root = tempfile::tempdir().unwrap();
    let terrain = TerrainManager::with_config_prepared(
        Some(root.path().to_owned()),
        TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: true,
            enable_glo30: true,
            downloads_offline: true,
            ..Default::default()
        },
    );
    let key = (-124, 48);
    for (path, west, east) in [
        (terrain.inner.us3dep_s3.tile_path(key), f32::NAN, 180.0),
        (terrain.inner.glo30.tile_path(key), 120.0, 120.0),
    ] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let pixels = (0..128 * 128)
            .map(|i| if i % 128 < 64 { west } else { east })
            .collect::<Vec<_>>();
        let encoded = geotiff::tests::encode_predictor3_tiled_lzw_f32(128, 128, 32, 32, &pixels);
        std::fs::write(path, encoded).unwrap();
    }
    let mut profile = terrain.cached_worker_sampler();
    let sample = profile.sample(48.6, -123.6);
    assert_eq!(sample.source, ElevationSource::Glo30);
    assert!((sample.elevation_m - 120.0).abs() < 1e-9);
    let rasters = [
        terrain
            .inner
            .us3dep_s3
            .load_tile_cached_worker(key)
            .unwrap(),
        terrain.inner.glo30.load_tile_cached_worker(key).unwrap(),
    ]
    .map(|tile| match &tile.storage {
        TerrainStorage::Tiled(raster) => raster.clone(),
        _ => panic!("expected tiled terrain"),
    });
    // Simulate eviction pressure between adjacent samples. Both blocks
    // should still be leased, including the one answering NoData.
    for raster in &rasters {
        raster.trim_to_bytes(0);
        assert_eq!(raster.cached_block_count(), 1);
    }
    assert!((profile.sample(48.6, -123.59).elevation_m - 120.0).abs() < 1e-9);
    let primary = profile.sample(48.6, -123.4);
    assert_eq!(primary.source, ElevationSource::Us3depS3);
    assert!((primary.elevation_m - 180.0).abs() < 1e-9);
    drop(profile);
    for raster in &rasters {
        raster.trim_to_bytes(0);
        assert_eq!(raster.cached_block_count(), 0);
    }
}

#[test]
fn dense_storage_preserves_bilinear_nodata_and_rejects_invalid_coordinates() {
    let tile = TerrainTile::from_dense(
        RasterBounds {
            west: 0.0,
            east: 2.0,
            south: 0.0,
            north: 2.0,
        },
        2,
        2,
        vec![10.0, f32::NAN, 30.0, 40.0],
    );
    assert!(matches!(tile.storage, TerrainStorage::Dense(_)));
    assert_eq!(tile.sample_result(1.0, 1.0).unwrap(), Some(80.0 / 3.0));
    assert_eq!(tile.sample_result(0.5, 1.5).unwrap(), Some(40.0));
    assert!(matches!(
        tile.sample_result(f64::NAN, 1.0),
        Err(TerrainReadError::InvalidRequest(_))
    ));
    assert_eq!(tile.dense_pixels().unwrap().len(), 4);
}

#[test]
fn coverage_circle_does_not_require_nodata_in_unrequested_raster_corners() {
    let bounds = RasterBounds {
        west: 0.0,
        east: 5.0,
        south: 0.0,
        north: 5.0,
    };
    let mut pixels = vec![100.0; 25];
    pixels[0] = f32::NAN;
    let tile = TerrainTile::from_dense(bounds, 5, 5, pixels);
    assert!(!coverage_tile_has_complete_data(&tile, bounds, &|| true));
    let footprint = TerrainFootprint::Circle {
        center: GeoPoint { lat: 2.5, lon: 2.5 },
        radius_m: 10.0,
    };
    assert!(coverage_tile_has_complete_footprint_data(
        &tile,
        bounds,
        Some(&footprint),
        &|| true
    ));
}
