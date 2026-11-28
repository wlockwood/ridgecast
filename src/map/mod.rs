pub mod blend;
pub mod dsm;
pub mod landcover;
pub mod srtm;
pub mod tiles;
mod water;
pub mod water_vector;

// Parsing vector overlays needs no renderer; it lives at the crate root now.
pub use crate::vector_layers;

/// Geographic latitude at a vertical fraction of a Web Mercator tile.
/// Linear latitude interpolation displaces overlay boundaries at broad zooms.
///
/// `fraction` is 0 at `bounds.north` and 1 at `bounds.south` (top to bottom of the tile);
/// interpolation is linear in Mercator y, then converted back to degrees. Inputs near
/// +/-90 degrees diverge, but tile bounds never reach the poles.
pub(crate) fn mercator_latitude(
    bounds: crate::engine::terrain::RasterBounds,
    fraction: f64,
) -> f64 {
    let north = bounds.north.to_radians().tan().asinh();
    let south = bounds.south.to_radians().tan().asinh();
    (north + (south - north) * fraction)
        .sinh()
        .atan()
        .to_degrees()
}

#[cfg(test)]
mod opacity_test_support;

mod opacity_tiles;
