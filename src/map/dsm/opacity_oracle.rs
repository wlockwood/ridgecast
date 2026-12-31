// Frozen copy of the DSM tile renderer from before opacity moved to paint time. It bakes
// opacity into the pixels; tests compare `DsmTiles::render_tile` plus paint-time alpha
// against it. Keep it unchanged: it exists to catch drift in the live renderer.
use super::*;
const TILE_PIXELS: usize = 256;

pub use crate::display::DsmDrawMode;

/// Upper limit of the fixed clutter color scale, in meters.
///
/// Forty meters spans mature conifers and mid-rise buildings, which covers
/// essentially everything that matters for terrestrial links; taller structures
/// simply saturate at the top of the ramp.
const CLUTTER_SCALE_TOP_M: f64 = 40.0;

/// Blue-green-yellow-red ramp over `0..=1`, dark at the bottom so low clutter
/// stays visually quiet and tall obstructions stand out.
fn clutter_color(t: f64) -> (f64, f64, f64) {
    let t = t.clamp(0.0, 1.0);
    const STOPS: [(f64, f64, f64, f64); 5] = [
        (0.00, 40.0, 70.0, 110.0),
        (0.25, 40.0, 150.0, 160.0),
        (0.50, 90.0, 190.0, 90.0),
        (0.75, 230.0, 200.0, 70.0),
        (1.00, 220.0, 70.0, 50.0),
    ];
    for pair in STOPS.windows(2) {
        let (t0, r0, g0, b0) = pair[0];
        let (t1, r1, g1, b1) = pair[1];
        if t <= t1 {
            let f = if (t1 - t0).abs() < f64::EPSILON {
                0.0
            } else {
                (t - t0) / (t1 - t0)
            };
            return (r0 + (r1 - r0) * f, g0 + (g1 - g0) * f, b0 + (b1 - b0) * f);
        }
    }
    let last = STOPS[STOPS.len() - 1];
    (last.1, last.2, last.3)
}

/// Samples taken beyond each edge of the tile.
///
/// A hillshade is a derivative, so a pixel on the tile border needs neighbours
/// that live in the next tile. Clamping to the edge sample instead forces the
/// gradient to zero there, which draws a flat seam along every tile boundary.
/// Two rings cover the smoothing kernel as well as the gradient operator.
const SAMPLE_MARGIN: usize = 2;

fn sample_grid_size(zoom: u8) -> usize {
    match zoom {
        0..=7 => 32,
        8..=10 => 64,
        11..=12 => 128,
        _ => TILE_PIXELS,
    }
}

/// How many smoothing passes the height field gets before shading.
///
/// Zoomed out, one sample already spans many raster cells and averages the
/// speckle away on its own. Zoomed in, a single one-meter cell covers several
/// samples, so the height field arrives as a field of flat plateaus and the
/// gradient between them is a cliff; that needs more help.
fn smoothing_passes(zoom: u8) -> usize {
    match zoom {
        0..=12 => 1,
        _ => 2,
    }
}

/// Separable 1-2-1 blur over the height field, skipping gaps.
///
/// A cell with no data stays empty: smoothing must not invent surface where
/// none was measured, so this softens the interior without growing the extent.
/// Neighbours that are missing simply drop out of the weighted mean.
fn blur_heights(values: &[Option<f64>], stride: usize, passes: usize) -> Vec<Option<f64>> {
    let mut current = values.to_vec();
    let mut scratch = vec![None; values.len()];

    for _ in 0..passes {
        for axis in 0..2 {
            for row in 0..stride {
                for column in 0..stride {
                    let index = row * stride + column;
                    if current[index].is_none() {
                        scratch[index] = None;
                        continue;
                    }
                    let (mut sum, mut weight) = (0.0, 0.0);
                    for (offset, w) in [(-1_isize, 1.0), (0, 2.0), (1, 1.0)] {
                        let (nc, nr) = if axis == 0 {
                            (column as isize + offset, row as isize)
                        } else {
                            (column as isize, row as isize + offset)
                        };
                        if nc < 0 || nr < 0 || nc >= stride as isize || nr >= stride as isize {
                            continue;
                        }
                        if let Some(value) = current[nr as usize * stride + nc as usize] {
                            sum += value * w;
                            weight += w;
                        }
                    }
                    scratch[index] = if weight > 0.0 {
                        Some(sum / weight)
                    } else {
                        None
                    };
                }
            }
            std::mem::swap(&mut current, &mut scratch);
        }
    }
    current
}

