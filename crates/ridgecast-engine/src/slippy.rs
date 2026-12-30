//! Web Mercator tile coordinates shared by offline cache readers and the desktop map.

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub struct TileId {
    pub x: u32,
    pub y: u32,
    pub zoom: u8,
}

/// The result is the tile's north-west corner; pass `x + 1, y + 1` for the south-east one.
pub fn tile_to_lat_lon(x: u32, y: u32, zoom: u8) -> (f64, f64) {
    let n = 2.0_f64.powi(zoom as i32);
    let lon_deg = x as f64 / n * 360.0 - 180.0;
    let lat_rad = (std::f64::consts::PI * (1.0 - 2.0 * y as f64 / n))
        .sinh()
        .atan();
    (lon_deg, lat_rad.to_degrees())
}

pub fn tile_bounds(tile: TileId) -> crate::engine::terrain::RasterBounds {
    let (west, north) = tile_to_lat_lon(tile.x, tile.y, tile.zoom);
    let (east, south) = tile_to_lat_lon(
        tile.x.saturating_add(1),
        tile.y.saturating_add(1),
        tile.zoom,
    );
    crate::engine::terrain::RasterBounds {
        west,
        east,
        south,
        north,
    }
}

/// Converts geographic (lon, lat) degrees to tile grid coordinates (x, y) at a given zoom level.
/// Results are clamped to the grid, so latitudes beyond Web Mercator's limit land on the edge row.
pub fn lat_lon_to_tile(lon: f64, lat: f64, zoom: u8) -> (u32, u32) {
    let n = 2.0_f64.powi(zoom as i32);
    // The 1e-9 nudge keeps a tile's own corner (from `tile_to_lat_lon`) from flooring into the
    // previous tile through rounding error.
    let x = (((lon + 180.0) / 360.0 * n) + 1e-9).clamp(0.0, n - 1.0) as u32;
    let lat_rad = lat.to_radians();
    let y = ((((1.0 - (lat_rad.tan() + (1.0 / lat_rad.cos())).ln() / std::f64::consts::PI) / 2.0)
        * n)
        + 1e-9)
        .clamp(0.0, n - 1.0) as u32;
    (x, y)
}
