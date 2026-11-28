use super::*;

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
