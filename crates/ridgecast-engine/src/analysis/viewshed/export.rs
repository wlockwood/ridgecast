use super::*;
use crate::shared_config::{publish_atomic_write, stage_atomic_write};
use image::ImageEncoder;
use std::{io, path::Path};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    GeoTiff,
    Png,
}

impl Viewshed {
    /// Export a point-sampled WGS84 class raster or a transparent color preview.
    pub fn export(&self, path: &Path, format: Format, cancel: &AtomicBool) -> Result<(), String> {
        check(cancel)?;
        let grid = self.grid;
        if !(33..=513).contains(&grid.side) || self.cells.len() != grid.side * grid.side {
            return Err("Viewshed raster dimensions do not match the cell count.".into());
        }
        let side = grid.side as u32;
        let temporary = stage_atomic_write(path, |file| {
            match format {
                Format::GeoTiff => {
                    let mut encoder =
                        tiff::encoder::TiffEncoder::new(file).map_err(io::Error::other)?;
                    let mut image = encoder
                        .new_image::<tiff::encoder::colortype::Gray8>(side, side)
                        .map_err(io::Error::other)?;
                    crate::gis_export::write_geotiff_reference(
                        image.encoder(),
                        grid.dlon,
                        grid.dlat,
                        grid.west,
                        grid.north,
                    )
                    .map_err(io::Error::other)?;
                    image
                        .encoder()
                        .write_tag(tiff::tags::Tag::GdalNodata, "0")
                        .map_err(io::Error::other)?;
                    let values: Vec<_> = self.cells.iter().map(|cell| *cell as u8).collect();
                    image.write_data(&values).map_err(io::Error::other)?;
                }
                Format::Png => {
                    let pixels: Vec<u8> = self.cells.iter().flat_map(|cell| cell.rgba()).collect();
                    image::codecs::png::PngEncoder::new(file)
                        .write_image(&pixels, side, side, image::ExtendedColorType::Rgba8)
                        .map_err(io::Error::other)?;
                }
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
        check(cancel)?;
        publish_atomic_write(path, temporary).map_err(|e| e.to_string())
    }
}