/// Horn's 3x3 slope operator, the standard hillshade gradient.
///
/// It weights all eight neighbours rather than differencing the two opposite
/// ones. An isolated spurious return directly on the axis carries weight 2 of
/// 8 instead of the full 1 of 2, so it moves the slope half as far as it does
/// under a central difference, and a return on the diagonal carries an eighth
/// rather than being either ignored or counted whole. Missing neighbours fall
/// back to the center height, which flattens the estimate rather than tearing
/// it.
fn horn_gradient(
    heights: &[Option<f64>],
    stride: usize,
    column: usize,
    row: usize,
    dx: f64,
    dy: f64,
) -> (f64, f64) {
    let at = |c: usize, r: usize| heights[r * stride + c];
    let center = at(column, row).unwrap_or(0.0);
    let get = |c: usize, r: usize| at(c, r).unwrap_or(center);

    let (west, east) = (column - 1, column + 1);
    let (north, south) = (row - 1, row + 1);

    let nw = get(west, north);
    let n = get(column, north);
    let ne = get(east, north);
    let w = get(west, row);
    let e = get(east, row);
    let sw = get(west, south);
    let s = get(column, south);
    let se = get(east, south);

    let dz_dx = ((ne + 2.0 * e + se) - (nw + 2.0 * w + sw)) / (8.0 * dx);
    let dz_dy = ((nw + 2.0 * n + ne) - (sw + 2.0 * s + se)) / (8.0 * dy);
    (dz_dx, dz_dy)
}

/// Bilinear read of the illumination grid at a fractional sample position.
///
/// Nearest-neighbour upsampling is what makes a coarse grid look like tiles of
/// flat color. Interpolating illumination *before* it is quantised to a byte
/// also avoids banding that no amount of height smoothing would remove.
/// Corners with no data fall back to the nearest corner that has some, so the
/// boundary of the measured area stays where it is instead of feathering.
fn bilinear_illumination(shades: &[Option<f64>], size: usize, fx: f64, fy: f64) -> Option<f64> {
    let x0 = (fx.floor() as usize).min(size - 1);
    let y0 = (fy.floor() as usize).min(size - 1);
    let x1 = (x0 + 1).min(size - 1);
    let y1 = (y0 + 1).min(size - 1);
    let tx = fx - x0 as f64;
    let ty = fy - y0 as f64;

    let corners = [
        (shades[y0 * size + x0], (1.0 - tx) * (1.0 - ty)),
        (shades[y0 * size + x1], tx * (1.0 - ty)),
        (shades[y1 * size + x0], (1.0 - tx) * ty),
        (shades[y1 * size + x1], tx * ty),
    ];
    if corners.iter().all(|(value, _)| value.is_some()) {
        return Some(
            corners
                .iter()
                .map(|(value, weight)| value.unwrap_or(0.0) * weight)
                .sum(),
        );
    }
    corners
        .iter()
        .filter(|(value, _)| value.is_some())
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .and_then(|(value, _)| *value)
}

