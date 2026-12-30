use super::{
    SurfaceError, SurfaceErrorCode, SurfaceRaster, SurfaceResult, compiler, encoding, geometry,
};
use std::path::Path;

/// TIFF tag 33550. Three doubles: x, y, and z pixel size.
const TAG_MODEL_PIXEL_SCALE: u16 = 33_550;
/// TIFF tag 33922. Six doubles: raster (i, j, k) tied to model (x, y, z).
const TAG_MODEL_TIEPOINT: u16 = 33_922;

/// Writes the extracted surface raster to a Float32 single-band GeoTIFF.
///
/// The tiepoint and pixel-scale tags are load-bearing, not decorative:
/// `read_raster` recovers the raster's local-frame origin from them. Without
/// them every reloaded surface silently anchors at the frame origin instead of
/// its own corner, and samples are drawn from the wrong place on the ground.
///
/// Encoded into memory and stored through the terrain blob writer rather than
/// streamed to the file. A `Gray32Float` TIFF is raw `width * height * 4` bytes
/// — exactly the shuffle-then-zstd case measured at roughly half — and a DSM
/// crop is the same shape of data as the elevation tiles that path already
/// covers. Uncompressed, these were the largest thing in the cache by a wide
/// margin: 87 GB of surfaces cut from 34 GB of point clouds.
pub fn write_geotiff(path: &Path, raster: &SurfaceRaster) -> SurfaceResult<()> {
    let encoding = compiler::span(
        compiler::BuildStage::EncodeCompress,
        0,
        raster.data.len() as u64,
    );
    use tiff::encoder::{TiffEncoder, colortype};
    use tiff::tags::Tag;

    // Sized up front: the encoder grows this by reallocating otherwise, and a
    // 2560x2560 crop is 25 MB of samples plus a small header.
    let mut encoded = encoding::TiffBuffer::new(raster.data.len(), 4)?;
    let mut encoder = TiffEncoder::new(&mut encoded).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not initialize TIFF encoder: {error}"),
        )
    })?;
    let mut image = encoder
        .new_image::<colortype::Gray32Float>(raster.width as u32, raster.height as u32)
        .map_err(|error| {
            SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                format!("could not create TIFF image header: {error}"),
            )
        })?;

    let tag_error = |error: tiff::TiffError| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not write GeoTIFF georeferencing: {error}"),
        )
    };
    image
        .rows_per_strip(raster.height as u32)
        .map_err(tag_error)?;
    image
        .encoder()
        .write_tag(
            Tag::Unknown(TAG_MODEL_PIXEL_SCALE),
            &[raster.resolution_m, raster.resolution_m, 0.0][..],
        )
        .map_err(tag_error)?;
    // SurfaceRaster retains crop corners, including after decimation. The
    // reader shifts inward by half the *stored* cell size to recover centers.
    image
        .encoder()
        .write_tag(
            Tag::Unknown(TAG_MODEL_TIEPOINT),
            &[0.0, 0.0, 0.0, raster.min_x, raster.max_y, 0.0][..],
        )
        .map_err(tag_error)?;

    image.write_data(&raster.data).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not write GeoTIFF data: {error}"),
        )
    })?;

    drop(encoding);
    store_encoded(path, encoded.into_inner())
}

/// Writes an obstruction raster to a Gray8 single-band GeoTIFF.
///
/// The georeferencing is written exactly as [`write_geotiff`] does, because
/// `read_obstruction_raster` recovers the origin the same way. The difference
/// is the sample type: one byte per cell rather than four, which together with
/// dropping the second raster is what takes this store from eight bytes a pixel
/// to one.
pub fn write_obstruction_geotiff(
    path: &Path,
    raster: &geometry::ObstructionRaster,
) -> SurfaceResult<()> {
    write_u8_geotiff(
        path,
        raster.width,
        raster.height,
        raster.origin_x,
        raster.origin_y,
        raster.resolution_m,
        &raster.levels,
    )
}

/// Stores a diagnostic return-density plane beside its obstruction plane.
pub fn write_density_geotiff(path: &Path, raster: &geometry::DensityRaster) -> SurfaceResult<()> {
    write_u8_geotiff(
        path,
        raster.width,
        raster.height,
        raster.origin_x,
        raster.origin_y,
        raster.resolution_m,
        &raster.percent,
    )
}

/// The shared encode behind every byte-per-cell surface plane.
///
/// `origin_x`/`origin_y` address the *center* of cell (0, 0), matching how both
/// rasters index; the tiepoint written out is shifted back by half a cell to
/// the corner GeoTIFF expects.
fn write_u8_geotiff(
    path: &Path,
    width: usize,
    height: usize,
    origin_x: f64,
    origin_y: f64,
    resolution_m: f64,
    samples: &[u8],
) -> SurfaceResult<()> {
    let encoding = compiler::span(
        compiler::BuildStage::EncodeCompress,
        0,
        samples.len() as u64,
    );
    use tiff::encoder::{TiffEncoder, colortype};
    use tiff::tags::Tag;

    let mut encoded = encoding::TiffBuffer::new(samples.len(), 1)?;
    let mut encoder = TiffEncoder::new(&mut encoded).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not initialize TIFF encoder: {error}"),
        )
    })?;
    let mut image = encoder
        .new_image::<colortype::Gray8>(width as u32, height as u32)
        .map_err(|error| {
            SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                format!("could not create TIFF image header: {error}"),
            )
        })?;

    let tag_error = |error: tiff::TiffError| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not write GeoTIFF georeferencing: {error}"),
        )
    };
    image.rows_per_strip(height as u32).map_err(tag_error)?;
    image
        .encoder()
        .write_tag(
            Tag::Unknown(TAG_MODEL_PIXEL_SCALE),
            &[resolution_m, resolution_m, 0.0][..],
        )
        .map_err(tag_error)?;
    // This raster indexes cell centers, so the tiepoint shifts out by half a
    // cell to address the upper-left pixel's corner, as GeoTIFF requires.
    let half = resolution_m / 2.0;
    image
        .encoder()
        .write_tag(
            Tag::Unknown(TAG_MODEL_TIEPOINT),
            &[0.0, 0.0, 0.0, origin_x - half, origin_y + half, 0.0][..],
        )
        .map_err(tag_error)?;

    image.write_data(samples).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not write GeoTIFF data: {error}"),
        )
    })?;

    drop(encoding);
    store_encoded(path, encoded.into_inner())
}

/// Stores an encoded TIFF through the terrain blob writer and counts the bytes against the
/// disk-cache write tally.
fn store_encoded(path: &Path, bytes: Vec<u8>) -> SurfaceResult<()> {
    encoding::write_blob(path, &bytes)?;
    Ok(())
}
