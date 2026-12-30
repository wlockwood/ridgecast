use super::*;
/// Frozen copy of the pre-opacity-cache `render_tile` that bakes user opacity into each pixel's
/// alpha. Tests compare the live content-plus-recolor path against it; do not "fix" or tidy it.
pub(super) struct Legacy;
impl Legacy {
    pub(super) fn render_tile(
        tile_id: TileId,
        options: SrtmRenderOptions,
        data: TerrainRenderData,
        version: Arc<AtomicUsize>,
        expected_version: usize,
    ) -> Option<ColorImage> {
        // Step 1: Calculate the geographic bounding box constraints for this specific tile.
        // This maps the 256x256 pixel grid to real-world latitude and longitude bounds.
        let (lon_min, lat_max) = SrtmTiles::tile_to_lonlat(tile_id.x, tile_id.y, tile_id.zoom);
        let (lon_max, lat_min) =
            SrtmTiles::tile_to_lonlat(tile_id.x + 1, tile_id.y + 1, tile_id.zoom);

        let width = TERRAIN_TILE_PIXELS;
        let height = TERRAIN_TILE_PIXELS;
        let mut pixels = vec![egui::Color32::TRANSPARENT; width * height];

        let bounds = crate::engine::terrain::RasterBounds {
            west: lon_min,
            east: lon_max,
            south: lat_min,
            north: lat_max,
        };
        let water = crate::map::water::WaterMask::global().rasterize(
            bounds,
            width,
            height,
            &version,
            expected_version,
        )?;
        let mut land_cover_tiles = Vec::new();
        if let Some(manager) = &data.land_cover {
            // Snapshot decoded tiles; no disk reads, decoding, or downloads.
            for lat in lat_min.floor() as i32..=lat_max.floor() as i32 {
                if version.load(Ordering::Relaxed) != expected_version {
                    return None;
                }
                for lon in lon_min.floor() as i32..=lon_max.floor() as i32 {
                    if let Some(tile) =
                        manager.loaded_tile_for_point(lat as f64 + 0.5, lon as f64 + 0.5)
                    {
                        land_cover_tiles.push(tile);
                    }
                }
            }
        }

        let water_mask = SrtmTiles::compute_water_mask(
            bounds,
            (width, height),
            &water,
            &land_cover_tiles,
            &version,
            expected_version,
        )?;

        let sample_size = terrain_sample_grid_size(tile_id.zoom);
        let mut samples = vec![0.0f64; sample_size * sample_size];

        // Step 2: Sample a zoom-appropriate grid. At state and continental
        // scales, one screen pixel covers far more ground than the source
        // terrain resolution, so a full 256x256 terrain lookup is wasted work.
        for sy in 0..sample_size {
            if sy % 8 == 0 && version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            let y_fraction = sy as f64 / (sample_size - 1) as f64;
            let lat = crate::map::mercator_latitude(bounds, y_fraction);
            for sx in 0..sample_size {
                let x_fraction = sx as f64 / (sample_size - 1) as f64;
                let lon = lon_min + (lon_max - lon_min) * x_fraction;
                // Cache-only: the overlay renders from terrain already loaded
                // by the prefetcher/calculations, and must never itself queue
                // downloads for the visible area (a zoomed-out view would
                // otherwise request thousands of tiles). The terrain-data
                // version watcher re-renders these tiles as new data arrives.
                samples[sy * sample_size + sx] = data.terrain.get_elevation_cached_only(lat, lon);
            }
        }

        // Bilinear expansion keeps low-zoom terrain smooth while reducing
        // terrain-cache lookups by up to 64x.
        let mut elevations = vec![0.0f64; width * height];
        for py in 0..height {
            let sample_y = py as f64 / (height - 1) as f64 * (sample_size - 1) as f64;
            let y0 = sample_y.floor() as usize;
            let y1 = (y0 + 1).min(sample_size - 1);
            let fy = sample_y - y0 as f64;
            for px in 0..width {
                let sample_x = px as f64 / (width - 1) as f64 * (sample_size - 1) as f64;
                let x0 = sample_x.floor() as usize;
                let x1 = (x0 + 1).min(sample_size - 1);
                let fx = sample_x - x0 as f64;
                let top = samples[y0 * sample_size + x0] * (1.0 - fx)
                    + samples[y0 * sample_size + x1] * fx;
                let bottom = samples[y1 * sample_size + x0] * (1.0 - fx)
                    + samples[y1 * sample_size + x1] * fx;
                elevations[py * width + px] = top * (1.0 - fy) + bottom * fy;
            }
        }

        // Step 3: Convert the light azimuth (angle from North) into a 2D vector for dot-product shading.
        let azimuth_rad = options.light_azimuth_deg.to_radians();
        let light_dx = azimuth_rad.sin();
        let light_dy = -azimuth_rad.cos(); // North is 0, so negative Y points North in screen space.

        let range = options.top_elevation_m - options.bottom_elevation_m;
        let contour_intervals = contour_intervals(&options);
        let row_pixel_m: Vec<f64> = (0..height)
            .map(|py| {
                let lat = crate::map::mercator_latitude(bounds, py as f64 / (height - 1) as f64);
                tile_pixel_metres(tile_id.zoom, lat)
            })
            .collect();

        // Step 4: Calculate slopes, shadows, and pixel colors.
        for py in 0..height {
            if py % 32 == 0 && version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            for px in 0..width {
                let idx = py * width + px;
                let w = water_mask[idx];
                if w >= 0.999 {
                    continue;
                }

                let land_fraction = if w <= 0.001 {
                    1.0
                } else {
                    let u = (1.0 - w).clamp(0.0, 1.0);
                    (u * u * (3.0 - 2.0 * u)) as f64
                };
                let land_coverage = (land_fraction * 255.0).round() as u8;
                if land_coverage == 0 {
                    continue;
                }

                let base_alpha = (options.opacity * 255.0) as u8;
                let pixel_alpha = if land_coverage == 255 {
                    base_alpha
                } else {
                    ((base_alpha as u16 * land_coverage as u16 + 127) / 255) as u8
                };
                if pixel_alpha == 0 {
                    continue;
                }

                let e = elevations[idx];

                let px_prev = px.saturating_sub(1);
                let px_next = (px + 1).min(width - 1);
                let py_prev = py.saturating_sub(1);
                let py_next = (py + 1).min(height - 1);

                // Calculate slope (shading) using a central difference method to find local gradients.
                let dx = (elevations[py * width + px_next] - elevations[py * width + px_prev])
                    / ((px_next - px_prev) as f64);
                let dy = (elevations[py_next * width + px] - elevations[py_prev * width + px])
                    / ((py_next - py_prev) as f64);

                // Shading follows the live shader (shared function); the oracle only freezes
                // how opacity is baked into alpha.
                let facing_slope = -(dx * light_dx + dy * light_dy) / row_pixel_m[py];
                let shade =
                    terrain_shade(facing_slope, options.contrast_pct, options.brightness_pct);

                // Normalize the elevation within the user-defined limits.
                let norm_e = ((e - options.bottom_elevation_m) / range.max(1.0)).clamp(0.0, 1.0);

                // Image Blending Math (Multiply vs Overlay):
                // We use `from_rgba_unmultiplied` here because egui natively utilizes pre-multiplied alpha
                // in its rendering pipeline.
                // - A "Multiply" blend inherently happens when egui pre-multiplies RGB by Alpha (RGB * A).
                // - An "Overlay" composite is achieved when the map renderer (Walkers) layers this texture
                //   on top of the base OSM map. By supplying an opacity < 1.0, Walkers will blend our
                //   pre-multiplied texture over the background, resulting in a smooth translucent overlay effect.
                let color = match options.draw_mode {
                    SrtmDrawMode::GrayScaledSlope => {
                        let c = (shade * 255.0) as u8;
                        egui::Color32::from_rgba_unmultiplied(c, c, c, 255)
                    }
                    SrtmDrawMode::ColoredSlopeAbsolute | SrtmDrawMode::ColoredSlopeRelative => {
                        let colors = [
                            [0.0, 0.0, 255.0],     // Blue
                            [0.0, 255.0, 0.0],     // Green
                            [255.0, 255.0, 0.0],   // Yellow
                            [210.0, 180.0, 140.0], // Tan
                            [139.0, 69.0, 19.0],   // Brown
                            [255.0, 255.0, 255.0], // White
                        ];
                        let stops = colors.len() - 1;
                        let scaled = norm_e * (stops as f64);
                        let index = (scaled.floor() as usize).min(stops - 1);
                        let fract = scaled - index as f64;

                        let c1 = colors[index];
                        let c2 = colors[index + 1];

                        let r = (c1[0] + (c2[0] - c1[0]) * fract) * shade;
                        let g = (c1[1] + (c2[1] - c1[1]) * fract) * shade;
                        let b = (c1[2] + (c2[2] - c1[2]) * fract) * shade;

                        egui::Color32::from_rgba_unmultiplied(r as u8, g as u8, b as u8, 255)
                    }
                    SrtmDrawMode::XRay => {
                        let c = (norm_e * 255.0) as u8;
                        egui::Color32::from_rgba_unmultiplied(c, c, c, 255)
                    }
                    SrtmDrawMode::XRayInverted => {
                        let c = ((1.0 - norm_e) * 255.0) as u8;
                        egui::Color32::from_rgba_unmultiplied(c, c, c, 255)
                    }
                    SrtmDrawMode::Rainbow => {
                        let hue = norm_e;
                        let rgba = egui::ecolor::Hsva::new(hue as f32, 0.9, 0.9, 1.0)
                            .to_rgba_unmultiplied();
                        egui::Color32::from_rgba_unmultiplied(
                            (rgba[0] * 255.) as u8,
                            (rgba[1] * 255.) as u8,
                            (rgba[2] * 255.) as u8,
                            255,
                        )
                    }
                };

                // Contour geometry is shared with the live renderer; this
                // oracle only freezes how opacity is applied. Colors above are
                // opaque so contours darken them before opacity is applied.
                let color = apply_contour(color, contour_coverage(e, dx, dy, &contour_intervals));
                pixels[idx] = egui::Color32::from_rgba_unmultiplied(
                    color.r(),
                    color.g(),
                    color.b(),
                    pixel_alpha,
                );
            }
        }

        Some(ColorImage::new([width, height], pixels))
    }
}