struct Legacy;
impl Legacy {
    fn render_tile(
        tile_id: TileId,
        opacity: f32,
        draw_mode: DsmDrawMode,
        version: Arc<AtomicUsize>,
        expected_version: usize,
    ) -> Option<ColorImage> {
        let (west, north) = DsmTiles::tile_to_lonlat(tile_id.x, tile_id.y, tile_id.zoom);
        let (east, south) = DsmTiles::tile_to_lonlat(tile_id.x + 1, tile_id.y + 1, tile_id.zoom);
        let overlays = itm_dsm::cached_overlays_for_bounds(GeoBounds {
            west,
            south,
            east,
            north,
        });
        let sample_size = sample_grid_size(tile_id.zoom);
        let lon_step = (east - west) / (sample_size - 1) as f64;
        let lat_step = (north - south) / (sample_size - 1) as f64;

        // Sampled with a margin so the gradient and the blur both have real
        // neighbours at the tile border rather than clamped copies.
        let stride = sample_size + 2 * SAMPLE_MARGIN;
        let mut heights = vec![None; stride * stride];
        let mut clutter = vec![None; stride * stride];
        let wants_clutter = draw_mode.colors_clutter();
        for gy in 0..stride {
            if gy % 8 == 0 && version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            let lat = north + (SAMPLE_MARGIN as f64 - gy as f64) * lat_step;
            for gx in 0..stride {
                let lon = west + (gx as f64 - SAMPLE_MARGIN as f64) * lon_step;
                heights[gy * stride + gx] = overlays
                    .iter()
                    .find_map(|overlay| overlay.dsm_elevation_m(lat, lon));
                if wants_clutter {
                    clutter[gy * stride + gx] = overlays
                        .iter()
                        .find_map(|overlay| overlay.diagnostic_obstruction_height_m(lat, lon));
                }
            }
        }
        let passes = smoothing_passes(tile_id.zoom);
        let heights = blur_heights(&heights, stride, passes);
        let clutter = if wants_clutter {
            blur_heights(&clutter, stride, passes)
        } else {
            clutter
        };

        // A stretched ramp needs the spread actually present before any pixel
        // is colored, so the whole tile shares one scale.
        let (clutter_low, clutter_high) = if matches!(
            draw_mode,
            DsmDrawMode::ClutterRelative | DsmDrawMode::ClutterXRay
        ) {
            let present: Vec<f64> = clutter.iter().filter_map(|value| *value).collect();
            let low = present.iter().cloned().fold(f64::MAX, f64::min);
            let high = present.iter().cloned().fold(f64::MIN, f64::max);
            if present.is_empty() || high - low < 1.0 {
                (0.0, CLUTTER_SCALE_TOP_M)
            } else {
                (low, high)
            }
        } else {
            (0.0, CLUTTER_SCALE_TOP_M)
        };

        let mid_lat = (north + south) * 0.5;
        let dx =
            crate::engine::terrain::haversine_distance_m(mid_lat, west, mid_lat, west + lon_step)
                .max(0.1);
        let dy =
            crate::engine::terrain::haversine_distance_m(mid_lat, west, mid_lat + lat_step, west)
                .max(0.1);
        let azimuth = 315.0_f64.to_radians();
        let altitude = 45.0_f64.to_radians();
        let light = (
            azimuth.sin() * altitude.cos(),
            azimuth.cos() * altitude.cos(),
            altitude.sin(),
        );

        // Illumination is kept as a float here and quantised only after the
        // upsample below, so the interpolation has full precision to work with.
        let mut shades = vec![None; sample_size * sample_size];
        let mut clutter_grid = vec![None; sample_size * sample_size];
        let clutter_span = (clutter_high - clutter_low).max(1e-6);
        for sy in 0..sample_size {
            for sx in 0..sample_size {
                let (gx, gy) = (sx + SAMPLE_MARGIN, sy + SAMPLE_MARGIN);
                if heights[gy * stride + gx].is_none() {
                    continue;
                }
                let (dz_dx, dz_dy) = horn_gradient(&heights, stride, gx, gy, dx, dy);
                let normal = (-dz_dx, -dz_dy, 1.0);
                let length = (normal.0 * normal.0 + normal.1 * normal.1 + 1.0).sqrt();
                let illumination = ((normal.0 * light.0 + normal.1 * light.1 + normal.2 * light.2)
                    / length)
                    .clamp(0.0, 1.0);
                shades[sy * sample_size + sx] = Some(illumination);
                if wants_clutter {
                    clutter_grid[sy * sample_size + sx] = clutter[gy * stride + gx]
                        .map(|height| ((height - clutter_low) / clutter_span).clamp(0.0, 1.0));
                }
            }
        }

        let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        let scale = (sample_size - 1) as f64 / (TILE_PIXELS - 1) as f64;
        let mut pixels = vec![egui::Color32::TRANSPARENT; TILE_PIXELS * TILE_PIXELS];
        for py in 0..TILE_PIXELS {
            if py % 32 == 0 && version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            let fy = py as f64 * scale;
            for px in 0..TILE_PIXELS {
                let fx = px as f64 * scale;
                let Some(illumination) = bilinear_illumination(&shades, sample_size, fx, fy) else {
                    continue;
                };
                let color = if draw_mode.colors_clutter() {
                    let Some(t) = bilinear_illumination(&clutter_grid, sample_size, fx, fy) else {
                        continue;
                    };
                    if draw_mode.shaded() {
                        // Relief is applied multiplicatively so the hue still
                        // reads as a height while the surface keeps its shape.
                        let (r, g, b) = clutter_color(t);
                        let lit = 0.55 + 0.75 * illumination;
                        (r * lit, g * lit, b * lit)
                    } else {
                        let gray = 30.0 + 225.0 * t;
                        (gray, gray, gray)
                    }
                } else {
                    let shade = 45.0 + 210.0 * illumination;
                    ((shade - 8.0).max(0.0), (shade - 3.0).max(0.0), shade)
                };
                pixels[py * TILE_PIXELS + px] = egui::Color32::from_rgba_unmultiplied(
                    color.0.round().clamp(0.0, 255.0) as u8,
                    color.1.round().clamp(0.0, 255.0) as u8,
                    color.2.round().clamp(0.0, 255.0) as u8,
                    alpha,
                );
            }
        }
        Some(ColorImage::new([TILE_PIXELS, TILE_PIXELS], pixels))
    }
}
pub(super) fn render(
    tile: TileId,
    opacity: f32,
    mode: DsmDrawMode,
    version: Arc<AtomicUsize>,
    expected: usize,
) -> Option<ColorImage> {
    Legacy::render_tile(tile, opacity, mode, version, expected)
}
