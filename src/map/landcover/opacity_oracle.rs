// Frozen copy of the land-cover tile renderer as it was before opacity moved to paint
// time; tests compare the live renderer against it. Keep it unchanged.
use super::*;
pub(super) struct Legacy;
impl Legacy {
    pub(super) fn render_tile(
        tile_id: TileId,
        lcm: Arc<LandCoverManager>,
        opacity: f32,
        version: Arc<AtomicUsize>,
        expected_version: usize,
    ) -> Option<ColorImage> {
        let (lon_min, lat_max) = LandCoverTiles::tile_to_lonlat(tile_id.x, tile_id.y, tile_id.zoom);
        let (lon_max, lat_min) =
            LandCoverTiles::tile_to_lonlat(tile_id.x + 1, tile_id.y + 1, tile_id.zoom);

        // Snapshot every decoded one-degree tile intersecting this map tile.
        // Map rendering never starts downloads; those remain explicit user/data
        // operations. Corner-only probing misses tiles wholly inside a low-zoom
        // Web Mercator tile.
        let mut cached_lc_tiles = Vec::new();
        for lat in lat_min.floor() as i32..=lat_max.floor() as i32 {
            for lon in lon_min.floor() as i32..=lon_max.floor() as i32 {
                if let Some(tile) = lcm.loaded_tile_for_point(lat as f64 + 0.5, lon as f64 + 0.5)
                    && !cached_lc_tiles
                        .iter()
                        .any(|cached: &Arc<_>| Arc::ptr_eq(cached, &tile))
                {
                    cached_lc_tiles.push(tile);
                }
            }
        }

        let width = LAND_COVER_TILE_PIXELS;
        let height = LAND_COVER_TILE_PIXELS;
        let mut pixels = vec![egui::Color32::TRANSPARENT; width * height];
        let sample_size = land_cover_sample_grid_size(tile_id.zoom);
        let mut samples = vec![0u8; sample_size * sample_size];

        let bounds = crate::engine::terrain::RasterBounds {
            north: lat_max,
            south: lat_min,
            west: lon_min,
            east: lon_max,
        };

        for sy in 0..sample_size {
            if sy % 8 == 0 && version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            let lat = crate::map::mercator_latitude(bounds, sy as f64 / (sample_size - 1) as f64);
            for sx in 0..sample_size {
                let lon = lon_min + (lon_max - lon_min) * (sx as f64 / (sample_size - 1) as f64);
                let mut class_val = 0;
                for tile in &cached_lc_tiles {
                    if tile.contains(lat, lon) {
                        class_val = tile.get_pixel(lat, lon);
                        break;
                    }
                }
                samples[sy * sample_size + sx] = class_val;
            }
        }

        // Land-cover classes are categorical, so nearest-neighbor expansion
        // preserves class boundaries while reducing low-zoom lookups by up to 64x.
        for py in 0..height {
            if py % 32 == 0 && version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            let sy = py * (sample_size - 1) / (height - 1);
            for px in 0..width {
                let sx = px * (sample_size - 1) / (width - 1);
                let class_val = samples[sy * sample_size + sx];
                let class = LandCoverClass::from_value(class_val);
                let color = class.color();

                // Draw as a transparent overlay
                if class != LandCoverClass::NoData {
                    pixels[py * width + px] = egui::Color32::from_rgba_unmultiplied(
                        color[0],
                        color[1],
                        color[2],
                        (opacity.clamp(0.0, 1.0) * 255.0).round() as u8,
                    );
                }
            }
        }

        Some(ColorImage::new([width, height], pixels))
    }
}
