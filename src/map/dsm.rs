//! Cache-only hillshade rendering for ITM DSM blob and link-corridor inputs.

use crate::engine::itm_dsm::{self, GeoBounds};
use egui::{ColorImage, Context};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use walkers::{TileId, TilePiece, Tiles, sources::Attribution};

const TILE_PIXELS: usize = 256;

mod relative_scale;
use relative_scale::{ClutterRange, RelativeScale};

#[cfg(test)]
mod relative_scale_tests;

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
const THIN_SPLAT_CORE_RADIUS_PX: f64 = 0.28;
const THIN_SPLAT_OUTER_RADIUS_PX: f64 = 0.90;

fn mercator_y(lat_deg: f64) -> f64 {
    lat_deg
        .clamp(-85.05112878, 85.05112878)
        .to_radians()
        .tan()
        .asinh()
}

fn mercator_fraction(north_deg: f64, south_deg: f64, lat_deg: f64) -> f64 {
    let north = mercator_y(north_deg);
    let south = mercator_y(south_deg);
    let denom = south - north;
    if denom.abs() < 1e-15 {
        0.0
    } else {
        (mercator_y(lat_deg) - north) / denom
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

/// Composited samples shared by the viewport reduction and the tile shader.
#[derive(Default)]
struct SampledTile {
    heights: Vec<Option<f64>>,
    clutter: Vec<Option<f64>>,
    coverage: Vec<f32>,
    dx: f64,
    dy: f64,
}

impl SampledTile {
    fn visible_range(&self, tile: TileId, bounds: Option<GeoBounds>) -> ClutterRange {
        let mut range = ClutterRange::empty();
        if self.heights.is_empty() {
            return range;
        }
        let (west, north) = DsmTiles::tile_to_lonlat(tile.x, tile.y, tile.zoom);
        let (east, south) = DsmTiles::tile_to_lonlat(tile.x + 1, tile.y + 1, tile.zoom);
        let tile_bounds = crate::engine::terrain::RasterBounds {
            west,
            east,
            north,
            south,
        };
        let stride = TILE_PIXELS + 2 * SAMPLE_MARGIN;
        for py in 0..TILE_PIXELS {
            let lat = crate::map::mercator_latitude(tile_bounds, py as f64 / 255.0);
            if bounds.is_some_and(|bounds| lat < bounds.south || lat > bounds.north) {
                continue;
            }
            for px in 0..TILE_PIXELS {
                let lon = west + (east - west) * px as f64 / 255.0;
                if bounds.is_some_and(|bounds| {
                    if bounds.west <= bounds.east {
                        lon < bounds.west || lon > bounds.east
                    } else {
                        lon < bounds.west && lon > bounds.east
                    }
                }) {
                    continue;
                }
                let index = (py + SAMPLE_MARGIN) * stride + px + SAMPLE_MARGIN;
                if self.heights[index].is_some()
                    && self.coverage[index] >= 0.5 / 255.0
                    && let Some(height) = self.clutter[index]
                {
                    range.include(height);
                }
            }
        }
        range
    }
}

/// Cache-only LiDAR rendering. Sampling, viewport range reduction and shading
/// run on background workers; UI methods only update metadata and painted tiles.
pub struct DsmTiles {
    opacity: f32,
    draw_mode: DsmDrawMode,
    data_revision: u64,
    local_revision: u64,
    settings: Arc<crate::engine::propagation::PropagationSettings>,
    relative_scale: RelativeScale,
    tiles: super::opacity_tiles::OpacityTiles,
}

impl DsmTiles {
    pub fn new(egui_ctx: Context) -> Self {
        #[cfg(not(test))]
        {
            let ctx = egui_ctx.clone();
            itm_dsm::initialize_cache_index_async(move || ctx.request_repaint());
        }
        #[cfg(test)]
        {
            itm_dsm::initialize_cache_index();
        }
        Self {
            opacity: 0.65,
            draw_mode: DsmDrawMode::default(),
            data_revision: itm_dsm::data_revision(),
            local_revision: crate::engine::local_raster::SURFACE_RASTERS.revision(),
            settings: Arc::new(crate::engine::propagation::settings()),
            relative_scale: RelativeScale::new(egui_ctx.clone()),
            tiles: super::opacity_tiles::OpacityTiles::new(egui_ctx, 2),
        }
    }

    /// Capture selection metadata; workers retain decoded registered surfaces
    /// through the existing cache-only source lookup.
    pub fn set_sources(&mut self, settings: &crate::engine::propagation::PropagationSettings) {
        if self.settings.itm_dsm.local_surfaces != settings.itm_dsm.local_surfaces {
            self.settings = Arc::new(settings.clone());
            self.relative_scale.invalidate();
            self.tiles.invalidate_content();
        }
    }

    pub fn multiply_callback(
        &self,
        tile_id: TileId,
        rect: egui::Rect,
        opacity: f32,
    ) -> Option<egui::PaintCallback> {
        self.tiles.multiply_callback(tile_id, rect, opacity)
    }

    pub fn multiply_callback_uv(
        &self,
        tile_id: TileId,
        rect: egui::Rect,
        uv: egui::Rect,
        opacity: f32,
    ) -> Option<egui::PaintCallback> {
        self.tiles.multiply_callback_uv(tile_id, rect, uv, opacity)
    }

    /// North-west corner of Web Mercator tile `(x, y, zoom)`, returned as `(lon, lat)` in
    /// degrees. Note the order: longitude first, despite the name.
    fn tile_to_lonlat(x: u32, y: u32, zoom: u8) -> (f64, f64) {
        let n = 2.0_f64.powi(zoom as i32);
        let lon = x as f64 / n * 360.0 - 180.0;
        let lat = (std::f64::consts::PI * (1.0 - 2.0 * y as f64 / n))
            .sinh()
            .atan()
            .to_degrees();
        (lon, lat)
    }

    /// Renders one 256x256 tile on a worker thread, reading only cached surfaces.
    ///
    /// Returns `None` if `version` no longer equals `expected_version` (the tile was
    /// superseded), checked periodically so stale work stops early. Pixels outside any
    /// surface stay transparent. Renders at full tile resolution in Web Mercator coordinates,
    /// projecting thin link strips with phase-aligned anti-aliased splats so narrow corridors
    /// remain continuous across all zoom levels.
    fn sample_tile(
        tile_id: TileId,
        draw_mode: DsmDrawMode,
        version: Arc<AtomicUsize>,
        expected_version: usize,
        settings: &crate::engine::propagation::PropagationSettings,
    ) -> Option<SampledTile> {
        let (west, north) = Self::tile_to_lonlat(tile_id.x, tile_id.y, tile_id.zoom);
        let (east, south) = Self::tile_to_lonlat(tile_id.x + 1, tile_id.y + 1, tile_id.zoom);
        let tile_bounds = crate::engine::terrain::RasterBounds {
            west,
            east,
            north,
            south,
        };
        let margin_frac = SAMPLE_MARGIN as f64 / (TILE_PIXELS - 1) as f64;
        let padded_bounds = GeoBounds {
            west: west - (east - west) * margin_frac,
            south: crate::map::mercator_latitude(tile_bounds, 1.0 + margin_frac),
            east: east + (east - west) * margin_frac,
            north: crate::map::mercator_latitude(tile_bounds, -margin_frac),
        };
        let overlays = itm_dsm::load_cached_display_overlays_for_bounds_with_settings(
            padded_bounds,
            settings,
            || version.load(Ordering::Relaxed) == expected_version,
        )?;
        if overlays.is_empty() {
            return Some(SampledTile::default());
        }

        let stride = TILE_PIXELS + 2 * SAMPLE_MARGIN;
        let lon_step = (east - west) / (TILE_PIXELS - 1) as f64;
        let mut lats = Vec::with_capacity(stride);
        let mut lons = Vec::with_capacity(stride);
        for g in 0..stride {
            let offset = g as f64 - SAMPLE_MARGIN as f64;
            lons.push(west + offset * lon_step);
            lats.push(crate::map::mercator_latitude(
                tile_bounds,
                offset / (TILE_PIXELS - 1) as f64,
            ));
        }

        let wants_clutter = draw_mode.colors_clutter();
        #[cfg(test)]
        for _ in 0..stride {
            crate::map::opacity_test_support::sampled("dsm", tile_id, stride);
            if wants_clutter {
                crate::map::opacity_test_support::sampled("dsm_clutter", tile_id, stride);
            }
        }

        let mid_lat = (north + south) * 0.5;
        let lat_step = (north - south) / (TILE_PIXELS - 1) as f64;
        let dx =
            crate::engine::terrain::haversine_distance_m(mid_lat, west, mid_lat, west + lon_step)
                .max(0.1);
        let dy =
            crate::engine::terrain::haversine_distance_m(mid_lat, west, mid_lat + lat_step, west)
                .max(0.1);
        let pixel_m = dx.max(dy);

        let grid_len = stride * stride;
        let mut committed_dsm = vec![0.0_f64; grid_len];
        let mut committed_clutter = vec![0.0_f64; grid_len];
        let mut committed_cov = vec![0.0_f32; grid_len];

        let mut cur_dsm_w = vec![0.0_f64; grid_len];
        let mut cur_clutter_w = vec![0.0_f64; grid_len];
        let mut cur_w = vec![0.0_f64; grid_len];
        let mut cur_cov = vec![0.0_f32; grid_len];
        let mut touched: Vec<usize> = Vec::new();

        let merc_north = mercator_y(north);
        let inv_merc_span = {
            let denom = mercator_y(south) - merc_north;
            if denom.abs() < 1e-15 {
                0.0
            } else {
                denom.recip()
            }
        };
        let bounds_to_grid = |bounds: GeoBounds| -> (usize, usize, usize, usize) {
            let (gx0, gx1) = if bounds.east < bounds.west || bounds.east - bounds.west >= 180.0 {
                (0, stride - 1)
            } else {
                let x0 =
                    ((bounds.west - west) / lon_step + SAMPLE_MARGIN as f64).floor() as isize - 1;
                let x1 =
                    ((bounds.east - west) / lon_step + SAMPLE_MARGIN as f64).ceil() as isize + 1;
                if x1 < 0 || x0 >= stride as isize {
                    return (1, 0, 1, 0);
                }
                (x0.max(0) as usize, x1.min(stride as isize - 1) as usize)
            };
            let y0 = (mercator_fraction(north, south, bounds.north) * (TILE_PIXELS - 1) as f64
                + SAMPLE_MARGIN as f64)
                .floor() as isize
                - 1;
            let y1 = (mercator_fraction(north, south, bounds.south) * (TILE_PIXELS - 1) as f64
                + SAMPLE_MARGIN as f64)
                .ceil() as isize
                + 1;
            if y1 < 0 || y0 >= stride as isize {
                return (1, 0, 1, 0);
            }
            (
                gx0,
                gx1,
                y0.max(0) as usize,
                y1.min(stride as isize - 1) as usize,
            )
        };

        for overlay in overlays.iter().flat_map(|overlay| overlay.display_layers()) {
            if version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            let (gx0, gx1, gy0, gy1) = bounds_to_grid(overlay.bounds());
            if gx0 <= gx1 && gy0 <= gy1 {
                let mut sample_region =
                    |sample: &dyn Fn(f64, f64) -> Option<(f64, Option<f64>)>| -> bool {
                        for (gy, &lat) in (gy0..=gy1).zip(&lats[gy0..=gy1]) {
                            if gy % 16 == 0 && version.load(Ordering::Relaxed) != expected_version {
                                return false;
                            }
                            for (gx, &lon) in (gx0..=gx1).zip(&lons[gx0..=gx1]) {
                                let idx = gy * stride + gx;
                                if committed_cov[idx] >= 1.0 {
                                    continue;
                                }
                                if let Some((dsm, clut)) = sample(lat, lon) {
                                    let rem = (1.0 - committed_cov[idx]).max(0.0);
                                    committed_dsm[idx] += dsm * f64::from(rem);
                                    if wants_clutter {
                                        committed_clutter[idx] +=
                                            clut.unwrap_or(0.0) * f64::from(rem);
                                    }
                                    committed_cov[idx] = 1.0;
                                }
                            }
                        }
                        true
                    };

                if overlay.has_local_surfaces()
                    && !sample_region(&|lat, lon| overlay.local_dsm_and_clutter_m(lat, lon))
                {
                    return None;
                }
                if let Some(native) = overlay.broad_native_surface_if_needed(pixel_m)
                    && !sample_region(&|lat, lon| {
                        native.broad_native_dsm_and_clutter_m(lat, lon, pixel_m)
                    })
                {
                    return None;
                }
            }

            overlay.visit_thin_raster_bins(padded_bounds, pixel_m, |lat, lon, dsm, clutter_val| {
                let fx = (lon - west) / lon_step + SAMPLE_MARGIN as f64;
                let fy = (mercator_y(lat) - merc_north) * inv_merc_span * (TILE_PIXELS - 1) as f64
                    + SAMPLE_MARGIN as f64;
                let rx0 = (fx - THIN_SPLAT_OUTER_RADIUS_PX).ceil().max(0.0) as usize;
                let rx1 = (fx + THIN_SPLAT_OUTER_RADIUS_PX)
                    .floor()
                    .min((stride - 1) as f64) as isize;
                let ry0 = (fy - THIN_SPLAT_OUTER_RADIUS_PX).ceil().max(0.0) as usize;
                let ry1 = (fy + THIN_SPLAT_OUTER_RADIUS_PX)
                    .floor()
                    .min((stride - 1) as f64) as isize;
                if rx1 < rx0 as isize || ry1 < ry0 as isize {
                    return;
                }
                for gy in ry0..=ry1 as usize {
                    let dy_px = gy as f64 - fy;
                    for gx in rx0..=rx1 as usize {
                        let dist = (gx as f64 - fx).hypot(dy_px);
                        if dist >= THIN_SPLAT_OUTER_RADIUS_PX {
                            continue;
                        }
                        let idx = gy * stride + gx;
                        if committed_cov[idx] >= 1.0 {
                            continue;
                        }
                        let cov = if dist <= THIN_SPLAT_CORE_RADIUS_PX {
                            1.0
                        } else {
                            let t = (dist - THIN_SPLAT_CORE_RADIUS_PX)
                                / (THIN_SPLAT_OUTER_RADIUS_PX - THIN_SPLAT_CORE_RADIUS_PX);
                            1.0 - t * t * (3.0 - 2.0 * t)
                        };
                        let w = (1.0 - dist / THIN_SPLAT_OUTER_RADIUS_PX).max(1e-4);
                        if cur_w[idx] == 0.0 {
                            touched.push(idx);
                        }
                        cur_dsm_w[idx] += w * dsm;
                        if wants_clutter {
                            cur_clutter_w[idx] += w * clutter_val;
                        }
                        cur_w[idx] += w;
                        if (cov as f32) > cur_cov[idx] {
                            cur_cov[idx] = cov as f32;
                        }
                    }
                }
            });
            for &idx in &touched {
                let w = cur_w[idx];
                if w > 0.0 {
                    let rem = (1.0 - committed_cov[idx]).max(0.0);
                    let contrib = rem * cur_cov[idx];
                    committed_dsm[idx] += (cur_dsm_w[idx] / w) * f64::from(contrib);
                    if wants_clutter {
                        committed_clutter[idx] += (cur_clutter_w[idx] / w) * f64::from(contrib);
                    }
                    committed_cov[idx] = (committed_cov[idx] + contrib).min(1.0);
                }
                cur_dsm_w[idx] = 0.0;
                cur_clutter_w[idx] = 0.0;
                cur_w[idx] = 0.0;
                cur_cov[idx] = 0.0;
            }
            touched.clear();
        }

        let mut heights = vec![None; grid_len];
        let mut clutter = vec![None; grid_len];
        for idx in 0..grid_len {
            let cov = committed_cov[idx];
            if cov > 0.0 {
                let inv_cov = f64::from(cov).recip();
                heights[idx] = Some(committed_dsm[idx] * inv_cov);
                if wants_clutter {
                    clutter[idx] = Some(committed_clutter[idx] * inv_cov);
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

        Some(SampledTile {
            heights,
            clutter,
            coverage: committed_cov,
            dx,
            dy,
        })
    }

    pub(crate) fn render_tile(
        tile_id: TileId,
        opacity: f32,
        draw_mode: DsmDrawMode,
        version: Arc<AtomicUsize>,
        expected_version: usize,
        settings: &crate::engine::propagation::PropagationSettings,
    ) -> Option<ColorImage> {
        let samples = Self::sample_tile(
            tile_id,
            draw_mode,
            version.clone(),
            expected_version,
            settings,
        )?;
        // A standalone renderer invocation treats its single tile as the view.
        let scale = if draw_mode.uses_relative_scale() {
            samples.visible_range(tile_id, None).normalized()
        } else {
            ClutterRange::default()
        };
        Self::shade_tile(
            samples,
            opacity,
            draw_mode,
            scale,
            version,
            expected_version,
        )
    }

    fn shade_tile(
        samples: SampledTile,
        opacity: f32,
        draw_mode: DsmDrawMode,
        scale: ClutterRange,
        version: Arc<AtomicUsize>,
        expected_version: usize,
    ) -> Option<ColorImage> {
        if version.load(Ordering::Relaxed) != expected_version {
            return None;
        }
        if samples.heights.is_empty() {
            return Some(ColorImage::new(
                [TILE_PIXELS, TILE_PIXELS],
                vec![egui::Color32::TRANSPARENT; TILE_PIXELS * TILE_PIXELS],
            ));
        }
        let SampledTile {
            heights,
            clutter,
            coverage: committed_cov,
            dx,
            dy,
        } = samples;
        let stride = TILE_PIXELS + 2 * SAMPLE_MARGIN;
        let wants_clutter = draw_mode.colors_clutter();
        let clutter_low = scale.low;
        let clutter_high = scale.high;

        // Conventional cartographic light: from the north-west (315 degrees), 45 degrees up,
        // so ridges read as raised rather than inverted.
        let azimuth = 315.0_f64.to_radians();
        let altitude = 45.0_f64.to_radians();
        let light = (
            azimuth.sin() * altitude.cos(),
            azimuth.cos() * altitude.cos(),
            altitude.sin(),
        );

        let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u16;
        let clutter_span = (clutter_high - clutter_low).max(1e-6);
        let mut pixels = vec![egui::Color32::TRANSPARENT; TILE_PIXELS * TILE_PIXELS];
        for py in 0..TILE_PIXELS {
            if py % 32 == 0 && version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            let gy = py + SAMPLE_MARGIN;
            for px in 0..TILE_PIXELS {
                let gx = px + SAMPLE_MARGIN;
                let idx = gy * stride + gx;
                if heights[idx].is_none() {
                    continue;
                }
                let cov_byte = (committed_cov[idx].clamp(0.0, 1.0) * 255.0).round() as u16;
                let pixel_alpha = ((alpha * cov_byte + 127) / 255) as u8;
                if pixel_alpha == 0 {
                    continue;
                }
                let (dz_dx, dz_dy) = horn_gradient(&heights, stride, gx, gy, dx, dy);
                let normal = (-dz_dx, -dz_dy, 1.0);
                let length = (normal.0 * normal.0 + normal.1 * normal.1 + 1.0).sqrt();
                let illumination = ((normal.0 * light.0 + normal.1 * light.1 + normal.2 * light.2)
                    / length)
                    .clamp(0.0, 1.0);
                let color = if wants_clutter {
                    let Some(clutter_height) = clutter[idx] else {
                        continue;
                    };
                    let t = ((clutter_height - clutter_low) / clutter_span).clamp(0.0, 1.0);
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
                    pixel_alpha,
                );
            }
        }
        Some(ColorImage::new([TILE_PIXELS, TILE_PIXELS], pixels))
    }

    pub fn set_draw_mode(&mut self, draw_mode: DsmDrawMode) {
        if self.draw_mode != draw_mode {
            self.draw_mode = draw_mode;
            self.relative_scale.invalidate();
            self.tiles.invalidate_content();
        }
    }

    pub fn set_opacity(&mut self, opacity: f32) {
        let opacity = opacity.clamp(0.0, 1.0);
        if (self.opacity - opacity).abs() > f32::EPSILON {
            self.opacity = opacity;
            self.tiles.invalidate_paint();
        }
    }

    pub fn set_viewport_bounds(&mut self, bounds: GeoBounds) {
        self.relative_scale.set_bounds(bounds);
    }

    fn update_relative_scale(&mut self) {
        if self
            .relative_scale
            .update(self.draw_mode, &self.settings, self.tiles.pool.as_ref())
        {
            // Commit one scale for the entire view. Old-scale textures and
            // previous-zoom fallbacks cannot mix with newly colored tiles.
            self.tiles.invalidate_content();
        }
    }

    /// Call once per map frame, before requesting tile pieces. A completed
    /// viewport scale is committed here so drawing cannot mix two scales.
    pub fn set_visible_tiles(&mut self, visible_tiles: HashSet<TileId>) {
        self.set_viewport_tiles(visible_tiles, HashSet::new());
    }

    /// As [`Self::set_visible_tiles`], plus a ring of `prefetch_tiles` just outside the view
    /// that [`Self::prefetch_tile`] may build ahead of need. The relative colour scale is
    /// still taken from the visible tiles alone.
    pub fn set_viewport_tiles(
        &mut self,
        visible_tiles: HashSet<TileId>,
        prefetch_tiles: HashSet<TileId>,
    ) {
        // Rendering restores disk surfaces itself. RAM residency changes must
        // not invalidate the jobs performing those restores or their pixels.
        let revision = itm_dsm::data_revision();
        let local_revision = crate::engine::local_raster::SURFACE_RASTERS.revision();
        if self.data_revision != revision || self.local_revision != local_revision {
            self.data_revision = revision;
            self.local_revision = local_revision;
            self.relative_scale.invalidate();
            self.tiles.invalidate_content();
        }
        self.relative_scale.set_visible(&visible_tiles);
        self.tiles.set_visible(visible_tiles);
        self.tiles.set_prefetch(prefetch_tiles);
        self.update_relative_scale();
    }

    pub fn get_tile(&self, id: &TileId) -> Option<&walkers::Tile> {
        self.tiles.get_tile(id)
    }

    /// Fade-in progress of `id` (1 once settled); see `OpacityTiles::fade`.
    pub fn fade(&self, id: &TileId) -> f32 {
        self.tiles.fade(id)
    }

    /// Builds a ring tile declared in [`Self::set_viewport_tiles`] if workers are spare.
    /// Waits for the relative scale to settle, as drawing does, so tiles never mix scales.
    pub fn prefetch_tile(&mut self, tile_id: TileId) {
        if !self.tiles.wants_prefetch(&tile_id) {
            return;
        }
        let mode = self.draw_mode;
        let alpha = (self.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        let scale = if mode.uses_relative_scale() {
            let Some(scale) = self.relative_scale.range() else {
                return;
            };
            scale
        } else {
            ClutterRange::default()
        };
        let settings = self.settings.clone();
        self.tiles
            .prefetch(tile_id, alpha, move |version, expected| {
                let samples =
                    Self::sample_tile(tile_id, mode, version.clone(), expected, &settings)?;
                Self::shade_tile(samples, 1.0, mode, scale, version, expected)
            });
    }

    pub fn previous_zoom(&self) -> Option<u8> {
        self.tiles.previous_zoom()
    }

    pub(crate) fn painted_rgba(&self, id: TileId) -> Option<Arc<[u8]>> {
        self.tiles.painted_rgba(id)
    }
}

impl super::raster_overlay::RasterLayer for DsmTiles {
    fn cache(&self) -> &super::opacity_tiles::OpacityTiles {
        &self.tiles
    }
    fn set_tiles(&mut self, visible: HashSet<TileId>, ring: HashSet<TileId>) {
        self.set_viewport_tiles(visible, ring);
    }
    fn prefetch(&mut self, id: TileId) {
        self.prefetch_tile(id);
    }
}

impl Tiles for DsmTiles {
    fn at(&mut self, tile_id: TileId) -> Option<TilePiece> {
        let mode = self.draw_mode;
        let alpha = (self.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        let scale = if mode.uses_relative_scale() {
            let Some(scale) = self.relative_scale.range() else {
                // Keep coherent old-scale pixels during a viewport reduction;
                // admitting new tile jobs here would recreate mixed scales.
                return self.tiles.at_cached(tile_id, alpha);
            };
            scale
        } else {
            ClutterRange::default()
        };
        let settings = self.settings.clone();
        self.tiles.at(tile_id, alpha, move |version, expected| {
            // Rendered fully opaque; the user's opacity is applied as `alpha` at paint time,
            // so changing it never re-renders tiles.
            let samples = Self::sample_tile(tile_id, mode, version.clone(), expected, &settings)?;
            Self::shade_tile(samples, 1.0, mode, scale, version, expected)
        })
    }

    fn attribution(&self) -> Attribution {
        Attribution {
            text: "Cached LiDAR hillshade",
            url: "https://www.usgs.gov/3d-elevation-program",
            logo_light: None,
            logo_dark: None,
        }
    }

    fn tile_size(&self) -> u32 {
        TILE_PIXELS as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_only_lidar_renders_after_restart_without_a_propagation_run() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (bounds, _fixture) = itm_dsm::install_test_disk_only_display_fixture();
        let settings = crate::engine::propagation::PropagationSettings::default();
        assert!(itm_dsm::cached_overlays_for_bounds_with_settings(bounds, &settings).is_empty());
        let decoded_revision = itm_dsm::decoded_display_revision();
        assert!(
            itm_dsm::load_cached_display_overlays_for_bounds_with_settings(
                bounds,
                &settings,
                || false,
            )
            .is_none()
        );
        assert_eq!(
            itm_dsm::decoded_display_revision(),
            decoded_revision,
            "cancelled tiles must not decode surfaces"
        );
        let (x, y) = crate::map::tiles::lat_lon_to_tile(
            (bounds.west + bounds.east) * 0.5,
            (bounds.north + bounds.south) * 0.5,
            18,
        );
        let mut tiles = DsmTiles::new(Context::default());
        tiles.set_sources(&settings);
        let tile = TileId { x, y, zoom: 18 };
        tiles.set_visible_tiles(HashSet::from([tile]));
        let generation = tiles.tiles.generation_version.load(Ordering::Relaxed);
        let image = DsmTiles::render_tile(
            tile,
            1.0,
            DsmDrawMode::ClutterRelative,
            Arc::new(AtomicUsize::new(0)),
            0,
            &settings,
        )
        .expect("rendered tile");
        assert!(
            image.pixels.iter().any(|pixel| pixel.a() > 0),
            "valid disk-cached LiDAR must render with no resident surfaces"
        );
        tiles.set_visible_tiles(HashSet::from([tile]));
        assert_eq!(
            tiles.tiles.generation_version.load(Ordering::Relaxed),
            generation,
            "restoring pixels must not cancel the tile that requested them"
        );
    }

    #[test]
    fn regional_display_products_keep_priority_over_national_native_and_raster_fallbacks() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = crate::engine::lidar::cache::TestRootRestore::replace(scratch.path());
        let settings = crate::engine::propagation::PropagationSettings::default();
        for zoom in [16, 19] {
            let (x, y) = crate::map::tiles::lat_lon_to_tile(-122.08, 47.34, zoom);
            let tile = TileId { x, y, zoom };
            let (west, north) = DsmTiles::tile_to_lonlat(x, y, zoom);
            let (east, south) = DsmTiles::tile_to_lonlat(x + 1, y + 1, zoom);
            let center = ((north + south) * 0.5, (west + east) * 0.5);
            let render = || {
                DsmTiles::render_tile(
                    tile,
                    1.0,
                    DsmDrawMode::ClutterAbsolute,
                    Arc::new(AtomicUsize::new(0)),
                    0,
                    &settings,
                )
                .unwrap()
            };
            let primary = itm_dsm::install_test_ordered_display_overlay(
                "regional-render-order",
                scratch.path(),
                center,
                None,
            );
            let expected = render();
            drop(primary);
            for supplied in [false, true] {
                let _mixed = itm_dsm::install_test_ordered_display_overlay(
                    "regional-render-order",
                    scratch.path(),
                    center,
                    Some(supplied),
                );
                let actual = render();
                let index = 128 * TILE_PIXELS + 128;
                assert_eq!(expected.pixels[index].a(), 255);
                let a = actual.pixels[index].to_array();
                let b = expected.pixels[index].to_array();
                if supplied {
                    // National data outside the strip legitimately changes
                    // smoothing and relief near its edges. The strip core
                    // must still read as regional, not national.
                    let outside = 220 * TILE_PIXELS + 220;
                    assert_eq!(expected.pixels[outside].a(), 0);
                    assert_eq!(actual.pixels[outside].a(), 255);
                    let national = actual.pixels[outside].to_array();
                    let distance = |color: &[u8; 4]| {
                        a[..3]
                            .iter()
                            .zip(&color[..3])
                            .map(|(a, b)| u32::from(a.abs_diff(*b)))
                            .sum::<u32>()
                    };
                    assert!(
                        distance(&b) < distance(&national),
                        "zoom {zoom}: regional core was replaced by supplied national data"
                    );
                } else {
                    assert!(
                        a[..3].iter().zip(&b[..3]).all(|(a, b)| a.abs_diff(*b) <= 2),
                        "zoom {zoom}: overlapping national native data was averaged into the regional core from {b:?} to {a:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn blobs_cover_link_grids_while_links_fill_missing_blob_cells() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().expect("temp dir");
        crate::engine::lidar::cache::configure(scratch.path());
        let settings = crate::engine::propagation::PropagationSettings::default();
        for zoom in [16, 19] {
            let (x, y) = crate::map::tiles::lat_lon_to_tile(-122.08, 47.34, zoom);
            let tile = TileId { x, y, zoom };
            let (west, north) = DsmTiles::tile_to_lonlat(x, y, zoom);
            let (east, south) = DsmTiles::tile_to_lonlat(x + 1, y + 1, zoom);
            let lon = (west + east) * 0.5;
            let lat = (north + south) * 0.5;
            let pixel_along_link = |distance: f64| {
                let bearing = 40.0_f64.to_radians();
                let point_lat = lat + distance * bearing.cos() / 111_320.0;
                let point_lon =
                    lon + distance * bearing.sin() / (111_320.0 * lat.to_radians().cos());
                let px = ((point_lon - west) / (east - west) * 255.0).round() as usize;
                let py = (mercator_fraction(north, south, point_lat) * 255.0).round() as usize;
                py * TILE_PIXELS + px
            };
            for mode in [DsmDrawMode::Hillshade, DsmDrawMode::ClutterAbsolute] {
                let render = || {
                    DsmTiles::render_tile(
                        tile,
                        1.0,
                        mode,
                        Arc::new(AtomicUsize::new(0)),
                        0,
                        &settings,
                    )
                    .expect("rendered tile")
                };
                let link = itm_dsm::install_test_thin_link_overlay(
                    "dsm-priority-link",
                    scratch.path(),
                    lat,
                    lon,
                    40.0,
                    4000,
                    7,
                );
                let link_only = render();
                let _blob =
                    itm_dsm::install_test_display_blob_overlay("dsm-priority-blob", lat, lon);
                let combined = render();
                drop(link);
                let blob_only = render();
                let overlap = pixel_along_link(20.0);
                assert_eq!(blob_only.pixels[overlap].a(), 255);
                assert_eq!(
                    combined.pixels[overlap], blob_only.pixels[overlap],
                    "zoom {zoom} {mode:?}: blob must hide the rotated link grid"
                );
                let gap = pixel_along_link(0.0);
                assert_eq!(blob_only.pixels[gap].a(), 0);
                assert!(combined.pixels[gap].a() > 0, "link must fill the blob hole");
                if zoom == 16 {
                    let outside = pixel_along_link(100.0);
                    assert_eq!(blob_only.pixels[outside].a(), 0);
                    assert!(link_only.pixels[outside].a() > 0);
                    assert_eq!(
                        combined.pixels[outside], link_only.pixels[outside],
                        "link must remain visible beyond the blob"
                    );
                }
            }
        }
    }

    #[test]
    fn thin_diagonal_link_strip_stays_continuous_across_zooms() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().expect("temp dir");
        crate::engine::lidar::cache::configure(scratch.path());
        let center_lat = 47.34;
        let center_lon = -122.08;
        let _cleanup = itm_dsm::install_test_thin_link_overlay(
            "dsm-thin-link-continuity",
            scratch.path(),
            center_lat,
            center_lon,
            40.0,
            6000,
            7,
        );
        let settings = crate::engine::propagation::PropagationSettings::default();
        let version = Arc::new(AtomicUsize::new(0));

        for zoom in [10_u8, 12, 13, 14, 15, 16] {
            let (tx, ty) = crate::map::tiles::lat_lon_to_tile(center_lon, center_lat, zoom);
            let tile_id = TileId { x: tx, y: ty, zoom };
            let image = DsmTiles::render_tile(
                tile_id,
                1.0,
                DsmDrawMode::ClutterAbsolute,
                version.clone(),
                0,
                &settings,
            )
            .expect("rendered tile");

            // Check the bounding span of opaque/covered pixels: every column across the
            // interior of the diagonal strip must have at least one painted pixel (no
            // broken sparse-dot gaps!).
            let mut cols_with_paint = vec![false; TILE_PIXELS];
            let mut any_partial_aa = false;
            for py in 0..TILE_PIXELS {
                for (px, painted) in cols_with_paint.iter_mut().enumerate() {
                    let a = image.pixels[py * TILE_PIXELS + px].a();
                    if a > 0 {
                        *painted = true;
                        if a < 255 {
                            any_partial_aa = true;
                        }
                    }
                }
            }
            let first = cols_with_paint.iter().position(|&v| v);
            let last = cols_with_paint.iter().rposition(|&v| v);
            let (Some(first), Some(last)) = (first, last) else {
                panic!("zoom {zoom} produced no link pixels");
            };
            assert!(
                last > first + 10,
                "zoom {zoom} strip too short ({first}..={last})"
            );
            let gaps = cols_with_paint[first..=last]
                .iter()
                .filter(|&&v| !v)
                .count();
            assert_eq!(
                gaps, 0,
                "zoom {zoom} diagonal link strip had {gaps} empty column gaps across {first}..={last}"
            );
            assert!(
                any_partial_aa,
                "zoom {zoom} diagonal link strip should have anti-aliased shoulder pixels"
            );
        }
    }

    #[test]
    fn crossing_thin_link_strips_composite_without_transparent_halos() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().expect("temp dir");
        crate::engine::lidar::cache::configure(scratch.path());
        let center_lat = 47.34;
        let center_lon = -122.08;
        let _cleanup_a = itm_dsm::install_test_thin_link_overlay(
            "dsm-cross-link-a",
            scratch.path(),
            center_lat,
            center_lon,
            40.0,
            4000,
            7,
        );
        let _cleanup_b = itm_dsm::install_test_thin_link_overlay(
            "dsm-cross-link-b",
            scratch.path(),
            center_lat,
            center_lon,
            130.0,
            4000,
            7,
        );
        let settings = crate::engine::propagation::PropagationSettings::default();
        let version = Arc::new(AtomicUsize::new(0));
        let (tx, ty) = crate::map::tiles::lat_lon_to_tile(center_lon, center_lat, 13);
        let tile_id = TileId {
            x: tx,
            y: ty,
            zoom: 13,
        };
        let image = DsmTiles::render_tile(
            tile_id,
            1.0,
            DsmDrawMode::ClutterAbsolute,
            version,
            0,
            &settings,
        )
        .expect("rendered tile");

        // At zoom 13 the center pixel where both strips intersect must remain fully opaque
        // (alpha == 255) rather than getting dimmed by the upper strip's AA fringe.
        let mut opaque_count = 0usize;
        for pixel in &image.pixels {
            if pixel.a() == 255 {
                opaque_count += 1;
            }
        }
        assert!(
            opaque_count > 100,
            "crossing links produced too few fully opaque pixels: {opaque_count}"
        );
    }

    #[test]
    fn smoothing_calms_speckle_without_flattening_real_relief() {
        // A clean ramp with one spurious return spiking out of it, which is
        // what a maximum-return DSM produces around thin branches and wires.
        let stride = 9;
        let mut values: Vec<Option<f64>> = (0..stride * stride)
            .map(|i| Some((i % stride) as f64))
            .collect();
        values[4 * stride + 4] = Some(60.0);

        let smoothed = blur_heights(&values, stride, 2);
        let spike = smoothed[4 * stride + 4].expect("center still has data");
        assert!(spike < 30.0, "the spike survived smoothing at {spike} m");

        // The underlying ramp must still be a ramp: a blur that flattened it
        // would erase the relief the hillshade exists to show.
        let row = 1;
        let left = smoothed[row * stride + 2].unwrap();
        let right = smoothed[row * stride + 6].unwrap();
        assert!(
            (right - left - 4.0).abs() < 0.5,
            "ramp gradient became {} over four cells",
            right - left
        );
    }

    #[test]
    fn smoothing_never_invents_surface_where_none_was_measured() {
        let stride = 5;
        let mut values: Vec<Option<f64>> = vec![Some(10.0); stride * stride];
        values[2 * stride + 2] = None;
        let smoothed = blur_heights(&values, stride, 3);
        assert_eq!(
            smoothed[2 * stride + 2],
            None,
            "an unmeasured cell must stay transparent"
        );
        assert_eq!(smoothed[0], Some(10.0));
    }

    #[test]
    fn a_flat_surface_shades_evenly_everywhere() {
        let stride = 7;
        let values: Vec<Option<f64>> = vec![Some(120.0); stride * stride];
        for (column, row) in [(1, 1), (3, 3), (5, 5), (1, 5)] {
            let (dz_dx, dz_dy) = horn_gradient(&values, stride, column, row, 1.0, 1.0);
            assert!(dz_dx.abs() < 1e-9 && dz_dy.abs() < 1e-9);
        }
    }

    #[test]
    fn horn_reports_the_true_slope_of_a_plane() {
        // Three meters of rise per cell eastward.
        let stride = 7;
        let values: Vec<Option<f64>> = (0..stride * stride)
            .map(|i| Some((i % stride) as f64 * 3.0))
            .collect();
        let (dz_dx, dz_dy) = horn_gradient(&values, stride, 3, 3, 1.0, 1.0);
        assert!((dz_dx - 3.0).abs() < 1e-9, "dz_dx was {dz_dx}");
        assert!(dz_dy.abs() < 1e-9, "dz_dy was {dz_dy}");
    }

    #[test]
    fn horn_is_less_swayed_by_one_bad_return_than_a_central_difference() {
        let stride = 7;
        let mut values: Vec<Option<f64>> = vec![Some(0.0); stride * stride];
        values[3 * stride + 4] = Some(30.0); // one cell east of center

        let (horn_dx, _) = horn_gradient(&values, stride, 3, 3, 1.0, 1.0);
        // What the old two-point central difference would have produced.
        let central_dx = (30.0 - 0.0) / 2.0;
        assert!(
            (horn_dx - central_dx / 2.0).abs() < 1e-9,
            "an on-axis outlier should carry half the weight: Horn gave {horn_dx}, \
             central difference {central_dx}"
        );

        // On the diagonal the central difference is blind to it entirely while
        // Horn takes an eighth, which is the trade: less spike sensitivity, but
        // a slope that still responds to every neighbour.
        let mut diagonal: Vec<Option<f64>> = vec![Some(0.0); stride * stride];
        diagonal[2 * stride + 4] = Some(30.0);
        let (diagonal_dx, _) = horn_gradient(&diagonal, stride, 3, 3, 1.0, 1.0);
        assert!((diagonal_dx - 30.0 / 8.0).abs() < 1e-9, "got {diagonal_dx}");
    }

    #[test]
    fn the_clutter_ramp_runs_dark_to_hot_and_is_bounded() {
        let low = clutter_color(0.0);
        let high = clutter_color(1.0);
        assert!(low.0 < high.0, "tall clutter should be redder");
        for t in [-1.0, 0.0, 0.37, 0.5, 1.0, 2.0] {
            let (r, g, b) = clutter_color(t);
            for channel in [r, g, b] {
                assert!(
                    (0.0..=255.0).contains(&channel),
                    "channel {channel} out of range at t={t}"
                );
            }
        }
    }

    #[test]
    fn only_the_clutter_modes_need_the_second_raster_read() {
        assert!(!DsmDrawMode::Hillshade.colors_clutter());
        assert!(DsmDrawMode::ClutterAbsolute.colors_clutter());
        assert!(DsmDrawMode::ClutterRelative.colors_clutter());
        assert!(DsmDrawMode::ClutterXRay.colors_clutter());
        // X-ray reads heights, so relief must not modulate it.
        assert!(!DsmDrawMode::ClutterXRay.shaded());
        assert!(DsmDrawMode::ClutterAbsolute.shaded());
    }

    #[test]
    fn draw_mode_survives_a_settings_round_trip() {
        for mode in DsmDrawMode::ALL {
            let text = serde_json::to_string(&mode).expect("serialize");
            let back: DsmDrawMode = serde_json::from_str(&text).expect("deserialize");
            assert_eq!(mode, back);
        }
        // A map config written before the setting existed opens on hillshade.
        assert_eq!(DsmDrawMode::default(), DsmDrawMode::Hillshade);
    }
}

#[cfg(test)]
#[path = "dsm/opacity_oracle.rs"]
mod opacity_oracle;

#[cfg(test)]
#[path = "dsm/opacity_tests.rs"]
mod opacity_tests;
