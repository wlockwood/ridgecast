//! High-resolution image export of the coverage footprint or current map view.
//! Basemap tiles are re-fetched at the matching tile zoom, with the visible map
//! overlays and coverage composited on top.
//!
//! The overlay is rasterized from `HexCell::polygon` rather than captured from
//! the egui surface, so the output resolution can exceed the screen resolution.
//!
//! Dialog state lives in a process-global rather than on `RidgeCastApp`,
//! matching `engine::download_tracker`'s `LazyLock` globals. Rendering happens
//! on a `std::thread` that reports back over an `mpsc` channel, so the UI keeps
//! painting while a large export runs.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};

use crate::app::coverage_legend::{
    CoverageMask, LegendEntry, LegendOutcome, LegendRequest, LegendStyle, LinkStroke, Rect,
};
use crate::app::coverage_stats::{self, BandThresholds, Basis, StatsDetail};
use crate::app::coverage_workspace::GeographicBounds;
use crate::app::ui::site_facts::{self as site_facts, SiteFactSelection};
use crate::app::ui::{file_dialog, open_path, toggle_switch, window_layout};
use crate::app::{CoverageMergeMode, HexCell, LinkViewMode, NodeNameView, RidgeCastApp};
use crate::map::tiles::{BaseMap, OverlayBlendMode};

mod map_layers;
use map_layers::MapLayers;

/// Edge length of a web-mercator basemap tile, in pixels.
const TILE_SIZE: usize = 256;
const COVERAGE_CROP_MARGIN: f64 = 12.0;

/// Hard ceiling on the exported image. The canvas is held as RGBA8, so 64 MP is
/// already a 256 MB working buffer before the PNG encoder allocates.
const MAX_TOTAL_PIXELS: u64 = 64_000_000;

/// Ceiling on either dimension. Many image viewers and PNG consumers degrade
/// badly past this, and it also bounds the per-row work in the rasterizer.
const MAX_DIMENSION: u32 = 16_384;

/// Ceiling on basemap tiles fetched for one export. Exceeding it steps the tile
/// zoom down rather than failing, which keeps tile servers happy and only costs
/// basemap sharpness -- the coverage layer is unaffected.
const MAX_TILES: usize = 1_024;

/// Parallel tile downloads. OpenStreetMap's tile usage policy asks for
/// restraint here; `site_export` uses the same count.
const TILE_WORKERS: usize = 4;

/// Fill used where a basemap tile is missing, failed, or was never requested.
const MISSING_TILE_FILL: [u8; 4] = [230, 230, 230, 255];

/// Fill used when the basemap is set to `None`, matching the white the live map
/// paints under the overlays in that mode.
const NO_BASEMAP_FILL: [u8; 4] = [255, 255, 255, 255];

/// Marker fill for enabled nodes when no Best Unit palette is in play. The live
/// map shades node icons by degree or reliability; the export deliberately does
/// not try to reproduce that (see `MARKER_HOVER`).
const MARKER_ENABLED_FILL: (u8, u8, u8) = (220, 60, 60);
const MARKER_DISABLED_FILL: (u8, u8, u8) = (100, 100, 100);
const MARKER_RADIUS_PX: f32 = 6.0;
const MARKER_OUTLINE_PX: f32 = 1.5;

pub(crate) const MARKER_HOVER: &str = "Draw a plain outlined circle at each visible site. Best Unit and Unique \
     Coverage owner colors are reproduced.";

pub(crate) const LABEL_HOVER: &str = "Draw site name labels below each site marker, matching the live map's \
     name display mode (Full Names, Short Names).";

pub(crate) const LEGEND_HOVER: &str = "Caption each site with the parameters chosen below.";

pub(crate) const LEGEND_STYLE_HOVER: &str = "Single box gathers every site into one card in the emptiest corner. \
     Callouts place one card near each site and route its line around other cards. \
     Callouts keep the same pixel size at every export resolution.";

pub(crate) const STATS_CARD_HOVER: &str = "Add totals for the area evaluated in this run and population data when available. \
     Counts Poor cells, hidden fills, and areas outside the image.";

pub(crate) const SITE_STATS_HOVER: &str = "Add the area and population assigned to each site to its caption. \
     Each cell counts for one site, including Poor cells and hidden fills.";

pub(crate) const SITE_STATS_NEEDS_LEGEND_HOVER: &str =
    "Turn on the site legend and include at least one site to add figures to its caption.";

pub(crate) const SITE_STATS_UNAVAILABLE_HOVER: &str = "Recalculate with Best Unit, Redundancy, or Unique Coverage to record which site gets each cell.";

pub(crate) const STATS_DETAIL_HOVER: &str = "How much breakdown each figure carries. The larger options make the \
     cards taller, which leaves the placement search less room to keep them \
     off the coverage.";

pub(crate) const LINKS_HOVER: &str = "Draw calculated directional links using the current link mode's palette and \
    distance/fade-margin filters from Link View Settings, plus the global margin floor. \
    Hidden sites are excluded; selected-node links draw last. If links are hidden in View, \
    this explicit export option uses Fade Margin settings.";

/// Ceiling on how many sites a legend describes. Past this the cards cover more
/// of the image than the coverage does, so the export reports how many were
/// left out rather than tiling the map with captions.
pub(crate) const MAX_LEGEND_ENTRIES: usize = 24;

/// Output resolution, as a multiple of the base image size.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ExportScale {
    #[default]
    One,
    Two,
    Four,
    Eight,
}

impl ExportScale {
    pub const ALL: [Self; 4] = [Self::One, Self::Two, Self::Four, Self::Eight];

    pub fn label(self) -> &'static str {
        match self {
            Self::One => "1x",
            Self::Two => "2x",
            Self::Four => "4x",
            Self::Eight => "8x",
        }
    }

    pub fn factor(self) -> f64 {
        match self {
            Self::One => 1.0,
            Self::Two => 2.0,
            Self::Four => 4.0,
            Self::Eight => 8.0,
        }
    }
}

// ---------------------------------------------------------------------------
// Projection / geometry
// ---------------------------------------------------------------------------

/// Web-mercator world pixel X for a longitude, on a world `world_size` pixels wide.
pub(crate) fn lon_to_world_x(lon: f64, world_size: f64) -> f64 {
    ((lon + 180.0) / 360.0) * world_size
}

/// Web-mercator world pixel Y for a latitude, on a world `world_size` pixels tall.
pub(crate) fn lat_to_world_y(lat: f64, world_size: f64) -> f64 {
    let lat_rad = lat.to_radians();
    (1.0 - (lat_rad.tan() + (1.0 / lat_rad.cos())).ln() / std::f64::consts::PI) / 2.0 * world_size
}

/// The exported canvas, expressed as a rect of web-mercator world pixels.
///
/// `world_size` is the width of the projected world at the export resolution.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ViewportGeometry {
    pub world_size: f64,
    /// World pixel of the canvas's left edge.
    pub x0: f64,
    /// World pixel of the canvas's top edge.
    pub y0: f64,
    pub width: u32,
    pub height: u32,
}

impl ViewportGeometry {
    /// Canvas pixel coordinates of a geographic position. The returned values
    /// are continuous, with pixel centers at `+0.5`.
    pub(crate) fn to_pixel(self, lon: f64, lat: f64) -> (f32, f32) {
        (
            (lon_to_world_x(lon, self.world_size) - self.x0) as f32,
            (lat_to_world_y(lat, self.world_size) - self.y0) as f32,
        )
    }

    pub(crate) fn to_lon_lat(self, x: f64, y: f64) -> (f64, f64) {
        let lon = (self.x0 + x) / self.world_size * 360.0 - 180.0;
        let mercator = 1.0 - 2.0 * (self.y0 + y) / self.world_size;
        let lat = (std::f64::consts::PI * mercator).sinh().atan().to_degrees();
        (lon, lat)
    }

    pub(crate) fn total_pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// Why a requested export size was rejected. Carried separately from the
/// geometry so the dialog can explain the cap instead of silently clamping.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PlanError {
    NoViewport,
    WaitingForCoverageBounds,
    NoVisibleCoverage,
    TooManyPixels { requested: u64, limit: u64 },
    DimensionTooLarge { requested: u32, limit: u32 },
}

impl PlanError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::NoViewport => "The map has not been drawn yet.".to_string(),
            Self::WaitingForCoverageBounds => "Finding the coverage extent…".to_string(),
            Self::NoVisibleCoverage => {
                "No visible coverage to crop. Check the coverage result and layer opacity, or choose Current Map.".to_string()
            }
            Self::TooManyPixels { requested, limit } => format!(
                "{:.1} MP exceeds the {:.0} MP export limit. Choose a smaller multiplier.",
                *requested as f64 / 1.0e6,
                *limit as f64 / 1.0e6,
            ),
            Self::DimensionTooLarge { requested, limit } => format!(
                "{requested} px exceeds the {limit} px per-side export limit. \
                 Choose a smaller multiplier."
            ),
        }
    }
}

/// Works out the canvas for `bounds` (min_lon, min_lat, max_lon, max_lat) seen
/// at `map_zoom`, enlarged by `scale`.
///
/// Errors rather than clamping: the dialog shows the reason and disables
/// export, so an 8x click never quietly produces a 2x file.
pub(crate) fn plan_viewport(
    bounds: (f64, f64, f64, f64),
    map_zoom: f64,
    scale: f64,
) -> Result<ViewportGeometry, PlanError> {
    let (min_lon, min_lat, max_lon, max_lat) = bounds;
    if !(min_lon < max_lon && min_lat < max_lat && map_zoom.is_finite()) || scale <= 0.0 {
        return Err(PlanError::NoViewport);
    }

    let effective_zoom = map_zoom + scale.log2();
    let world_size = (TILE_SIZE as f64) * 2.0f64.powf(effective_zoom);

    let x0 = lon_to_world_x(min_lon, world_size);
    let x1 = lon_to_world_x(max_lon, world_size);
    // North edge is the smaller world Y.
    let y0 = lat_to_world_y(max_lat, world_size);
    let y1 = lat_to_world_y(min_lat, world_size);

    plan_canvas(world_size, x0, y0, (x1 - x0).round(), (y1 - y0).round())
}

fn plan_coverage_crop(
    (west, east, south, north): GeographicBounds,
    reference_size: egui::Vec2,
    scale: f64,
) -> Result<ViewportGeometry, PlanError> {
    let left = lon_to_world_x(west, 1.0);
    let right = lon_to_world_x(east, 1.0);
    let top = lat_to_world_y(north, 1.0);
    let bottom = lat_to_world_y(south, 1.0);
    let width = right - left;
    let height = bottom - top;
    if !(width > 0.0 && height > 0.0 && width.is_finite() && height.is_finite()) {
        return Err(PlanError::NoVisibleCoverage);
    }

    let margin = COVERAGE_CROP_MARGIN;
    let usable_width = f64::from(reference_size.x).max(100.0) - 2.0 * margin;
    let usable_height = f64::from(reference_size.y).max(100.0) - 2.0 * margin;
    let world_size = (usable_width / width).min(usable_height / height) * scale;
    let padding = margin * scale;
    // Round outwards so the far edges of the coverage still have the full margin.
    plan_canvas(
        world_size,
        left * world_size - padding,
        top * world_size - padding,
        (width * world_size + 2.0 * padding).ceil(),
        (height * world_size + 2.0 * padding).ceil(),
    )
}

fn plan_canvas(
    world_size: f64,
    x0: f64,
    y0: f64,
    width_f: f64,
    height_f: f64,
) -> Result<ViewportGeometry, PlanError> {
    if !(width_f.is_finite() && height_f.is_finite()) || width_f < 1.0 || height_f < 1.0 {
        return Err(PlanError::NoViewport);
    }

    // Check against the caps in f64 so an overflowing request still reports a
    // meaningful number instead of a wrapped one.
    let widest = width_f.max(height_f);
    if widest > f64::from(MAX_DIMENSION) {
        return Err(PlanError::DimensionTooLarge {
            requested: widest.min(f64::from(u32::MAX)) as u32,
            limit: MAX_DIMENSION,
        });
    }
    let total = width_f * height_f;
    if total > MAX_TOTAL_PIXELS as f64 {
        return Err(PlanError::TooManyPixels {
            requested: total as u64,
            limit: MAX_TOTAL_PIXELS,
        });
    }

    Ok(ViewportGeometry {
        world_size,
        x0,
        y0,
        width: width_f as u32,
        height: height_f as u32,
    })
}

/// Inclusive tile range `(min_x, min_y, max_x, max_y)` covering `geometry` at
/// `tile_zoom`, clamped to the tile grid at that zoom.
pub(crate) fn tile_range(geometry: &ViewportGeometry, tile_zoom: u8) -> (i64, i64, i64, i64) {
    let tile_world = (TILE_SIZE as f64) * 2.0f64.powi(i32::from(tile_zoom));
    let ratio = tile_world / geometry.world_size;
    let last = (1i64 << tile_zoom) - 1;

    // Use the same first and last pixel centers as the compositor, including
    // when several output pixels fit in one source pixel.
    let tile_at = |world: f64| (world * ratio / TILE_SIZE as f64).floor() as i64;
    let left = tile_at(geometry.x0 + 0.5);
    let top = tile_at(geometry.y0 + 0.5);
    let right = tile_at(geometry.x0 + f64::from(geometry.width) - 0.5);
    let bottom = tile_at(geometry.y0 + f64::from(geometry.height) - 0.5);

    (
        left.clamp(0, last),
        top.clamp(0, last),
        right.clamp(0, last),
        bottom.clamp(0, last),
    )
}

/// Picks the integer tile zoom to fetch the basemap at.
///
/// Starts at the zoom nearest the canvas's effective zoom (so tiles land close
/// to 1:1) and steps down while the provider's own maximum or `MAX_TILES` is
/// exceeded. Returns the zoom and the number of tiles it needs.
pub(crate) fn choose_tile_zoom(
    geometry: &ViewportGeometry,
    provider_max_zoom: u8,
    max_tiles: usize,
) -> (u8, usize) {
    let effective_zoom = (geometry.world_size / TILE_SIZE as f64).log2();
    let mut zoom = effective_zoom
        .round()
        .clamp(0.0, f64::from(provider_max_zoom)) as u8;

    loop {
        let (left, top, right, bottom) = tile_range(geometry, zoom);
        let count = ((right - left + 1).max(0) as usize) * ((bottom - top + 1).max(0) as usize);
        if count <= max_tiles || zoom == 0 {
            return (zoom, count);
        }
        zoom -= 1;
    }
}

// ---------------------------------------------------------------------------
// Rasterization
// ---------------------------------------------------------------------------

/// Source-over composite of a straight-alpha color onto an opaque canvas pixel.
pub(crate) fn blend_over(destination: &mut [u8], color: (u8, u8, u8, u8)) {
    let alpha = f32::from(color.3) / 255.0;
    for (channel, source) in [color.0, color.1, color.2].into_iter().enumerate() {
        let existing = f32::from(destination[channel]);
        destination[channel] = (f32::from(source) * alpha + existing * (1.0 - alpha)).round() as u8;
    }
    destination[3] = 255;
}

fn blend_overlay(destination: &mut [u8], color: (u8, u8, u8, u8), mode: OverlayBlendMode) {
    if mode == OverlayBlendMode::Normal {
        blend_over(destination, color);
    } else {
        let alpha = f32::from(color.3) / 255.0;
        for (channel, source) in [color.0, color.1, color.2].into_iter().enumerate() {
            let factor = 1.0 - alpha + alpha * f32::from(source) / 255.0;
            destination[channel] = (f32::from(destination[channel]) * factor).round() as u8;
        }
    }
}

/// Scanline-fills a polygon into an RGBA8 buffer, blending `color` over what is
/// already there.
///
/// Sampling happens at pixel centers under the even-odd rule, so a set of
/// polygons that share edges (as the coverage hex grid does) tiles the canvas
/// without gaps and without any pixel being blended twice. That is closer to
/// correct than the GPU mesh path, which antialiases hex edges against each
/// other.
pub(crate) fn fill_polygon_rgba(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    points: &[(f32, f32)],
    color: (u8, u8, u8, u8),
) {
    fill_polygon_rgba_cancellable(pixels, width, height, points, color, None);
}

/// `fill_polygon_rgba` that checks `cancel` once per row. The flag follows `ExportControl`: it
/// holds 1 while the job should continue, and any other value means canceled. The same
/// convention applies to every `*_cancellable` raster helper and `cancel` parameter below.
fn fill_polygon_rgba_cancellable(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    points: &[(f32, f32)],
    color: (u8, u8, u8, u8),
    cancel: Option<&AtomicU64>,
) {
    fill_overlay_polygon(
        pixels,
        (width, height),
        points,
        color,
        OverlayBlendMode::Normal,
        cancel,
    );
}

fn fill_overlay_polygon(
    pixels: &mut [u8],
    (width, height): (usize, usize),
    points: &[(f32, f32)],
    color: (u8, u8, u8, u8),
    blend: OverlayBlendMode,
    cancel: Option<&AtomicU64>,
) {
    if color.3 == 0 || pixels.len() != width * height * 4 {
        return;
    }
    fill_polygon_spans((width, height), points, cancel, |row, start, end| {
        let row_base = row * width * 4;
        for x in start..end {
            let offset = row_base + x * 4;
            blend_overlay(&mut pixels[offset..offset + 4], color, blend);
        }
    });
}

/// Writes the raw color of each RF cell into its own pixels on the transparent web canvas.
pub(crate) fn fill_straight_alpha_polygon(
    pixels: &mut [u8],
    (width, height): (usize, usize),
    points: &[(f64, f64)],
    color: [u8; 4],
    cancel: &AtomicU64,
) {
    if color[3] == 0 || pixels.len() != width * height * 4 {
        return;
    }
    fill_polygon_spans((width, height), points, Some(cancel), |row, start, end| {
        let row_base = row * width * 4;
        let span = &mut pixels[row_base + start * 4..row_base + end * 4];
        for pixel in span.as_chunks_mut::<4>().0 {
            *pixel = color;
        }
    });
}

fn fill_polygon_spans<Coordinate: Copy + Into<f64>>(
    (width, height): (usize, usize),
    points: &[(Coordinate, Coordinate)],
    cancel: Option<&AtomicU64>,
    mut fill_span: impl FnMut(usize, usize, usize),
) {
    if points.len() < 3 || width == 0 || height == 0 {
        return;
    }

    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &(_, y) in points {
        min_y = min_y.min(y.into());
        max_y = max_y.max(y.into());
    }
    if !(min_y.is_finite() && max_y.is_finite()) {
        return;
    }

    // Rows whose center lies within [min_y, max_y], clipped to the canvas.
    let first_row = (min_y - 0.5).ceil().max(0.0) as usize;
    let last_row = (max_y - 0.5).floor();
    if last_row < 0.0 {
        return;
    }
    let last_row = (last_row as usize).min(height.saturating_sub(1));

    let mut crossings = Vec::with_capacity(points.len());
    let (last_x, last_y) = points[points.len() - 1];
    for row in first_row..=last_row {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed) != 1) {
            return;
        }
        let sample_y = row as f64 + 0.5;

        crossings.clear();
        let mut previous: (f64, f64) = (last_x.into(), last_y.into());
        for &(x, y) in points {
            let current: (f64, f64) = (x.into(), y.into());
            // Half-open vertical span: a vertex exactly on the scanline is
            // counted once, so shared edges do not double-toggle.
            if (previous.1 <= sample_y) != (current.1 <= sample_y) {
                // Traverse shared edges in the same direction in both cells.
                let (top, bottom) = if previous.1 < current.1 {
                    (previous, current)
                } else {
                    (current, previous)
                };
                let t = (sample_y - top.1) / (bottom.1 - top.1);
                crossings.push(top.0 + t * (bottom.0 - top.0));
            }
            previous = current;
        }
        if crossings.len() < 2 {
            continue;
        }
        crossings.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

        for span in crossings.as_chunks::<2>().0 {
            // Pixel `x` is inside when its center `x + 0.5` lies in [start, end).
            let start = (span[0] - 0.5).ceil().max(0.0) as usize;
            let end_exclusive = ((span[1] - 0.5).ceil().max(0.0) as usize).min(width);
            if start < end_exclusive {
                fill_span(row, start, end_exclusive);
            }
        }
    }
}

/// Draws a filled, outlined dot. Edge alpha is derived from the signed distance
/// so markers do not look aliased at 1x.
pub(crate) fn draw_marker_dot(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    center: (f32, f32),
    radius: f32,
    outline: f32,
    fill: (u8, u8, u8),
) {
    if pixels.len() != width * height * 4 || radius <= 0.0 {
        return;
    }
    let outer = radius + outline;
    let min_x = ((center.0 - outer - 1.0).floor().max(0.0)) as usize;
    let min_y = ((center.1 - outer - 1.0).floor().max(0.0)) as usize;
    let max_x = ((center.0 + outer + 1.0).ceil().max(0.0) as usize).min(width);
    let max_y = ((center.1 + outer + 1.0).ceil().max(0.0) as usize).min(height);

    for y in min_y..max_y {
        for x in min_x..max_x {
            let dx = x as f32 + 0.5 - center.0;
            let dy = y as f32 + 0.5 - center.1;
            let distance = (dx * dx + dy * dy).sqrt();
            let outer_alpha = (outer + 0.5 - distance).clamp(0.0, 1.0);
            if outer_alpha <= 0.0 {
                continue;
            }
            let fill_alpha = (radius + 0.5 - distance).clamp(0.0, 1.0);
            let offset = (y * width + x) * 4;

            // Outline first, then the fill over it, so the two meet cleanly.
            blend_over(
                &mut pixels[offset..offset + 4],
                (0, 0, 0, (outer_alpha * 255.0).round() as u8),
            );
            if fill_alpha > 0.0 {
                blend_over(
                    &mut pixels[offset..offset + 4],
                    (fill.0, fill.1, fill.2, (fill_alpha * 255.0).round() as u8),
                );
            }
        }
    }
}

/// Draws an antialiased rounded rectangle filled with `color`.
pub(crate) fn draw_rounded_rect(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    bounds: (f32, f32, f32, f32),
    corner_radius: f32,
    color: (u8, u8, u8, u8),
) {
    draw_rounded_rect_cancellable(pixels, width, height, bounds, corner_radius, color, None);
}

fn draw_rounded_rect_cancellable(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    bounds: (f32, f32, f32, f32),
    corner_radius: f32,
    color: (u8, u8, u8, u8),
    cancel: Option<&AtomicU64>,
) {
    let (min_x, min_y, max_x, max_y) = bounds;
    if pixels.len() != width * height * 4 || color.3 == 0 || min_x >= max_x || min_y >= max_y {
        return;
    }
    let center_x = (min_x + max_x) * 0.5;
    let center_y = (min_y + max_y) * 0.5;
    let half_w = (max_x - min_x) * 0.5;
    let half_h = (max_y - min_y) * 0.5;
    let r = corner_radius.min(half_w).min(half_h).max(0.0);

    let start_x = ((min_x - 1.0).floor().max(0.0)) as usize;
    let start_y = ((min_y - 1.0).floor().max(0.0)) as usize;
    let end_x = ((max_x + 1.0).ceil().max(0.0) as usize).min(width);
    let end_y = ((max_y + 1.0).ceil().max(0.0) as usize).min(height);

    let base_alpha = f32::from(color.3) / 255.0;

    for y in start_y..end_y {
        #[cfg(test)]
        if cancel.is_some() {
            label_tests::record(label_tests::Event::PillRow);
        }
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed) != 1) {
            return;
        }
        let py = y as f32 + 0.5;
        let dy = (py - center_y).abs() - (half_h - r);
        let row_offset = y * width * 4;

        for x in start_x..end_x {
            let px = x as f32 + 0.5;
            let dx = (px - center_x).abs() - (half_w - r);
            let dist = if dx > 0.0 && dy > 0.0 {
                (dx * dx + dy * dy).sqrt()
            } else {
                dx.max(dy)
            } - r;
            let alpha = (0.5 - dist).clamp(0.0, 1.0) * base_alpha;
            if alpha > 0.0 {
                let offset = row_offset + x * 4;
                blend_over(
                    &mut pixels[offset..offset + 4],
                    (color.0, color.1, color.2, (alpha * 255.0).round() as u8),
                );
            }
        }
    }
}

/// Rasterizes text quads from an egui `Mesh` against the font texture atlas.
pub(crate) fn draw_font_mesh(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    mesh: &egui::epaint::Mesh,
    font_image: &egui::ColorImage,
) {
    draw_font_mesh_cancellable(pixels, width, height, mesh, font_image, None);
}

fn draw_font_mesh_cancellable(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    mesh: &egui::epaint::Mesh,
    font_image: &egui::ColorImage,
    cancel: Option<&AtomicU64>,
) {
    if pixels.len() != width * height * 4 || font_image.size[0] == 0 || font_image.size[1] == 0 {
        return;
    }
    let tex_w = font_image.size[0] as f32;
    let tex_h = font_image.size[1] as f32;

    for chunk in mesh.indices.as_chunks::<6>().0 {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed) != 1) {
            return;
        }
        let i0 = chunk[0] as usize;
        let i1 = chunk[1] as usize;
        let i2 = chunk[2] as usize;
        let i5 = chunk[5] as usize;
        let (Some(v0), Some(v1), Some(v2), Some(v3)) = (
            mesh.vertices.get(i0),
            mesh.vertices.get(i1),
            mesh.vertices.get(i2),
            mesh.vertices.get(i5),
        ) else {
            continue;
        };

        let min_x = v0.pos.x.min(v2.pos.x);
        let max_x = v1.pos.x.max(v3.pos.x);
        let min_y = v0.pos.y.min(v1.pos.y);
        let max_y = v2.pos.y.max(v3.pos.y);

        let min_u = v0.uv.x.min(v2.uv.x);
        let max_u = v1.uv.x.max(v3.uv.x);
        let min_v = v0.uv.y.min(v1.uv.y);
        let max_v = v2.uv.y.max(v3.uv.y);

        let span_x = max_x - min_x;
        let span_y = max_y - min_y;
        if span_x <= 0.0 || span_y <= 0.0 {
            continue;
        }

        let start_x = ((min_x.floor()).max(0.0)) as usize;
        let start_y = ((min_y.floor()).max(0.0)) as usize;
        let end_x = ((max_x.ceil()).max(0.0) as usize).min(width);
        let end_y = ((max_y.ceil()).max(0.0) as usize).min(height);

        let color = v0.color;
        let [red, green, blue, alpha] = color.to_srgba_unmultiplied();
        let color_alpha = f32::from(alpha) / 255.0;

        for y in start_y..end_y {
            #[cfg(test)]
            if cancel.is_some() {
                label_tests::record(label_tests::Event::TextRow);
            }
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed) != 1) {
                return;
            }
            let py = y as f32 + 0.5;
            let v_frac = (py - min_y) / span_y;
            if !(0.0..=1.0).contains(&v_frac) {
                continue;
            }
            let tv = ((min_v + v_frac * (max_v - min_v)) * tex_h).clamp(0.0, tex_h - 1.0) as usize;
            let row_offset = y * width * 4;
            let tex_row_offset = tv * font_image.size[0];

            for x in start_x..end_x {
                let px = x as f32 + 0.5;
                let u_frac = (px - min_x) / span_x;
                if !(0.0..=1.0).contains(&u_frac) {
                    continue;
                }
                let tu =
                    ((min_u + u_frac * (max_u - min_u)) * tex_w).clamp(0.0, tex_w - 1.0) as usize;
                let texel = font_image.pixels[tex_row_offset + tu];
                let texel_a = f32::from(texel.a()) / 255.0;
                let alpha = (texel_a * color_alpha * 255.0).round() as u8;

                if alpha > 0 {
                    let offset = row_offset + x * 4;
                    blend_over(&mut pixels[offset..offset + 4], (red, green, blue, alpha));
                }
            }
        }
    }
}

/// Bilinearly samples an RGBA tile at continuous coordinates, clamping to the
/// tile's own edges.
///
/// Clamping (rather than reaching into the neighbouring tile) keeps the sampler
/// free of cross-tile bookkeeping. The cost is at most a half-pixel of
/// asymmetric blur along tile seams, which is invisible at the near-1:1 scales
/// this normally runs at.
pub(crate) fn sample_bilinear(tile: &image::RgbaImage, x: f32, y: f32) -> [u8; 4] {
    let max_x = tile.width().saturating_sub(1) as f32;
    let max_y = tile.height().saturating_sub(1) as f32;
    let sx = (x - 0.5).clamp(0.0, max_x);
    let sy = (y - 0.5).clamp(0.0, max_y);
    let x0 = sx.floor();
    let y0 = sy.floor();
    let fx = sx - x0;
    let fy = sy - y0;
    let x1 = (x0 + 1.0).min(max_x);
    let y1 = (y0 + 1.0).min(max_y);

    let fetch = |px: f32, py: f32| tile.get_pixel(px as u32, py as u32).0;
    let top_left = fetch(x0, y0);
    let top_right = fetch(x1, y0);
    let bottom_left = fetch(x0, y1);
    let bottom_right = fetch(x1, y1);

    let mut out = [0u8; 4];
    for (channel, slot) in out.iter_mut().enumerate() {
        let top = f32::from(top_left[channel]) * (1.0 - fx) + f32::from(top_right[channel]) * fx;
        let bottom =
            f32::from(bottom_left[channel]) * (1.0 - fx) + f32::from(bottom_right[channel]) * fx;
        *slot = (top * (1.0 - fy) + bottom * fy).round().clamp(0.0, 255.0) as u8;
    }
    out
}

// ---------------------------------------------------------------------------
// Background render
// ---------------------------------------------------------------------------

/// A node marker to draw, resolved on the UI thread so the render thread does
/// not need to borrow the mesh.
#[derive(Clone, Copy)]
pub(crate) struct MarkerDot {
    pub lon: f64,
    pub lat: f64,
    pub fill: (u8, u8, u8),
}

/// A node name label to draw, resolved on the UI thread.
#[derive(Clone)]
pub(crate) struct ExportLabel {
    pub lon: f64,
    pub lat: f64,
    pub text: String,
    pub bg_color: (u8, u8, u8, u8),
    pub text_color: (u8, u8, u8, u8),
}

/// Geographic endpoints and resolved color; rasterization stays on the worker.
pub(crate) struct ExportLink {
    pub from: (f64, f64),
    pub to: (f64, f64),
    pub color: (u8, u8, u8, u8),
}

/// Resolves links using the same filters, palette, scale and selected-node order as the map.
/// A shown height study replaces its transmitter's links, as it does on the map.
fn export_links(
    mesh: &crate::graph::routing::MeshNetwork,
    mode: LinkViewMode,
    threshold: f64,
    settings: &super::link_display::LinkDisplaySettings,
    selected: &std::collections::HashSet<crate::graph::models::NodeId>,
    connectivity: Option<&crate::graph::connectivity::ConnectivityScores>,
    study: Option<&super::height_study::ImpactLinks>,
) -> Vec<ExportLink> {
    // Include Links is an explicit export choice, historically independent of
    // hiding map links. Preserve its Fade Margin fallback and honor that mode's settings.
    let mode = if mode == LinkViewMode::Hidden {
        LinkViewMode::FadeMargin
    } else {
        mode
    };
    settings
        .prepare(mesh, mode, threshold, selected, connectivity)
        .links
        .into_iter()
        .filter(|item| study.is_none_or(|study| !study.replaces(item.source.id, item.target.id)))
        .map(|item| {
            let [r, g, b, a] = item.color.to_srgba_unmultiplied();
            ExportLink {
                from: (item.source.lon, item.source.lat),
                to: (item.target.lon, item.target.lat),
                color: (r, g, b, a),
            }
        })
        .chain(study.into_iter().flat_map(|study| {
            study.links.iter().map(|link| {
                let [r, g, b, a] = link.change.color().to_srgba_unmultiplied();
                ExportLink {
                    from: (link.from.1, link.from.0),
                    to: (link.to.1, link.to.0),
                    color: (r, g, b, a),
                }
            })
        }))
        .collect()
}

/// Draws the request's links at the export's scale.
fn draw_export_links(
    canvas: &mut [u8],
    request: &ExportRequest,
) -> Result<Vec<LinkStroke>, String> {
    rasterize_links(
        canvas,
        request.geometry,
        request.scale,
        &request.links,
        &request.control,
        request.legend.is_some(),
    )
}

/// Rasterizes the links as the live map draws them (a line plus a direction whisker, each with a
/// dark halo), in UI points scaled to the image so thickness tracks the export multiplier.
/// With `keep_strokes`, returns the area drawn so a legend can avoid it.
/// Returns `Err` if the export was canceled.
pub(crate) fn rasterize_links(
    canvas: &mut [u8],
    geometry: ViewportGeometry,
    scale: f32,
    links: &[ExportLink],
    control: &crate::export_job::ExportControl,
    keep_strokes: bool,
) -> Result<Vec<LinkStroke>, String> {
    const HALO_WIDTH: f32 = 4.0;
    let scale = scale.max(0.1);
    let rect = egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(geometry.width as f32, geometry.height as f32) / scale,
    );
    let mut strokes = Vec::new();
    for link in links {
        control.check()?;
        let from = geometry.to_pixel(link.from.0, link.from.1);
        let to = geometry.to_pixel(link.to.0, link.to.1);
        if ![from.0, from.1, to.0, to.1].iter().all(|v| v.is_finite()) {
            continue;
        }
        // Compute in UI points so offsets and direction marks scale with the
        // image. The shared live-map geometry clips the midpoint to the viewport.
        let Some(link_geometry) = crate::app::ui::map::directional_link_geometry(
            egui::pos2(from.0 / scale, from.1 / scale),
            egui::pos2(to.0 / scale, to.1 / scale),
            7.0,
            7.0,
            rect,
            None,
        ) else {
            continue;
        };
        let segments = [
            (link_geometry.start, link_geometry.end),
            (link_geometry.whisker_start, link_geometry.whisker_end),
        ];
        for (thickness, color) in [(HALO_WIDTH, (0, 0, 0, 150)), (2.0, link.color)] {
            for &(start, end) in &segments {
                control.check()?;
                let Some((start, end)) =
                    crate::app::ui::clip_line_to_rect(start, end, rect.expand(thickness))
                else {
                    continue;
                };
                let direction = end - start;
                if direction.length_sq() <= f32::EPSILON {
                    continue;
                }
                if thickness == HALO_WIDTH && keep_strokes {
                    strokes.push(LinkStroke::new(
                        start * scale,
                        end * scale,
                        HALO_WIDTH * scale * 0.5,
                    ));
                }
                let normal = egui::vec2(-direction.y, direction.x).normalized() * thickness * 0.5;
                let polygon = [start + normal, end + normal, end - normal, start - normal]
                    .map(|point| (point.x * scale, point.y * scale));
                fill_polygon_rgba_cancellable(
                    canvas,
                    geometry.width as usize,
                    geometry.height as usize,
                    &polygon,
                    color,
                    Some(&control.flag),
                );
            }
        }
    }
    control.check()?;
    Ok(strokes)
}

#[cfg(test)]
#[path = "coverage_export/label_tests.rs"]
mod label_tests;

/// Layout and atlas capture are the only operations needing the live fonts lock.
/// Retained galleys and the owned atlas remain valid if the UI changes fonts later.
fn prepare_site_labels(
    geometry: ViewportGeometry,
    labels: &[ExportLabel],
    scale: f32,
    egui_ctx: &egui::Context,
    control: &crate::export_job::ExportControl,
) -> Result<Option<PreparedSiteLabels>, String> {
    control.check()?;
    let width = geometry.width as usize;
    let height = geometry.height as usize;
    let label_scale = scale.max(0.1);
    let font_size = 12.0 * label_scale;
    let corner_radius = 2.0 * label_scale;
    let padding = 2.0 * label_scale;
    let label_offset = 14.0 * label_scale;

    // Keep the original inclusive viewport padding and source order. Projection
    // and filtering do not need to exclude the UI from its font context.
    let mut qualifying = Vec::new();
    for label in labels {
        #[cfg(test)]
        label_tests::record(label_tests::Event::Filter);
        control.check()?;
        if label.text.is_empty() {
            continue;
        }
        let center = geometry.to_pixel(label.lon, label.lat);
        if center.0 < -200.0
            || center.0 > geometry.width as f32 + 200.0
            || center.1 < -200.0
            || center.1 > geometry.height as f32 + 200.0
        {
            continue;
        }
        qualifying.push((label, center));
    }
    if qualifying.is_empty() {
        return Ok(None);
    }

    let batch = egui_ctx.fonts_mut(|fonts| {
        #[cfg(test)]
        label_tests::record(label_tests::Event::LockEntered);
        let mut laid_out = Vec::with_capacity(qualifying.len());
        for (label, center) in qualifying {
            #[cfg(test)]
            label_tests::record(label_tests::Event::Layout);
            control.check()?;
            let text_color = egui::Color32::from_rgba_unmultiplied(
                label.text_color.0,
                label.text_color.1,
                label.text_color.2,
                label.text_color.3,
            );
            let galley = fonts.layout_no_wrap(
                label.text.clone(),
                egui::FontId::proportional(font_size),
                text_color,
            );
            laid_out.push((label, center, text_color, galley));
        }
        control.check()?;
        // Layout can grow the atlas. Capture both its pixels and dimensions only
        // after every glyph is present; the tessellator must normalize to these
        // dimensions, not to the atlas size from before layout.
        let font_image = fonts.image();
        #[cfg(test)]
        label_tests::record(label_tests::Event::Snapshot(font_image.pixels.len()));
        control.check()?;
        Ok::<_, String>((laid_out, font_image))
    });
    #[cfg(test)]
    label_tests::record(label_tests::Event::LockReleased);
    let (laid_out, font_image) = batch?;
    let mut labels = Vec::with_capacity(laid_out.len());
    for (label, center, text_color, galley) in laid_out {
        control.check()?;
        let galley_size = galley.size();
        let label_center_y = center.1 + label_offset;
        let text_min_x = center.0 - galley_size.x * 0.5;
        let text_min_y = label_center_y - galley_size.y * 0.5;
        let text_max_x = text_min_x + galley_size.x;
        let text_max_y = text_min_y + galley_size.y;
        let pill = Rect {
            min_x: text_min_x - padding,
            min_y: text_min_y - padding,
            max_x: text_max_x + padding,
            max_y: text_max_y + padding,
        };
        labels.push(PreparedSiteLabel {
            pill,
            background: label.bg_color,
            text_pos: egui::pos2(text_min_x, text_min_y),
            text_color,
            galley,
        });
    }
    Ok(Some(PreparedSiteLabels {
        labels,
        font_image,
        width,
        height,
        corner_radius,
    }))
}

struct PreparedSiteLabel {
    pill: Rect,
    background: (u8, u8, u8, u8),
    text_pos: egui::Pos2,
    text_color: egui::Color32,
    galley: Arc<egui::Galley>,
}

struct PreparedSiteLabels {
    labels: Vec<PreparedSiteLabel>,
    font_image: egui::ColorImage,
    width: usize,
    height: usize,
    corner_radius: f32,
}

impl PreparedSiteLabels {
    fn bounds(&self) -> impl Iterator<Item = Rect> + '_ {
        self.labels.iter().map(|label| label.pill)
    }

    fn draw(
        &self,
        canvas: &mut [u8],
        control: &crate::export_job::ExportControl,
    ) -> Result<(), String> {
        let mut tessellator = egui::epaint::Tessellator::new(
            1.0,
            egui::epaint::TessellationOptions::default(),
            self.font_image.size,
            Default::default(),
        );
        for label in &self.labels {
            #[cfg(test)]
            label_tests::record(label_tests::Event::Raster);
            control.check()?;
            let pill = label.pill;
            // Paint each label's background and text before the next label.
            draw_rounded_rect_cancellable(
                canvas,
                self.width,
                self.height,
                (pill.min_x, pill.min_y, pill.max_x, pill.max_y),
                self.corner_radius,
                label.background,
                Some(&control.flag),
            );
            control.check()?;
            let shape =
                egui::epaint::Shape::galley(label.text_pos, label.galley.clone(), label.text_color);
            let mut mesh = egui::epaint::Mesh::default();
            tessellator.tessellate_shape(shape, &mut mesh);
            control.check()?;
            draw_font_mesh_cancellable(
                canvas,
                self.width,
                self.height,
                &mesh,
                &self.font_image,
                Some(&control.flag),
            );
            control.check()?;
        }
        Ok(())
    }
}

#[cfg(test)]
fn draw_site_labels(
    canvas: &mut [u8],
    geometry: ViewportGeometry,
    labels: &[ExportLabel],
    scale: f32,
    egui_ctx: &egui::Context,
    control: &crate::export_job::ExportControl,
) -> Result<Vec<Rect>, String> {
    let Some(labels) = prepare_site_labels(geometry, labels, scale, egui_ctx, control)? else {
        return Ok(Vec::new());
    };
    labels.draw(canvas, control)?;
    Ok(labels.bounds().collect())
}

/// What the render thread needs to work out the coverage totals itself.
///
/// The figures are deliberately *not* computed when the dialog builds the
/// request. Summing population walks every drawn cell against every loaded
/// raster, once for the whole image and again per site, which is not work the
/// UI thread may do. The render thread already holds the cells, so it does the
/// sums there, between rasterizing the coverage and placing the legend.
pub(crate) struct CoverageStatsRequest {
    pub detail: StatsDetail,
    /// Draw a card totalling the whole exported run.
    pub card: bool,
    /// The site each legend entry describes, positionally aligned with
    /// `ExportRequest::legend`'s entries and built in the same pass, so the two
    /// cannot drift apart. Empty when per-site figures were not asked for.
    pub per_site: Vec<crate::graph::models::NodeId>,
    pub thresholds: BandThresholds,
    /// Cell size the population sums scale by, so an estimate does not change
    /// with the coverage resolution.
    pub hex_res_m: f64,
    pub units: crate::app::units::UnitSystem,
    /// `None` when no population raster is loaded, in which case the figures
    /// report land area only rather than claiming a population of zero.
    pub population: Option<Arc<crate::engine::population::PopulationManager>>,
    /// The footprint these sites would reach on free-space path loss alone,
    /// which the whole-run card's percentages are measured against.
    pub free_space_centers: Arc<Vec<(f64, f64)>>,
}

/// Everything the render thread needs. Owns its data so it can outlive the frame.
pub(crate) struct ExportRequest {
    pub path: Option<PathBuf>,
    pub geometry: ViewportGeometry,
    pub base_map: BaseMap,
    map_layers: MapLayers,
    pub hexes: Arc<Vec<HexCell>>,
    /// The cells the legend's area and population figures are totalled over. These are the
    /// calculated cells, not the cluster-filtered and blurred ones in `hexes`: hidden cells are
    /// still evaluated ground and smoothing must not change the statistics.
    pub stats_hexes: Arc<Vec<HexCell>>,
    /// Strength bands for placement on RF coverage. Other overlays use area alone.
    pub legend_signal_bands: Option<BandThresholds>,
    pub legend_population: Option<Arc<crate::engine::population::PopulationManager>>,
    pub links: Vec<ExportLink>,
    pub markers: Vec<MarkerDot>,
    pub labels: Vec<ExportLabel>,
    /// Resolution multiplier the geometry was planned with. Markers and labels
    /// are drawn at their on-screen point size times this, so they stay proportionate.
    pub scale: f32,
    /// True when "Work Offline" is on, in which case no tiles are requested and
    /// the basemap is reported as omitted rather than silently blank.
    pub offline: bool,
    /// The site legend to draw over the finished image, if any.
    pub legend: Option<LegendRequest>,
    /// Coverage totals to work out and add to the legend, if any. Needs
    /// `legend` to be present: the figures are drawn as legend cards.
    pub stats: Option<CoverageStatsRequest>,
    /// Whether to copy the rendered image to the system clipboard.
    pub copy_to_clipboard: bool,
    pub control: crate::export_job::ExportControl,
}

/// What the finished export produced, so the dialog can be honest about the
/// basemap instead of just saying "done".
pub(crate) struct ExportSummary {
    pub path: Option<PathBuf>,
    pub width: u32,
    pub height: u32,
    pub tiles_requested: usize,
    pub tiles_missing: usize,
    pub basemap_note: Option<String>,
    pub legend: LegendOutcome,
    pub copied_to_clipboard: bool,
    pub clipboard_error: Option<String>,
}

/// Messages from the render thread; `Finished` is always the last one sent.
pub(crate) enum ExportMessage {
    Progress { fraction: f32, message: String },
    Finished(Box<Result<ExportSummary, String>>),
}

/// Spawns the render. Mirrors `site_export::export_image`: a plain
/// `std::thread`, progress over `mpsc`, and a repaint request so the UI notices.
pub(crate) fn spawn_export(
    request: ExportRequest,
    status_tx: Sender<ExportMessage>,
    egui_ctx: egui::Context,
) {
    std::thread::spawn(move || {
        let outcome = render_blocking(&request, &status_tx, &egui_ctx);
        let _ = status_tx.send(ExportMessage::Finished(Box::new(outcome)));
        egui_ctx.request_repaint();
    });
}

/// The whole export, run on the render thread. The basemap, coverage hexes, and links sit
/// beneath the site markers and captions. Map labels paint above callout leaders.
/// Progress fractions are fixed per phase
/// (tiles 0.02 to 0.70, hexes 0.75 to 0.95) and are only a rough guide. Cancellation is checked
/// between and inside layers and surfaces as `Err`.
fn render_blocking(
    request: &ExportRequest,
    status_tx: &Sender<ExportMessage>,
    egui_ctx: &egui::Context,
) -> Result<ExportSummary, String> {
    let report = |fraction: f32, message: &str| {
        let _ = status_tx.send(ExportMessage::Progress {
            fraction,
            message: message.to_string(),
        });
        egui_ctx.request_repaint();
    };

    request.control.check()?;
    let geometry = request.geometry;
    let width = geometry.width as usize;
    let height = geometry.height as usize;
    let pixel_count = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "requested image is too large to allocate".to_string())?;

    let background = if request.base_map == BaseMap::None {
        NO_BASEMAP_FILL
    } else {
        MISSING_TILE_FILL
    };
    let mut canvas = vec![0u8; pixel_count];
    for pixel in canvas.as_chunks_mut::<4>().0 {
        pixel.copy_from_slice(&background);
    }

    // --- Basemap ---
    let mut tiles_requested = 0;
    let mut tiles_missing = 0;
    let mut basemap_note = None;

    if request.base_map == BaseMap::None {
        basemap_note = Some("Basemap is set to None; exported over white.".to_string());
    } else if request.offline {
        basemap_note = Some(
            "Work Offline is enabled, so no basemap tiles were fetched. Map overlays \
             and coverage are drawn over a plain background."
                .to_string(),
        );
    } else {
        let (tile_zoom, count) =
            choose_tile_zoom(&geometry, request.base_map.max_zoom(), MAX_TILES);
        tiles_requested = count;
        report(
            0.02,
            &format!("Fetching {count} basemap tiles at zoom {tile_zoom}..."),
        );

        let effective_zoom = (geometry.world_size / TILE_SIZE as f64).log2();
        if f64::from(tile_zoom) < effective_zoom - 0.51 {
            basemap_note = Some(format!(
                "Basemap tiles were fetched at zoom {tile_zoom}, below the \
                 export's effective zoom of {effective_zoom:.1}, so the map \
                 imagery is upscaled. The coverage overlay is unaffected."
            ));
        }

        let fetched = fetch_tiles(
            request.base_map,
            &geometry,
            tile_zoom,
            status_tx,
            egui_ctx,
            Some(request.control.flag.clone()),
        );
        tiles_missing = tiles_requested.saturating_sub(fetched.len());
        if work_offline_now() {
            basemap_note = Some(
                "Work Offline was enabled during export; missing basemap tiles use a plain fill."
                    .to_string(),
            );
        }
        report(0.70, "Compositing basemap...");
        let _ = composite_tiles(
            &mut canvas,
            width,
            height,
            &geometry,
            tile_zoom,
            &fetched,
            Some(&request.control.flag),
        );
    }

    report(0.72, "Compositing map overlays...");
    request.map_layers.draw(&mut canvas, request)?;

    // --- Coverage hexes ---
    report(0.75, "Rasterizing coverage...");
    let coverage = request.map_layers.coverage;
    let mut projected: Vec<(f32, f32)> = Vec::with_capacity(8);
    for (index, hex) in request.hexes.iter().enumerate() {
        request.control.check()?;
        let (r, g, b, stored_alpha) = hex.color_rgba;
        let alpha = super::coverage_mesh::coverage_alpha(stored_alpha, coverage.opacity);
        if alpha == 0 {
            continue;
        }
        projected.clear();
        // `HexCell::polygon` vertices are stored as (lat, lon).
        projected.extend(
            hex.polygon
                .iter()
                .map(|&(lat, lon)| geometry.to_pixel(lon, lat)),
        );
        fill_overlay_polygon(
            &mut canvas,
            (width, height),
            &projected,
            (r, g, b, alpha),
            coverage.blend,
            Some(&request.control.flag),
        );
        request.control.check()?;

        if index % 20_000 == 19_999 {
            let done = (index + 1) as f32 / request.hexes.len().max(1) as f32;
            report(
                0.75 + 0.20 * done,
                &format!(
                    "Rasterizing coverage ({}/{})...",
                    index + 1,
                    request.hexes.len()
                ),
            );
        }
    }
    if coverage.patterns {
        request
            .map_layers
            .draw_coverage_patterns(&mut canvas, request)?;
    }

    // --- Network links, beneath the site markers and captions ---
    let link_strokes = if request.links.is_empty() {
        Vec::new()
    } else {
        report(0.95, "Drawing network links...");
        draw_export_links(&mut canvas, request)?
    };

    // --- Node markers ---
    let mut site_symbols = Vec::new();
    if !request.markers.is_empty() {
        report(0.95, "Drawing site markers...");
        // Markers keep their on-screen size in points, so they scale with the
        // multiplier and stay legible on the larger canvas.
        let marker_scale = request.scale.max(0.1);
        let radius = (MARKER_RADIUS_PX + MARKER_OUTLINE_PX) * marker_scale;
        for marker in &request.markers {
            request.control.check()?;
            let center = geometry.to_pixel(marker.lon, marker.lat);
            site_symbols.push(Rect::from_top_left(
                center.0 - radius,
                center.1 - radius,
                (radius * 2.0, radius * 2.0),
            ));
            draw_marker_dot(
                &mut canvas,
                width,
                height,
                center,
                MARKER_RADIUS_PX * marker_scale,
                MARKER_OUTLINE_PX * marker_scale,
                marker.fill,
            );
        }
    }

    // Measure labels before placement. Paint them after any callout leaders
    // so the label background and glyphs stay above crossings.
    let mut labels = prepare_site_labels(
        geometry,
        &request.labels,
        request.scale,
        egui_ctx,
        &request.control,
    )?;
    let labels_above_leaders = request
        .legend
        .as_ref()
        .is_some_and(|legend| legend.style == LegendStyle::Callout && !legend.entries.is_empty());
    if !labels_above_leaders && let Some(labels) = labels.take() {
        report(0.96, "Drawing site labels...");
        labels.draw(&mut canvas, &request.control)?;
    }

    // --- Site legend ---
    // Built from the same hexes and markers that were just drawn, so the
    // placement search sees exactly the image the reader will.
    let legend_request = match (&request.legend, &request.stats) {
        (Some(legend), Some(stats)) => {
            report(0.96, "Totalling evaluated footprint and population...");
            let mut legend = legend.clone();
            apply_coverage_stats_cancellable(
                stats,
                &request.stats_hexes,
                &mut legend,
                Some(&request.control),
            );
            request.control.check()?;
            Some(legend)
        }
        (Some(legend), None) => Some(legend.clone()),
        (None, _) => None,
    };
    let legend = match &legend_request {
        Some(legend) if !legend.entries.is_empty() || legend.summary.is_some() => {
            report(0.965, "Placing the site legend...");
            let mut mask = CoverageMask::build_cancellable(
                &geometry,
                if coverage.opacity > 0.0 {
                    &request.hexes
                } else {
                    &[]
                },
                &request.markers,
                request.scale,
                request.legend_signal_bands,
                Some(&request.control),
            );
            mask.set_site_symbol_bounds(site_symbols);
            if let Some(labels) = &labels {
                mask.set_site_label_bounds(labels.bounds().collect());
            }
            mask.set_link_strokes(link_strokes, geometry.height, &request.control);
            if let Some(population) = &request.legend_population {
                let tiles = population.loaded_tiles();
                if !tiles.is_empty() {
                    mask.sample_population(geometry, &request.control, |lat, lon| {
                        tiles
                            .iter()
                            .find_map(|tile| tile.population_density_at_point(lat, lon))
                    });
                }
            }
            request.control.check()?;
            crate::app::coverage_legend::draw_legend_cancellable(
                &mut crate::app::coverage_legend::Canvas::new(&mut canvas, width, height),
                &geometry,
                legend,
                &mask,
                request.scale,
                egui_ctx,
                Some(&request.control),
            )
        }
        _ => LegendOutcome::default(),
    };
    if labels_above_leaders && let Some(labels) = &labels {
        labels.draw(&mut canvas, &request.control)?;
    }

    request.control.check()?;
    let mut copied_to_clipboard = false;
    let mut clipboard_error = None;
    if request.copy_to_clipboard {
        report(0.975, "Copying image to clipboard...");
        match copy_rgba_to_clipboard(geometry.width as usize, geometry.height as usize, &canvas) {
            Ok(()) => copied_to_clipboard = true,
            Err(e) => {
                if request.path.is_none() {
                    return Err(format!("Could not copy image to clipboard: {e}"));
                }
                clipboard_error = Some(e);
            }
        }
    }

    if let Some(path) = &request.path {
        report(0.985, "Encoding image...");
        write_image_cancellable(
            path,
            geometry.width,
            geometry.height,
            canvas,
            &request.control,
        )?;
    }

    request.control.check()?;
    Ok(ExportSummary {
        path: request.path.clone(),
        width: geometry.width,
        height: geometry.height,
        tiles_requested,
        tiles_missing,
        basemap_note,
        legend,
        copied_to_clipboard,
        clipboard_error,
    })
}

/// Render the selected basemap once for all heights of a saved height study.
/// Reuses the regular image export's tile cap and sampling, and checks the
/// study's cancellation flag before starting each tile and canvas row.
pub(crate) fn render_study_basemap(
    geometry: ViewportGeometry,
    base_map: BaseMap,
    offline: bool,
    cancel: Arc<AtomicU64>,
    egui_ctx: &egui::Context,
) -> Result<(Vec<u8>, Option<String>), String> {
    let width = geometry.width as usize;
    let height = geometry.height as usize;
    let pixel_count = width
        .checked_mul(height)
        .and_then(|count| count.checked_mul(4))
        .ok_or_else(|| "The study basemap is too large to allocate".to_string())?;
    let offline = offline || work_offline_now();
    let color = if base_map == BaseMap::None || offline {
        NO_BASEMAP_FILL
    } else {
        MISSING_TILE_FILL
    };
    let mut canvas = vec![0; pixel_count];
    for pixel in canvas.as_chunks_mut::<4>().0 {
        pixel.copy_from_slice(&color);
    }
    if base_map == BaseMap::None {
        return Ok((canvas, None));
    }
    if offline {
        return Ok((
            canvas,
            Some("Work Offline is on; the export uses a plain background.".to_string()),
        ));
    }
    if cancel.load(Ordering::Relaxed) != 1 {
        return Err("Export canceled.".to_string());
    }
    let (tile_zoom, requested) = choose_tile_zoom(&geometry, base_map.max_zoom(), MAX_TILES);
    let (status_tx, _status_rx) = std::sync::mpsc::channel();
    let fetched = fetch_tiles(
        base_map,
        &geometry,
        tile_zoom,
        &status_tx,
        egui_ctx,
        Some(cancel.clone()),
    );
    if work_offline_now() {
        return Ok((
            vec![255; pixel_count],
            Some(
                "Work Offline was enabled during export; the export uses a plain background."
                    .to_string(),
            ),
        ));
    }
    if cancel.load(Ordering::Relaxed) != 1
        || !composite_tiles(
            &mut canvas,
            width,
            height,
            &geometry,
            tile_zoom,
            &fetched,
            Some(&cancel),
        )
    {
        return Err("Export canceled.".to_string());
    }
    if work_offline_now() {
        return Ok((
            vec![255; pixel_count],
            Some(
                "Work Offline was enabled during export; the export uses a plain background."
                    .to_string(),
            ),
        ));
    }
    let missing = requested.saturating_sub(fetched.len());
    let note =
        (missing > 0).then(|| format!("{missing} of {requested} basemap tiles were unavailable."));
    Ok((canvas, note))
}

/// Downloads the covering tiles, returning the ones that arrived.
fn fetch_tiles(
    base_map: BaseMap,
    geometry: &ViewportGeometry,
    tile_zoom: u8,
    status_tx: &Sender<ExportMessage>,
    egui_ctx: &egui::Context,
    cancel: Option<Arc<AtomicU64>>,
) -> HashMap<(i64, i64), image::RgbaImage> {
    let (left, top, right, bottom) = tile_range(geometry, tile_zoom);
    let coordinates: Vec<(i64, i64)> = (left..=right)
        .flat_map(|x| (top..=bottom).map(move |y| (x, y)))
        .collect();
    let total = coordinates.len();
    if total == 0 {
        return HashMap::new();
    }

    let coordinates = Arc::new(coordinates);
    let next = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..TILE_WORKERS.min(total) {
        let coordinates = coordinates.clone();
        let next = next.clone();
        let done = done.clone();
        let progress_tx = status_tx.clone();
        let progress_ctx = egui_ctx.clone();
        let cancel = cancel.clone();
        handles.push(std::thread::spawn(
            move || -> Vec<((i64, i64), image::RgbaImage)> {
                let Ok(client) = reqwest::blocking::Client::builder()
                    .user_agent("ridgecast/0.1 (desktop map client)")
                    .timeout(std::time::Duration::from_secs(15))
                    .build()
                else {
                    return Vec::new();
                };
                let mut fetched = Vec::new();
                loop {
                    if cancel
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed) != 1)
                    {
                        break;
                    }
                    if work_offline_now() {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&(x, y)) = coordinates.get(index) else {
                        break;
                    };
                    let url = base_map.tile_url(i32::from(tile_zoom), x, y);
                    if work_offline_now() {
                        break;
                    }
                    let image = crate::map::tiles::fetch_tile_image(&client, &url);

                    let completed = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if completed.is_multiple_of(10) || completed == total {
                        let _ = progress_tx.send(ExportMessage::Progress {
                            // Tile fetching owns the first 70% of the bar.
                            fraction: 0.02 + 0.68 * (completed as f32 / total as f32),
                            message: format!("Fetching basemap tiles ({completed}/{total})..."),
                        });
                        progress_ctx.request_repaint();
                    }
                    if let Some(image) = image {
                        fetched.push(((x, y), image));
                    }
                }
                fetched
            },
        ));
    }

    let mut tiles = HashMap::with_capacity(total);
    for handle in handles {
        for (key, image) in handle.join().unwrap_or_default() {
            tiles.insert(key, image);
        }
    }
    tiles
}

/// Re-read at each tile because the user can switch Work Offline on mid-export.
fn work_offline_now() -> bool {
    crate::engine::download_tracker::control_state()
        == crate::engine::download_tracker::DownloadControlState::Offline
}

/// Resamples the fetched tiles into the canvas. Returns `false` only if `cancel` fired; missing
/// tiles just leave the background fill in place.
pub(super) fn composite_tiles(
    canvas: &mut [u8],
    width: usize,
    height: usize,
    geometry: &ViewportGeometry,
    tile_zoom: u8,
    tiles: &HashMap<(i64, i64), image::RgbaImage>,
    cancel: Option<&AtomicU64>,
) -> bool {
    if tiles.is_empty() {
        return true;
    }
    let tile_world = (TILE_SIZE as f64) * 2.0f64.powi(i32::from(tile_zoom));
    let ratio = tile_world / geometry.world_size;

    for y in 0..height {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed) != 1) {
            return false;
        }
        // Tiles are contiguous along a row, so the lookup is cached and only
        // re-done when the row crosses into the next tile column. The key is
        // tracked separately from the hit so a missing tile is not re-looked-up
        // for every pixel it covers.
        let mut cached_key: Option<(i64, i64)> = None;
        let mut cached_tile: Option<&image::RgbaImage> = None;
        let world_y = (geometry.y0 + y as f64 + 0.5) * ratio;
        let tile_y = (world_y / TILE_SIZE as f64).floor();

        for x in 0..width {
            let world_x = (geometry.x0 + x as f64 + 0.5) * ratio;
            let tile_x = (world_x / TILE_SIZE as f64).floor();
            let key = (tile_x as i64, tile_y as i64);

            if cached_key != Some(key) {
                cached_key = Some(key);
                cached_tile = tiles.get(&key);
            }
            let Some(tile) = cached_tile else { continue };

            let sample = sample_bilinear(
                tile,
                (world_x - tile_x * TILE_SIZE as f64) as f32,
                (world_y - tile_y * TILE_SIZE as f64) as f32,
            );
            let offset = (y * width + x) * 4;
            canvas[offset..offset + 4].copy_from_slice(&sample);
        }
    }
    true
}

/// Test shim for `write_image_cancellable` with a control that is never canceled.
#[cfg(test)]
fn write_image(path: &Path, width: u32, height: u32, pixels: Vec<u8>) -> Result<(), String> {
    write_image_cancellable(
        path,
        width,
        height,
        pixels,
        &crate::export_job::ExportControl::default(),
    )
}
/// Writes the canvas as PNG, or as JPEG (alpha dropped) when the user typed a `.jpg`/`.jpeg`
/// extension. The file is published through `ExportControl::publish`, so a canceled or failed
/// write never replaces an existing file at `path`.
fn write_image_cancellable(
    path: &Path,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    control: &crate::export_job::ExportControl,
) -> Result<(), String> {
    let rgba = image::RgbaImage::from_raw(width, height, pixels)
        .ok_or("internal error: pixel buffer does not match image size")?;
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    let (image, format) =
        if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") {
            (
                image::DynamicImage::ImageRgb8(image::DynamicImage::ImageRgba8(rgba).to_rgb8()),
                image::ImageFormat::Jpeg,
            )
        } else {
            (
                image::DynamicImage::ImageRgba8(rgba),
                image::ImageFormat::Png,
            )
        };
    control.publish(path, |temporary| {
        let file = std::fs::File::create(temporary).map_err(|error| error.to_string())?;
        image
            .write_to(&mut control.writer(file), format)
            .map_err(|error| error.to_string())
    })
}

/// Copies RGBA pixel data to the system clipboard as an image.
pub(crate) fn copy_rgba_to_clipboard(
    width: usize,
    height: usize,
    rgba_pixels: &[u8],
) -> Result<(), String> {
    let mut clipboard =
        arboard::Clipboard::new().map_err(|e| format!("Could not access system clipboard: {e}"))?;
    clipboard
        .set_image(arboard::ImageData {
            width,
            height,
            bytes: std::borrow::Cow::Borrowed(rgba_pixels),
        })
        .map_err(|e| format!("Could not copy image to clipboard: {e}"))
}

/// Reads an image from disk and copies it to the system clipboard.
pub(crate) fn copy_image_file_to_clipboard(path: &Path) -> Result<(), String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    let decoded = image::load_from_memory(&bytes)
        .map_err(|e| format!("Could not decode {}: {e}", path.display()))?;
    let rgba = decoded.to_rgba8();
    copy_rgba_to_clipboard(rgba.width() as usize, rgba.height() as usize, &rgba)
}

/// Test shim for `apply_coverage_stats_cancellable` with no cancellation.
#[cfg(test)]
fn apply_coverage_stats(
    stats: &CoverageStatsRequest,
    hexes: &[HexCell],
    legend: &mut LegendRequest,
) {
    apply_coverage_stats_cancellable(stats, hexes, legend, None);
}

/// Keep each requested owner's original cell order. The render worker owns
/// this temporary reference inventory; no polygon or result payload is copied.
fn partition_owner_cells<'a>(
    hexes: &'a [HexCell],
    requested: &[crate::graph::models::NodeId],
    control: Option<&crate::export_job::ExportControl>,
) -> Option<std::collections::HashMap<crate::graph::models::NodeId, Vec<&'a HexCell>>> {
    if control.is_some_and(|job| job.canceled()) {
        return None;
    }
    let mut wanted = std::collections::HashSet::new();
    for &owner in requested {
        #[cfg(test)]
        partition_tests::record_requested_visit();
        if control.is_some_and(|job| job.canceled()) {
            return None;
        }
        wanted.insert(owner);
    }
    let mut partitions: std::collections::HashMap<_, Vec<_>> = Default::default();
    if wanted.is_empty() {
        return Some(partitions);
    }
    for cell in hexes {
        #[cfg(test)]
        partition_tests::record_partition_visit();
        if control.is_some_and(|job| job.canceled()) {
            return None;
        }
        if let Some(owner) = coverage_stats::cell_owner(cell)
            && wanted.contains(&owner)
        {
            partitions.entry(owner).or_default().push(cell);
        }
    }
    Some(partitions)
}

/// Works out the coverage totals and folds them into the legend.
///
/// Runs on the export's render thread. The whole-run tally is computed first
/// even when only per-site figures were asked for, because it is the
/// denominator a site's share is reported against -- a site's own free-space
/// footprint is not recoverable from a run that deduplicated it across nodes.
/// If `control` is canceled it returns early with the legend partly filled; the caller then
/// observes the cancellation itself.
fn apply_coverage_stats_cancellable(
    stats: &CoverageStatsRequest,
    hexes: &[HexCell],
    legend: &mut LegendRequest,
    control: Option<&crate::export_job::ExportControl>,
) {
    let population = stats.population.as_deref();
    let run = coverage_stats::tally_cancellable(
        hexes,
        |_| true,
        &stats.free_space_centers,
        stats.thresholds,
        population,
        stats.hex_res_m,
        control,
    );

    if stats.card {
        let mut lines = vec!["Whole-run evaluation".to_string()];
        lines.extend(run.lines(stats.detail, stats.units, Some(run.free_space_basis())));
        legend.summary = Some(lines);
    }

    // `zip` stops at the shorter side, which is what keeps a mismatch between
    // the two lists from captioning a site with another site's coverage.
    let network = run.as_basis(Basis::NETWORK);
    let caption_count = legend.entries.len().min(stats.per_site.len());
    let Some(partitions) = partition_owner_cells(hexes, &stats.per_site[..caption_count], control)
    else {
        return;
    };
    for (entry, &node_id) in legend.entries.iter_mut().zip(stats.per_site.iter()) {
        if control.is_some_and(|job| job.canceled()) {
            return;
        }
        let owned = partitions.get(&node_id).map_or(&[][..], Vec::as_slice);
        let site = coverage_stats::tally_from_cells_cancellable(
            owned.iter().copied(),
            |_| true,
            &[],
            stats.thresholds,
            population,
            stats.hex_res_m,
            control,
        );
        entry
            .lines
            .extend(site.lines(stats.detail, stats.units, Some(network)));
    }
}

// ---------------------------------------------------------------------------
// Dialog state and UI
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum ExportFraming {
    #[default]
    FitCoverage,
    CurrentMap,
}

struct CoverageCrop {
    cells: Weak<Vec<HexCell>>,
    opacity: f32,
    bounds: Arc<OnceLock<Option<GeographicBounds>>>,
}

impl CoverageCrop {
    fn bounds_for(
        scan: &mut Option<Self>,
        cells: Arc<Vec<HexCell>>,
        opacity: f32,
        ctx: &egui::Context,
    ) -> Result<GeographicBounds, PlanError> {
        if cells.is_empty() || opacity <= 0.0 {
            return Err(PlanError::NoVisibleCoverage);
        }
        if let Some(crop) = scan {
            // Keep at most one scan in flight if the result or opacity changes.
            let bounds = crop
                .bounds
                .get()
                .ok_or(PlanError::WaitingForCoverageBounds)?;
            if crop.cells.as_ptr() == Arc::as_ptr(&cells) && crop.opacity == opacity {
                return bounds.ok_or(PlanError::NoVisibleCoverage);
            }
        }

        let bounds = Arc::new(OnceLock::new());
        *scan = Some(Self {
            cells: Arc::downgrade(&cells),
            opacity,
            bounds: bounds.clone(),
        });
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = bounds.set(drawable_coverage_bounds(&cells, opacity));
            ctx.request_repaint();
        });
        Err(PlanError::WaitingForCoverageBounds)
    }
}

fn drawable_coverage_bounds(cells: &[HexCell], opacity: f32) -> Option<GeographicBounds> {
    RidgeCastApp::coverage_polygon_bounds(cells.iter().filter(|cell| {
        cell.polygon.len() >= 3
            && super::coverage_mesh::coverage_alpha(cell.color_rgba.3, opacity) > 0
    }))
}

/// Dialog and in-flight-render state.
///
/// Kept in a process global rather than on `RidgeCastApp` so the feature adds
/// no fields to that struct's (explicitly enumerated) constructor. This follows
/// `engine::download_tracker`, which holds its own cross-thread state the same
/// way.
struct ExportState {
    open: bool,
    scale: ExportScale,
    framing: ExportFraming,
    crop: Option<CoverageCrop>,
    include_links: bool,
    include_markers: bool,
    include_labels: bool,
    include_legend: bool,
    /// An explicit field selection. Otherwise the defaults follow display units.
    legend_facts: Option<SiteFactSelection>,
    legend_attributes: BTreeSet<String>,
    legend_style: LegendStyle,
    /// False until the user works the style toggle. While it is false the style
    /// follows the selection -- callouts once more than one site is in play --
    /// so the common case needs no decision, and a deliberate choice is never
    /// undone by clicking a different node afterwards.
    legend_style_chosen: bool,
    /// Whether the displayed RF run records which site won each cell.
    owners_recorded: bool,
    destination_overlay: Option<ExportedOverlay>,
    /// Draw a card totalling the whole image's coverage.
    include_stats_card: bool,
    /// Add each captioned site's own coverage to its caption.
    include_site_stats: bool,
    stats_detail: StatsDetail,
    running: bool,
    progress: f32,
    status: String,
    /// The file the last successful export wrote, so it can be opened or
    /// revealed without the user retyping the path.
    last_output: Option<PathBuf>,
    receiver: Option<Receiver<ExportMessage>>,
    control: crate::export_job::ExportControl,
}

impl Default for ExportState {
    fn default() -> Self {
        Self {
            open: false,
            scale: ExportScale::default(),
            framing: ExportFraming::default(),
            crop: None,
            include_links: false,
            include_markers: true,
            include_labels: true,
            include_legend: false,
            legend_facts: None,
            legend_attributes: BTreeSet::new(),
            legend_style: LegendStyle::default(),
            legend_style_chosen: false,
            owners_recorded: false,
            destination_overlay: None,
            include_stats_card: false,
            include_site_stats: false,
            stats_detail: StatsDetail::default(),
            running: false,
            progress: 0.0,
            status: String::new(),
            last_output: None,
            receiver: None,
            control: Default::default(),
        }
    }
}

static EXPORT_STATE: LazyLock<Mutex<ExportState>> =
    LazyLock::new(|| Mutex::new(ExportState::default()));

/// Opens the export dialog. Called from the menu bar.
pub(crate) fn open_dialog() {
    if let Ok(mut state) = EXPORT_STATE.lock() {
        state.open = true;
        if !state.running {
            state.status.clear();
            state.progress = 0.0;
        }
    }
}

/// True while a render is in flight, so the menu can say so.
pub(crate) fn is_running() -> bool {
    EXPORT_STATE
        .lock()
        .map(|state| state.running)
        .unwrap_or(false)
}

pub(crate) fn dialog_is_open() -> bool {
    EXPORT_STATE.lock().is_ok_and(|state| state.open)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExportedOverlay {
    Rf(u64),
    HeightImpact(usize),
}

impl RidgeCastApp {
    /// Coverage currently painted on the map: the height-study impact cells while those are
    /// shown, otherwise the post-processed cache when one exists, otherwise the raw one. Matches
    /// what `ui::map` draws.
    pub(crate) fn exportable_coverage(&self) -> &[HexCell] {
        match self.exported_overlay() {
            Some(ExportedOverlay::HeightImpact(_)) => &self.height_study.impact_cells,
            Some(ExportedOverlay::Rf(_)) => self
                .coverage_display
                .processed_coverage_cache
                .as_deref()
                .unwrap_or(&self.coverage_display.cache),
            None => &[],
        }
    }

    fn exported_overlay(&self) -> Option<ExportedOverlay> {
        use super::coverage_workspace::ActiveCoverageOverlay;
        match self.active_coverage_overlay() {
            ActiveCoverageOverlay::HeightImpact => Some(ExportedOverlay::HeightImpact(
                Arc::as_ptr(&self.height_study.impact_cells) as usize,
            )),
            ActiveCoverageOverlay::PacketDelivery => None,
            ActiveCoverageOverlay::Rf => self
                .current_full_coverage()
                .map(|run| ExportedOverlay::Rf(run.version)),
        }
    }

    /// Same selection as `exportable_coverage`, but as a shared `Arc` the render thread can keep
    /// without copying the cells.
    fn exportable_coverage_snapshot(&self) -> Arc<Vec<HexCell>> {
        if self.height_study.show_impact {
            return self.height_study.impact_cells.clone();
        }
        self.coverage_display
            .processed_coverage_cache
            .as_ref()
            .cloned()
            .unwrap_or_else(|| self.coverage_display.cache.clone())
    }

    /// Draws the export dialog and applies render-thread messages; called every frame.
    pub(crate) fn show_coverage_export_window(&mut self, ui: &mut egui::Ui) {
        // Take the state out for the frame so the lock is never held across
        // egui callbacks; it is put back before returning.
        let Ok(mut guard) = EXPORT_STATE.lock() else {
            return;
        };
        let mut state = std::mem::take(&mut *guard);
        drop(guard);

        drain_messages(&mut state);

        if state.open {
            self.draw_export_window(ui, &mut state);
        }
        if state.running {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(200));
        }

        if let Ok(mut guard) = EXPORT_STATE.lock() {
            *guard = state;
        }
    }

    /// Dialog body. Starting an export gathers everything the render thread needs into an owned
    /// `ExportRequest` here on the UI thread, then hands it to `spawn_export`.
    fn draw_export_window(&mut self, ui: &mut egui::Ui, state: &mut ExportState) {
        let connectivity_scores = self.connectivity_scores(true);
        let map_zoom = self.map_manager.memory.zoom();
        let hex_count = self.exportable_coverage().len();
        let overlay = self.exported_overlay();
        state.owners_recorded = matches!(overlay, Some(ExportedOverlay::Rf(_)))
            && self
                .current_full_coverage()
                .is_some_and(|run| run.records_owners());
        let owners_recorded = state.owners_recorded;

        let mut open = state.open;
        let mut start_export = false;
        let mut start_clipboard_export = false;
        let mut plan = Err(PlanError::NoViewport);
        let mut legend_subjects = Vec::new();
        let destination_dialog = egui::Id::new("coverage-export-destination");
        let choosing_destination = file_dialog::is_pending(ui.ctx(), destination_dialog);

        window_layout::fit_to_contents(
            egui::Window::new("Export Coverage Image")
                .open(&mut open)
                .collapsible(false)
                .default_width(460.0)
                .min_width(380.0),
            ui.ctx(),
        )
            .show(ui.ctx(), |ui| {
                window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::CoverageExport);
                    if self.active_coverage_overlay() == super::coverage_workspace::ActiveCoverageOverlay::PacketDelivery {
                        ui.label("The map is showing Packet Delivery probabilities. Restore RF coverage to save a coverage image.");
                        if ui.button("Show RF coverage")
                            .on_hover_text("Restore the RF coverage layer for the image. The Packet Delivery results stay available in their window.")
                            .clicked()
                        {
                            self.packet_delivery.hide_probability_overlay();
                            ui.ctx().request_repaint();
                        }
                    } else if matches!(overlay, Some(ExportedOverlay::HeightImpact(_))) {
                        ui.label("Height Study impact map");
                    } else if let Some(run) = self.current_full_coverage() {
                        ui.label(format!("RF coverage · {}", run.scope()));
                    } else {
                        ui.label("Wait for a completed RF coverage run to export an image.");
                    }
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Image area:");
                        ui.radio_value(&mut state.framing, ExportFraming::FitCoverage, "Fit Coverage")
                            .on_hover_text("Crop the image to the drawn coverage, including areas outside the current view.");
                        ui.radio_value(&mut state.framing, ExportFraming::CurrentMap, "Current Map")
                            .on_hover_text("Export the map area currently on screen. Pan and zoom to frame it.");
                    });
                    if state.framing == ExportFraming::CurrentMap {
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .add_enabled(self.has_evaluation_range(), egui::Button::new("Fit to Selection Range"))
                                .on_hover_text("Fit the viewport to the current selection’s configured evaluation radii.")
                                .on_disabled_hover_text("Add a site, or select an FCC station in Advanced.")
                                .clicked()
                            {
                                self.fit_to_coverage_range();
                                ui.ctx().request_repaint();
                            }
                            let fit_blocker = self.fit_overlay_blocker();
                            if ui
                                .add_enabled(fit_blocker.is_none(), egui::Button::new("Fit to Visible Coverage"))
                                .on_hover_text("Pan and zoom the map to show the active coverage overlay.")
                                .on_disabled_hover_text(fit_blocker.unwrap_or_default())
                                .clicked()
                            {
                                self.fit_to_visible_coverage(ui.ctx());
                                ui.ctx().request_repaint();
                            }
                        });
                    }
                    ui.add_space(6.0);

                    ui.horizontal_wrapped(|ui| {
                        ui.label("Resolution:");
                        for scale in ExportScale::ALL {
                            ui.radio_value(&mut state.scale, scale, scale.label())
                                .on_hover_text("Multiply the image's pixel dimensions while keeping the same area.");
                        }
                    });

                    plan = match state.framing {
                        ExportFraming::FitCoverage if hex_count == 0 => Err(PlanError::NoVisibleCoverage),
                        ExportFraming::FitCoverage => CoverageCrop::bounds_for(
                            &mut state.crop,
                            self.exportable_coverage_snapshot(),
                            self.coverage_settings.opacity,
                            ui.ctx(),
                        ).and_then(|bounds| plan_coverage_crop(
                            bounds,
                            self.map_viewport_size.unwrap_or(egui::vec2(800.0, 600.0)),
                            state.scale.factor(),
                        )),
                        ExportFraming::CurrentMap => self.visible_bounds
                            .ok_or(PlanError::NoViewport)
                            .and_then(|bounds| plan_viewport(bounds, map_zoom, state.scale.factor())),
                    };

                    ui.add_space(4.0);
                    match &plan {
                        Ok(geometry) => {
                            ui.label(format!(
                                "Output: {} x {} px ({:.1} MP)",
                                geometry.width,
                                geometry.height,
                                geometry.total_pixels() as f64 / 1.0e6,
                            ));
                            let (tile_zoom, tile_count) =
                                if self.map_manager.base_map == BaseMap::None {
                                    (0, 0)
                                } else {
                                    choose_tile_zoom(
                                        geometry,
                                        self.map_manager.base_map.max_zoom(),
                                        MAX_TILES,
                                    )
                                };
                            if tile_count > 0 {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Basemap: {} tiles at zoom {tile_zoom}",
                                        tile_count
                                    ))
                                    .color(ui.visuals().weak_text_color()),
                                );
                            }
                        }
                        Err(PlanError::WaitingForCoverageBounds) => {
                            ui.label(PlanError::WaitingForCoverageBounds.message());
                        }
                        Err(error) => {
                            ui.colored_label(egui::Color32::from_rgb(220, 90, 60), error.message());
                        }
                    }
                    ui.label(
                        egui::RichText::new(format!("Coverage: {hex_count} cells"))
                            .color(ui.visuals().weak_text_color()),
                    );

                    ui.add_space(6.0);
                    ui.checkbox(&mut state.include_links, "Show links")
                        .on_hover_text(LINKS_HOVER);
                    ui.checkbox(&mut state.include_markers, "Include site markers")
                        .on_hover_text(MARKER_HOVER);

                    let label_checkbox = ui.add_enabled(
                        self.node_name_view != NodeNameView::IconOnly,
                        egui::Checkbox::new(&mut state.include_labels, "Include site labels"),
                    ).on_disabled_hover_text("Switch the map from icons only to a view with names to include labels.");
                    if self.node_name_view == NodeNameView::IconOnly {
                        label_checkbox.on_hover_text(
                            "Node Names are currently set to Icon Only under View in the menu bar.",
                        );
                    } else {
                        label_checkbox.on_hover_text(LABEL_HOVER);
                    }

                    ui.add_space(6.0);
                    let selection_drives_legend;
                    (legend_subjects, selection_drives_legend) = self.legend_subject_ids(plan.as_ref().ok().copied());
                    let legend_checkbox = ui.add_enabled(
                        !legend_subjects.is_empty(),
                        egui::Checkbox::new(&mut state.include_legend, "Include site legend"),
                    ).on_disabled_hover_text("There are no visible sites to list in the legend.");
                    if legend_subjects.is_empty() {
                        legend_checkbox.on_hover_text(
                            "No sites are selected, and none are inside the image.",
                        );
                    } else {
                        legend_checkbox.on_hover_text(LEGEND_HOVER);
                    }
                    let captioning_sites = state.include_legend && !legend_subjects.is_empty();

                    if captioning_sites {
                        // Until the user works the toggle themselves, the shape
                        // follows what is being described: one site reads fine
                        // as a box, several need a line each to their marker.
                        if !state.legend_style_chosen {
                            state.legend_style = if legend_subjects.len() > 1 {
                                LegendStyle::Callout
                            } else {
                                LegendStyle::Box
                            };
                        }

                        ui.group(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Describing {} site{}{}",
                                    legend_subjects.len().min(MAX_LEGEND_ENTRIES),
                                    if legend_subjects.len() == 1 { "" } else { "s" },
                                    if legend_subjects.len() > MAX_LEGEND_ENTRIES {
                                        format!(" of {}", legend_subjects.len())
                                    } else {
                                        String::new()
                                    },
                                ))
                                .strong(),
                            )
                            .on_hover_text(if selection_drives_legend {
                                "The selected sites."
                            } else {
                                "Sites from the exported coverage run or inside the image."
                            });

                            ui.horizontal(|ui| {
                                ui.label("Layout:");
                                let mut as_callout = state.legend_style == LegendStyle::Callout;
                                if toggle_switch::toggle_switch(
                                    ui,
                                    &mut as_callout,
                                    LegendStyle::Box.label(),
                                    LegendStyle::Callout.label(),
                                )
                                .on_hover_text(LEGEND_STYLE_HOVER)
                                .changed()
                                {
                                    state.legend_style = if as_callout {
                                        LegendStyle::Callout
                                    } else {
                                        LegendStyle::Box
                                    };
                                    state.legend_style_chosen = true;
                                }
                            });

                            ui.add_space(4.0);
                            ui.label("Show under each site name:");
                            let available_attributes: BTreeSet<_> = legend_subjects.iter()
                                .take(MAX_LEGEND_ENTRIES)
                                .filter_map(|&id| self.mesh.get_node(id))
                                .flat_map(|node| &node.attributes)
                                .filter(|(_, value)| !value.trim().is_empty())
                                .map(|(key, _)| key.as_str())
                                .collect();
                            site_facts::picker(ui, &mut state.legend_facts, self.unit_system,
                                &available_attributes, &mut state.legend_attributes);
                            if state.legend_facts.as_ref().is_some_and(SiteFactSelection::is_empty)
                                && !available_attributes.iter().any(|&key| state.legend_attributes.contains(key))
                            {
                                ui.label(
                                    egui::RichText::new(
                                        "Only the site name will be captioned.",
                                    )
                                    .color(ui.visuals().weak_text_color()),
                                );
                            }
                        });
                    }

                    // Outside the legend group on purpose. A card totalling the
                    // whole image describes the coverage, not any site, so it
                    // has to be available on an export that captions nothing --
                    // one with no sites in the viewport, or with the legend off.
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("Evaluation figures").strong());
                    ui.checkbox(&mut state.include_stats_card, "Add an evaluation stats card")
                        .on_hover_text(STATS_CARD_HOVER);

                    let site_stats_available = owners_recorded && captioning_sites;
                    ui.add_enabled(
                        site_stats_available,
                        egui::Checkbox::new(
                            &mut state.include_site_stats,
                            "Add each site's winning footprint",
                        ),
                    ).on_disabled_hover_text("Include a site legend and calculate coverage with site ownership to add statistics.")
                    .on_hover_text(if !captioning_sites {
                        SITE_STATS_NEEDS_LEGEND_HOVER
                    } else if !owners_recorded {
                        SITE_STATS_UNAVAILABLE_HOVER
                    } else {
                        SITE_STATS_HOVER
                    });

                    if state.include_stats_card || (state.include_site_stats && site_stats_available)
                    {
                        ui.horizontal(|ui| {
                            ui.label("Detail:");
                            egui::ComboBox::from_id_salt("coverage_stats_detail")
                                .selected_text(state.stats_detail.label())
                                .show_ui(ui, |ui| {
                                    for detail in StatsDetail::ALL {
                                        ui.selectable_value(
                                            &mut state.stats_detail,
                                            detail,
                                            detail.label(),
                                        )
                                        .on_hover_text(detail.hover());
                                    }
                                })
                                .response
                                .on_hover_text(STATS_DETAIL_HOVER);
                        });
                        if !self.population_manager.has_loaded_data() {
                            ui.label(
                                egui::RichText::new(
                                    "No population raster is loaded, so only the evaluated footprint will be reported.",
                                )
                                .color(ui.visuals().weak_text_color()),
                            );
                        }
                    }

                    ui.add_space(6.0);
                    let offline = crate::engine::download_tracker::control_state()
                        == crate::engine::download_tracker::DownloadControlState::Offline;
                    if offline && self.map_manager.base_map != BaseMap::None {
                        ui.colored_label(
                            egui::Color32::from_rgb(220, 160, 60),
                            "Work Offline is enabled. Map overlays and coverage will \
                             be drawn over a plain background.",
                        );
                    }

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(4.0);

                    if state.running {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.add(
                                egui::ProgressBar::new(state.progress)
                                    .desired_width(220.0)
                                    .show_percentage(),
                            );
                        });
                        ui.label(&state.status);
                        if ui.button("Cancel export").on_hover_text("Stop fetching, drawing, and encoding. Keep any earlier completed destination.").clicked() { state.control.cancel(); }
                    } else {
                        let waiting_connectivity = state.include_links && self.link_view_mode == LinkViewMode::ConnectivityPotential && connectivity_scores.is_none();
                        let can_export = plan.is_ok() && hex_count > 0 && !choosing_destination && !waiting_connectivity;
                        if waiting_connectivity { ui.label("Waiting for connectivity potential before exporting link colors…"); }
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(can_export, egui::Button::new("Export...")).on_disabled_hover_text("Wait for the file picker or analysis to finish. Check that the export area contains calculated coverage and fits the size limit.")
                                .on_hover_text("Choose a file, then render in the background.")
                                .clicked()
                            {
                                start_export = true;
                            }
                            if ui
                                .add_enabled(can_export, egui::Button::new("Copy to Clipboard")).on_disabled_hover_text("Copy needs calculated coverage in a valid export area. Finish any pending file selection or connectivity calculation first.")
                                .on_hover_text(
                                    "Render the coverage image in the background and copy it directly \
                                     to the clipboard without saving a file.",
                                )
                                .clicked()
                            {
                                start_clipboard_export = true;
                            }
                        });
                        if !state.status.is_empty() {
                            ui.add_space(4.0);
                            ui.label(&state.status);
                        }
                        if let Some(path) = state.last_output.clone() {
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if ui
                                    .button("Copy to clipboard")
                                    .on_hover_text(
                                        "Copy the exported image to the system clipboard.",
                                    )
                                    .clicked()
                                {
                                    let path_clone = path.clone();
                                    let egui_ctx = ui.ctx().clone();
                                    state.status = "Copying image to clipboard...".to_string();
                                    std::thread::spawn(move || {
                                        let outcome = copy_image_file_to_clipboard(&path_clone);
                                        if let Ok(mut guard) = EXPORT_STATE.lock() {
                                            match outcome {
                                                Ok(()) => {
                                                    guard.status = format!(
                                                        "Copied {} to clipboard.",
                                                        path_clone
                                                            .file_name()
                                                            .and_then(|n| n.to_str())
                                                            .unwrap_or("image")
                                                    );
                                                }
                                                Err(error) => {
                                                    guard.status =
                                                        format!("Clipboard error: {error}");
                                                }
                                            }
                                        }
                                        egui_ctx.request_repaint();
                                    });
                                }
                                if ui
                                    .button("Open image")
                                    .on_hover_text(
                                        "Open the exported file in the system's default image viewer.",
                                    )
                                    .clicked()
                                    && let Err(error) = open_path::open_file_async(ui.ctx(), &path)
                                {
                                    state.status = error;
                                }
                                if ui
                                    .button("Open containing folder")
                                    .on_hover_text(
                                        "Show the exported file in the system's file manager.",
                                    )
                                    .clicked()
                                    && let Err(error) = open_path::reveal_in_folder_async(ui.ctx(), &path)
                                {
                                    state.status = error;
                                }
                            });
                        }
                    }
                })
            });

        state.open = open;

        if start_export {
            let opened = file_dialog::request(ui.ctx(), destination_dialog, || {
                rfd::FileDialog::new()
                    .add_filter("PNG", &["png"])
                    .add_filter("JPEG", &["jpg", "jpeg"])
                    .set_file_name("coverage.png")
                    .save_file()
            });
            state.status = if opened {
                state.destination_overlay = overlay;
                "Choose where to save the image...".to_string()
            } else {
                "Could not open the file dialog.".to_string()
            };
        }

        // Outer `None`: nothing to start this frame (or the picker was dismissed); `Some(None)`:
        // render to the clipboard only; `Some(Some(path))`: render to that file. The file
        // destination arrives a few frames after the click, once the dialog is answered.
        let requested_path = match file_dialog::take(ui.ctx(), destination_dialog) {
            Some(Some(path)) => {
                let requested_overlay = state.destination_overlay.take();
                if requested_overlay.is_none() || requested_overlay != overlay || hex_count == 0 {
                    state.status = "Coverage changed while choosing the destination. Start a new export for the displayed result.".to_string();
                    None
                } else {
                    Some(Some(path))
                }
            }
            Some(None) => {
                state.destination_overlay = None;
                state.status = "Export canceled.".to_string();
                None
            }
            None if start_clipboard_export => Some(None),
            None => None,
        };

        if requested_path.is_some()
            && state.include_links
            && self.link_view_mode == LinkViewMode::ConnectivityPotential
            && connectivity_scores.is_none()
        {
            state.status = "Connectivity changed while choosing the destination. Wait for scores, then export again.".to_string();
            return;
        }
        if let Some(target_path) = requested_path {
            let geometry = match plan {
                Ok(geometry) => geometry,
                Err(error) => {
                    state.status = error.message();
                    return;
                }
            };
            let (sender, receiver) = std::sync::mpsc::channel();
            state.receiver = Some(receiver);
            state.running = true;
            state.progress = 0.0;
            state.status = "Starting export...".to_string();
            // The buttons below the status line must not offer to open
            // the file a previous run wrote while this one is going.
            state.last_output = None;

            let copy_to_clipboard = target_path.is_none();
            let hexes = self.exportable_coverage_snapshot();
            let default_facts = SiteFactSelection::defaults_for(self.unit_system);
            let facts = state.legend_facts.as_ref().unwrap_or(&default_facts);
            let (legend_entries, legend_entry_ids) =
                self.legend_entries(&legend_subjects, facts, &state.legend_attributes);
            let captioning_sites = state.include_legend && !legend_subjects.is_empty();
            let site_stats_wanted =
                state.include_site_stats && state.owners_recorded && captioning_sites;
            state.control = Default::default();
            let request = ExportRequest {
                control: state.control.clone(),
                path: target_path,
                geometry,
                base_map: self.map_manager.base_map,
                map_layers: MapLayers::capture(self, geometry, map_zoom),
                stats_hexes: if self.height_study.show_impact {
                    hexes.clone()
                } else {
                    self.coverage_display.cache.clone()
                },
                hexes: hexes.clone(),
                legend_signal_bands: (!self.height_study.show_impact)
                    .then(|| self.export_band_thresholds()),
                legend_population: (captioning_sites || state.include_stats_card)
                    .then(|| self.population_manager.clone()),
                links: if state.include_links {
                    export_links(
                        &self.mesh,
                        self.link_view_mode,
                        self.global_snr_threshold,
                        &self.link_display,
                        &self.selection.selected_nodes,
                        connectivity_scores.as_deref(),
                        self.height_study.map_links(),
                    )
                } else {
                    Vec::new()
                },
                markers: if state.include_markers {
                    self.export_markers()
                } else {
                    Vec::new()
                },
                labels: if state.include_labels && self.node_name_view != NodeNameView::IconOnly {
                    self.export_labels()
                } else {
                    Vec::new()
                },
                scale: state.scale.factor() as f32,
                offline: crate::engine::download_tracker::control_state()
                    == crate::engine::download_tracker::DownloadControlState::Offline,
                // A stats card is drawn as a legend card, so a card-only
                // export still needs a legend -- one with no site entries.
                legend: (captioning_sites || state.include_stats_card).then_some(LegendRequest {
                    entries: if captioning_sites {
                        legend_entries
                    } else {
                        Vec::new()
                    },
                    style: state.legend_style,
                    // Filled in on the render thread, which is the only place
                    // the totals may be worked out.
                    summary: None,
                }),
                stats: (state.include_stats_card || site_stats_wanted).then(|| {
                    CoverageStatsRequest {
                        detail: state.stats_detail,
                        card: state.include_stats_card,
                        per_site: if site_stats_wanted {
                            legend_entry_ids
                        } else {
                            Vec::new()
                        },
                        thresholds: self.export_band_thresholds(),
                        hex_res_m: self.export_hex_resolution_m(&hexes),
                        units: self.unit_system,
                        // A manager with no raster loaded would sum every band to
                        // zero, which reads as "nobody lives here" rather than
                        // "this is not known".
                        population: self
                            .population_manager
                            .has_loaded_data()
                            .then(|| self.population_manager.clone()),
                        free_space_centers: self.coverage_display.free_space_centers.clone(),
                    }
                }),
                copy_to_clipboard,
            };
            spawn_export(request, sender, ui.ctx().clone());
        }
    }

    /// The sites the legend should describe, and whether that list came from
    /// the map selection.
    ///
    /// A selection is an explicit statement of what the export is about, so it
    /// wins when there is one. With nothing selected the legend falls back to
    /// the visible sites inside the exported viewport, which is the set a
    /// reader of the image can actually see markers for.
    fn legend_subject_ids(
        &self,
        geometry: Option<ViewportGeometry>,
    ) -> (Vec<crate::graph::models::NodeId>, bool) {
        if self.active_coverage_overlay() == super::coverage_workspace::ActiveCoverageOverlay::Rf
            && let Some(run) = self.current_full_coverage()
        {
            let subjects = run
                .nodes
                .iter()
                .filter_map(|site| {
                    self.mesh
                        .get_node(site.id)
                        .filter(|node| !node.hidden)
                        .map(|node| node.id)
                })
                .collect();
            return (subjects, !run.facts.all_sites);
        }
        let selected: Vec<_> = self
            .mesh
            .nodes()
            .filter(|node| !node.hidden && self.selection.selected_nodes.contains(&node.id))
            .map(|node| node.id)
            .collect();
        if !selected.is_empty() {
            let mut selected = selected;
            selected.sort_unstable();
            return (selected, true);
        }

        let Some(geometry) = geometry else {
            return (Vec::new(), false);
        };
        let mut visible: Vec<_> = self
            .mesh
            .nodes()
            .filter(|node| {
                let (x, y) = geometry.to_pixel(node.lon, node.lat);
                !node.hidden
                    && (0.0..=geometry.width as f32).contains(&x)
                    && (0.0..=geometry.height as f32).contains(&y)
            })
            .map(|node| node.id)
            .collect();
        visible.sort_unstable();
        (visible, false)
    }

    /// Turns the subject sites into the captions the render thread draws, and
    /// the site each caption belongs to.
    ///
    /// The two come back together because the coverage stats are matched to
    /// captions by position. A site with no resolvable profile is dropped from
    /// both lists in the same step, so the pairing cannot slip by one and
    /// caption a site with a neighbour's coverage.
    ///
    /// Capped at [`MAX_LEGEND_ENTRIES`]; the dialog says how many sites were
    /// found so the cap is visible before the export runs.
    fn legend_entries(
        &self,
        subjects: &[crate::graph::models::NodeId],
        facts: &SiteFactSelection,
        attributes: &BTreeSet<String>,
    ) -> (Vec<LegendEntry>, Vec<crate::graph::models::NodeId>) {
        subjects
            .iter()
            .take(MAX_LEGEND_ENTRIES)
            .filter_map(|&id| {
                let node = self.mesh.get_node(id)?;
                let resolved = self.mesh.resolve_node(id)?;
                let mut lines = facts.caption(node, &resolved, &self.mesh, self.unit_system);
                lines.extend(site_facts::attribute_lines(node, attributes));
                Some((
                    LegendEntry {
                        lon: node.lon,
                        lat: node.lat,
                        lines,
                    },
                    id,
                ))
            })
            .unzip()
    }

    /// The cut points the exported coverage was colored with, so a stats card
    /// bands cells exactly the way the image under it is shaded.
    fn export_band_thresholds(&self) -> BandThresholds {
        if self.active_coverage_overlay() == super::coverage_workspace::ActiveCoverageOverlay::Rf
            && let Some(run) = self.current_full_coverage()
        {
            return BandThresholds {
                good: run.facts.colors.good,
                fair: run.facts.colors.fair,
                marginal: run.facts.colors.marginal,
            };
        }
        BandThresholds {
            good: self.mesh.config.snr_color_good,
            fair: self.mesh.config.snr_color_fair,
            marginal: self.mesh.config.snr_color_marginal,
        }
    }

    /// Cell size the population sums scale by.
    ///
    /// Measured off a real cell's polygon where there is one, matching
    /// `start_coverage_population_calculation`, so the export's figures agree
    /// with the side panel's rather than being derived a second, different way.
    fn export_hex_resolution_m(&self, hexes: &[HexCell]) -> f64 {
        if self.active_coverage_overlay() == super::coverage_workspace::ActiveCoverageOverlay::Rf
            && let Some(run) = self.current_full_coverage()
        {
            return run.grid_resolution_m.max(1.0);
        }
        hexes
            .iter()
            .find(|cell| cell.polygon.len() >= 6)
            .map(|cell| (cell.polygon[3].0 - cell.polygon[0].0).abs() * 111_320.0)
            .unwrap_or(self.coverage_settings.hex_resolution_m)
            .max(1.0)
    }

    /// Resolves the markers to draw. Best Unit and Unique Coverage own the node
    /// colors on the live map, so those are reproduced; every other icon view
    /// falls back to one uniform color rather than approximating its shading.
    fn export_markers(&self) -> Vec<MarkerDot> {
        let use_owner_colors = matches!(
            self.effective_coverage_merge_mode(),
            CoverageMergeMode::BestUnit | CoverageMergeMode::UniqueCoverage
        );
        self.mesh
            .nodes()
            .filter(|node| !node.hidden)
            .map(|node| {
                let fill = if !node.enabled {
                    MARKER_DISABLED_FILL
                } else if use_owner_colors
                    && let Some(color) = self.coverage_display.best_unit_node_colors.get(&node.id)
                {
                    (color.r(), color.g(), color.b())
                } else {
                    MARKER_ENABLED_FILL
                };
                MarkerDot {
                    lon: node.lon,
                    lat: node.lat,
                    fill,
                }
            })
            .collect()
    }

    /// Resolves the site name labels to draw below each marker. Matches the live map's
    /// text, owner coloring, and brightness-based contrast text coloring.
    fn export_labels(&self) -> Vec<ExportLabel> {
        if self.node_name_view == NodeNameView::IconOnly {
            return Vec::new();
        }
        let use_owner_colors = matches!(
            self.effective_coverage_merge_mode(),
            CoverageMergeMode::BestUnit | CoverageMergeMode::UniqueCoverage
        );
        self.mesh
            .nodes()
            .filter(|node| !node.hidden)
            .map(|node| {
                let text = if self.node_name_view == NodeNameView::FullNames {
                    node.active_name().to_string()
                } else {
                    node.short_string(&self.shortname)
                };
                let mut text_color = (255, 255, 255, 255);
                let bg_color = if use_owner_colors
                    && let Some(color) = self.coverage_display.best_unit_node_colors.get(&node.id)
                {
                    // Same rule as the on-screen label, so the export matches the map.
                    let text = crate::app::ui::label_text_color(*color);
                    text_color = (text.r(), text.g(), text.b(), 255);
                    (color.r(), color.g(), color.b(), color.a())
                } else {
                    (0, 0, 0, 180)
                };
                ExportLabel {
                    lon: node.lon,
                    lat: node.lat,
                    text,
                    bg_color,
                    text_color,
                }
            })
            .collect()
    }
}

/// Applies every queued render-thread message to the dialog state. A `Finished` message, or the
/// worker disconnecting without one (it died), ends the run.
fn drain_messages(state: &mut ExportState) {
    let Some(receiver) = state.receiver.as_ref() else {
        return;
    };
    let mut finished = false;
    loop {
        match receiver.try_recv() {
            Ok(ExportMessage::Progress { fraction, message }) => {
                state.progress = fraction.clamp(0.0, 1.0);
                state.status = message;
            }
            Ok(ExportMessage::Finished(outcome)) => {
                state.progress = 1.0;
                state.status = match *outcome {
                    Ok(summary) => {
                        let text = summary_text(&summary);
                        state.last_output = summary.path;
                        text
                    }
                    Err(error) => format!("Export failed: {error}"),
                };
                finished = true;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => break,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                finished = true;
                break;
            }
        }
    }
    if finished {
        state.running = false;
        state.receiver = None;
        // Re-show the dialog if it was closed mid-render, so the outcome (and
        // any basemap caveat) is not lost.
        state.open = true;
    }
}

/// Status text for a finished export: what was written, followed by one line per caveat
/// (clipboard failure, missing tiles, basemap note, legend cards that did not fit).
fn summary_text(summary: &ExportSummary) -> String {
    let mut text = match &summary.path {
        Some(path) => {
            if summary.copied_to_clipboard {
                format!(
                    "Saved {} x {} px to {} and copied to clipboard.",
                    summary.width,
                    summary.height,
                    path.display()
                )
            } else {
                format!(
                    "Saved {} x {} px to {}",
                    summary.width,
                    summary.height,
                    path.display()
                )
            }
        }
        None => {
            if summary.copied_to_clipboard {
                format!(
                    "Rendered {} x {} px and copied to clipboard.",
                    summary.width, summary.height
                )
            } else {
                format!("Rendered {} x {} px.", summary.width, summary.height)
            }
        }
    };
    if let Some(note) = &summary.clipboard_error {
        text.push_str(&format!("\nClipboard warning: {note}"));
    }
    if summary.tiles_missing > 0 {
        text.push_str(&format!(
            "\n{} of {} basemap tiles could not be fetched; those areas show the \
             plain background.",
            summary.tiles_missing, summary.tiles_requested
        ));
    }
    if let Some(note) = &summary.basemap_note {
        text.push('\n');
        text.push_str(note);
    }
    if summary.legend.skipped > 0 {
        text.push_str(&format!(
            "\n{} of {} legend cards had nowhere to go clear of a site or \
             another card, and were left out.",
            summary.legend.skipped,
            summary.legend.skipped + summary.legend.drawn,
        ));
    }
    if summary.legend.summary_skipped {
        text.push_str(
            "
The evaluation stats card did not fit clear of the sites and was left out.              A larger export scale or a less detailed breakdown gives it room.",
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn coverage_export_callout_leaves_an_exported_link_visible() {
        let directory = tempfile::tempdir().unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let _ = ctx.run_test_frame(Default::default(), |_| {});
        let path = directory.path().join("link.png");
        let mut request = ExportRequest {
            path: Some(path.clone()),
            geometry: ViewportGeometry {
                world_size: 1024.0,
                x0: 312.0,
                y0: 362.0,
                width: 400,
                height: 300,
            },
            base_map: BaseMap::None,
            map_layers: MapLayers::default(),
            hexes: Arc::new(Vec::new()),
            stats_hexes: Arc::new(Vec::new()),
            legend_signal_bands: None,
            legend_population: None,
            links: [15.0, -15.0]
                .map(|lat| ExportLink {
                    from: (-65.0, lat),
                    to: (65.0, lat),
                    color: (235, 30, 80, 255),
                })
                .into(),
            markers: Vec::new(),
            labels: Vec::new(),
            scale: 1.0,
            offline: true,
            legend: None,
            stats: None,
            copy_to_clipboard: false,
            control: Default::default(),
        };
        let colored_link_pixels = || {
            image::open(&path)
                .unwrap()
                .to_rgba8()
                .pixels()
                .filter(|pixel| pixel.0 == [235, 30, 80, 255])
                .count()
        };
        render_blocking(&request, &sender, &ctx).unwrap();
        let without_card = colored_link_pixels();
        assert!(without_card > 500);
        request.legend = Some(LegendRequest {
            entries: vec![LegendEntry {
                lon: 0.0,
                lat: 0.0,
                lines: vec![
                    "Coverage relay".into(),
                    "TX: 22 dBm / 158 mW".into(),
                    "Height: 20 ft (6 m) AGL".into(),
                ],
            }],
            style: LegendStyle::Callout,
            summary: None,
        });
        let summary = render_blocking(&request, &sender, &ctx).unwrap();
        assert_eq!(summary.legend.drawn, 1);
        let with_card = colored_link_pixels();
        assert!(
            with_card + 6 >= without_card,
            "link pixels {with_card}/{without_card}"
        );
    }

    #[test]
    fn coverage_export_fits_a_cluster_of_site_callouts_at_both_resolutions() {
        let directory = tempfile::tempdir().unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let _ = ctx.run_test_frame(Default::default(), |_| {});
        let sites = [
            (236.0, 162.0, "Northern Relay"),
            (282.0, 220.0, "Valley Community Library"),
            (162.0, 232.0, "West Ridge Library"),
            (247.0, 297.0, "Elm Community Center"),
            (250.0, 300.0, "Elm Public Library"),
            (240.0, 325.0, "Cedar Community Library"),
            (348.0, 375.0, "Pine Ridge Library"),
            (254.0, 398.0, "Hillcrest Public Library"),
            (281.0, 420.0, "Oak Community Library"),
            (263.0, 499.0, "Birch Public Library"),
            (248.0, 558.0, "Downtown Community Library"),
            (257.0, 559.0, "Downtown Public Library"),
            (270.0, 561.0, "Southbank Library"),
            (287.0, 627.0, "Riverside Public Library"),
            (325.0, 678.0, "Stevens Community Library"),
            (352.0, 692.0, "East Ridge Library"),
            (320.0, 721.0, "Meadow Community Library"),
        ];
        for scale in [1.0_f32, 2.0] {
            let multiplier = f64::from(scale);
            let geometry = ViewportGeometry {
                world_size: 4096.0 * multiplier,
                x0: 1600.0 * multiplier,
                y0: 1230.0 * multiplier,
                width: (680.0 * scale) as u32,
                height: (800.0 * scale) as u32,
            };
            let mut markers = Vec::new();
            let mut labels = Vec::new();
            let mut entries = Vec::new();
            for (index, (x, y, name)) in sites.into_iter().enumerate() {
                let lon = (geometry.x0 + x * multiplier) / geometry.world_size * 360.0 - 180.0;
                let mercator = 1.0 - 2.0 * (geometry.y0 + y * multiplier) / geometry.world_size;
                let lat = (std::f64::consts::PI * mercator).sinh().atan().to_degrees();
                markers.push(MarkerDot {
                    lon,
                    lat,
                    fill: (220, 60, 60),
                });
                labels.push(ExportLabel {
                    lon,
                    lat,
                    text: format!("SITE {}", index + 1),
                    bg_color: (30, 30, 30, 220),
                    text_color: (255, 255, 255, 255),
                });
                entries.push(LegendEntry {
                    lon,
                    lat,
                    lines: vec![
                        name.into(),
                        "TX: 22 dBm / 158 mW".into(),
                        "Height: 20 ft (6 m) AGL".into(),
                    ],
                });
            }
            let path = directory.path().join(format!("callouts-{scale}.png"));
            let request = ExportRequest {
                path: Some(path.clone()),
                geometry,
                base_map: BaseMap::None,
                map_layers: MapLayers::default(),
                hexes: Arc::new(Vec::new()),
                stats_hexes: Arc::new(Vec::new()),
                legend_signal_bands: None,
                legend_population: None,
                links: Vec::new(),
                markers,
                labels,
                scale,
                offline: true,
                legend: Some(LegendRequest {
                    entries,
                    style: LegendStyle::Callout,
                    summary: Some(vec!["Whole-run evaluation".into(), "Area: 56.8 mi²".into()]),
                }),
                stats: None,
                copy_to_clipboard: false,
                control: Default::default(),
            };
            let summary = render_blocking(&request, &sender, &ctx).unwrap();
            assert_eq!(summary.legend.drawn, sites.len(), "at {scale}x");
            assert_eq!(summary.legend.skipped, 0);
            assert!(!summary.legend.summary_skipped);
            assert_eq!(
                image::image_dimensions(&path).unwrap(),
                (geometry.width, geometry.height)
            );
        }
    }

    /// Catches missing links, overlapping reverse directions, and export scales
    /// that enlarge the map without enlarging the link strokes and offsets.
    #[test]
    fn coverage_export_draws_crossing_directional_links_at_each_scale() {
        let directory = tempfile::tempdir().unwrap();
        for scale in [1.0, 4.0] {
            let side = (64.0 * scale) as u32;
            let geometry = ViewportGeometry {
                world_size: 360.0 * f64::from(scale),
                x0: 148.0 * f64::from(scale),
                y0: 148.0 * f64::from(scale),
                width: side,
                height: side,
            };
            let path = directory.path().join(format!("links-{scale}.png"));
            let mut request = ExportRequest {
                path: Some(path.clone()),
                geometry,
                base_map: BaseMap::None,
                map_layers: MapLayers::default(),
                hexes: Arc::new(Vec::new()),
                stats_hexes: Arc::new(Vec::new()),
                legend_signal_bands: None,
                legend_population: None,
                links: vec![
                    ExportLink {
                        from: (-60.0, 0.0),
                        to: (60.0, 0.0),
                        color: (220, 60, 60, 255),
                    },
                    ExportLink {
                        from: (60.0, 0.0),
                        to: (-60.0, 0.0),
                        color: (60, 160, 60, 255),
                    },
                ],
                markers: Vec::new(),
                labels: Vec::new(),
                scale,
                offline: true,
                legend: None,
                stats: None,
                copy_to_clipboard: false,
                control: Default::default(),
            };
            let (sender, _receiver) = std::sync::mpsc::channel();
            render_blocking(&request, &sender, &egui::Context::default()).unwrap();
            let image = image::open(&path).unwrap().to_rgba8();
            let pixel = |x: f32, y: f32| image.get_pixel((x * scale) as u32, (y * scale) as u32).0;
            assert_eq!(pixel(8.0, 35.0), [220, 60, 60, 255]);
            assert_eq!(pixel(8.0, 29.0), [60, 160, 60, 255]);
            assert_eq!(pixel(8.0, 32.0), [255, 255, 255, 255]);
            assert_ne!(
                pixel(24.0, 30.0),
                [255, 255, 255, 255],
                "direction mark missing"
            );

            request.links.clear();
            render_blocking(&request, &sender, &egui::Context::default()).unwrap();
            let image = image::open(&path).unwrap().to_rgba8();
            assert!(image.pixels().all(|pixel| pixel.0 == [255, 255, 255, 255]));
        }
    }

    mod coverage_stats_plumbing {
        use super::super::*;
        use crate::app::coverage_legend::{LegendEntry, LegendStyle};
        use crate::jobs::{BestUnitCoverage, CoverageNodeSummary};

        const THRESHOLDS: BandThresholds = BandThresholds {
            good: 20.0,
            fair: 10.0,
            marginal: 0.0,
        };

        /// A one-kilometre cell owned by `owner`, at a latitude keyed off
        /// `index` so the cells do not sit on top of each other.
        fn owned_cell(index: usize, owner: Option<crate::graph::models::NodeId>) -> HexCell {
            let side_deg = 1_000.0 / 111_320.0;
            let lat = index as f64 * side_deg;
            HexCell {
                polygon: vec![
                    (lat, 0.0),
                    (lat, side_deg),
                    (lat + side_deg, side_deg),
                    (lat + side_deg, 0.0),
                ],
                color_rgba: (0, 200, 0, 200),
                snr_db: 25.0,
                unavailable_offline: false,
                best_unit: owner.map(|id| BestUnitCoverage {
                    directional_margins: Vec::new(),
                    nodes: std::sync::Arc::from(
                        vec![CoverageNodeSummary {
                            id,
                            name: format!("site-{id}"),
                        }]
                        .into_boxed_slice(),
                    ),
                    winner_index: 0,
                    margins: Vec::new(),
                }),
            }
        }

        fn request(
            card: bool,
            per_site: Vec<crate::graph::models::NodeId>,
        ) -> CoverageStatsRequest {
            CoverageStatsRequest {
                detail: StatsDetail::Totals,
                card,
                per_site,
                thresholds: THRESHOLDS,
                hex_res_m: 1_000.0,
                units: crate::app::units::UnitSystem::Metric,
                population: None,
                free_space_centers: Arc::new(Vec::new()),
            }
        }

        fn legend(entries: Vec<LegendEntry>) -> LegendRequest {
            LegendRequest {
                entries,
                style: LegendStyle::Callout,
                summary: None,
            }
        }

        /// The card describes the whole image, so it must count every cell --
        /// including ground no site claims ownership of.
        #[test]
        fn the_card_totals_every_cell_in_the_image() {
            let hexes = vec![
                owned_cell(0, Some(1)),
                owned_cell(1, Some(2)),
                owned_cell(2, None),
            ];
            let mut legend = legend(Vec::new());
            apply_coverage_stats(&request(true, Vec::new()), &hexes, &mut legend);

            let summary = legend.summary.expect("a card was asked for");
            assert_eq!(summary[0], "Whole-run evaluation", "the card needs a title");
            // Three cells of ~1 km² each.
            assert!(
                summary[1].contains("3.0") || summary[1].contains("2.9"),
                "expected ~3 km², got {:?}",
                summary[1]
            );
        }

        /// Each caption gets its own site's coverage, not the network's. Two
        /// sites owning one cell each must both read as one cell.
        #[test]
        fn each_caption_gets_its_own_sites_coverage() {
            let hexes = vec![
                owned_cell(0, Some(1)),
                owned_cell(1, Some(2)),
                owned_cell(2, Some(2)),
            ];
            let mut legend = legend(vec![
                LegendEntry {
                    lon: 0.0,
                    lat: 0.0,
                    lines: vec!["First".to_string()],
                },
                LegendEntry {
                    lon: 0.0,
                    lat: 0.0,
                    lines: vec!["Second".to_string()],
                },
            ]);
            apply_coverage_stats(&request(false, vec![1, 2]), &hexes, &mut legend);

            assert!(legend.summary.is_none(), "no card was asked for");
            let first = &legend.entries[0].lines;
            let second = &legend.entries[1].lines;
            assert_eq!(first[0], "First", "the name must stay first");
            assert!(
                first[1].starts_with("Evaluated footprint: "),
                "got {:?}",
                first[1]
            );
            assert!(
                first[1].contains("1.0") || first[1].contains("0.9"),
                "one cell should be ~1 km², got {:?}",
                first[1]
            );
            assert!(
                second[1].contains("2.0") || second[1].contains("1.9"),
                "two cells should be ~2 km², got {:?}",
                second[1]
            );
        }

        /// A site's share is measured against the run it is part of, and says
        /// so. Against the free-space footprint it would be meaningless, since
        /// that footprint is deduplicated across every node.
        #[test]
        fn a_sites_share_is_of_the_network_and_names_it() {
            let hexes = vec![owned_cell(0, Some(1)), owned_cell(1, Some(2))];
            let mut legend = legend(vec![LegendEntry {
                lon: 0.0,
                lat: 0.0,
                lines: vec!["First".to_string()],
            }]);
            let mut stats = request(false, vec![1]);
            stats.detail = StatsDetail::TotalsWithShare;
            apply_coverage_stats(&stats, &hexes, &mut legend);

            let line = &legend.entries[0].lines[1];
            assert!(line.contains("of network"), "got {line}");
            assert!(line.contains("50%"), "one of two cells is half, got {line}");
        }

        /// Both options at once have to agree: a card counting every cell and
        /// per-site lines summing to it, from one pass over the same cells.
        #[test]
        fn a_card_and_the_site_lines_describe_the_same_ground() {
            let hexes = vec![owned_cell(0, Some(1)), owned_cell(1, Some(2))];
            let mut legend = legend(vec![
                LegendEntry {
                    lon: 0.0,
                    lat: 0.0,
                    lines: vec!["First".to_string()],
                },
                LegendEntry {
                    lon: 0.0,
                    lat: 0.0,
                    lines: vec!["Second".to_string()],
                },
            ]);
            let mut stats = request(true, vec![1, 2]);
            stats.detail = StatsDetail::TotalsWithShare;
            apply_coverage_stats(&stats, &hexes, &mut legend);

            assert!(legend.summary.is_some());
            for entry in &legend.entries {
                assert!(
                    entry.lines[1].contains("50%"),
                    "each of two equal sites is half the network, got {:?}",
                    entry.lines[1]
                );
            }
        }

        /// Fewer ids than entries must leave the extra captions alone rather
        /// than shifting a site's figures onto its neighbour.
        #[test]
        fn a_short_site_list_leaves_the_remaining_captions_untouched() {
            let hexes = vec![owned_cell(0, Some(1))];
            let mut legend = legend(vec![
                LegendEntry {
                    lon: 0.0,
                    lat: 0.0,
                    lines: vec!["First".to_string()],
                },
                LegendEntry {
                    lon: 0.0,
                    lat: 0.0,
                    lines: vec!["Second".to_string()],
                },
            ]);
            apply_coverage_stats(&request(false, vec![1]), &hexes, &mut legend);

            assert!(
                legend.entries[0].lines.len() > 1,
                "the first gained figures"
            );
            assert_eq!(
                legend.entries[1].lines,
                vec!["Second".to_string()],
                "the second must be left as it was"
            );
        }

        /// A run with no ownership gives every site an empty tally. The dialog
        /// disables the option in that case, but the render thread must still
        /// produce a sane zero rather than attributing the whole run to each
        /// site.
        #[test]
        fn a_run_without_ownership_attributes_nothing_to_a_site() {
            let hexes = vec![owned_cell(0, None), owned_cell(1, None)];
            let mut legend = legend(vec![LegendEntry {
                lon: 0.0,
                lat: 0.0,
                lines: vec!["First".to_string()],
            }]);
            apply_coverage_stats(&request(false, vec![1]), &hexes, &mut legend);

            let line = &legend.entries[0].lines[1];
            assert!(line.starts_with("Evaluated footprint: 0.00"), "got {line}");
        }

        /// Without a raster the captions carry land area and no population
        /// line at all, rather than a confident zero.
        #[test]
        fn no_population_raster_yields_area_only() {
            let hexes = vec![owned_cell(0, Some(1))];
            let mut legend = legend(vec![LegendEntry {
                lon: 0.0,
                lat: 0.0,
                lines: vec!["First".to_string()],
            }]);
            apply_coverage_stats(&request(true, vec![1]), &hexes, &mut legend);

            let everything: Vec<&String> = legend
                .summary
                .as_ref()
                .expect("a card was asked for")
                .iter()
                .chain(legend.entries[0].lines.iter())
                .collect();
            assert!(
                !everything.iter().any(|line| line.contains("population")),
                "got {everything:?}"
            );
        }
    }

    /// Seattle-ish viewport (min_lon, min_lat, max_lon, max_lat), roughly 4:3.
    /// At zoom 11 this is about 291 x 324 px.
    const BOUNDS: (f64, f64, f64, f64) = (-122.40, 47.55, -122.20, 47.70);

    /// A tenth the span of `BOUNDS`, so high zooms still fit under the caps.
    const TIGHT_BOUNDS: (f64, f64, f64, f64) = (-122.400, 47.5500, -122.380, 47.5650);

    #[test]
    fn offline_gif_basemap_uses_plain_background_and_reports_omission() {
        let geometry = ViewportGeometry {
            world_size: 256.0,
            x0: 0.0,
            y0: 0.0,
            width: 2,
            height: 2,
        };
        let (pixels, note) = render_study_basemap(
            geometry,
            BaseMap::Road,
            true,
            Arc::new(AtomicU64::new(1)),
            &egui::Context::default(),
        )
        .unwrap();
        assert_eq!(pixels, vec![255; 2 * 2 * 4]);
        assert!(note.unwrap().contains("Work Offline"));
    }

    #[test]
    fn world_projection_maps_the_prime_meridian_and_equator_to_the_center() {
        let world = 256.0;
        assert!((lon_to_world_x(0.0, world) - 128.0).abs() < 1e-9);
        assert!((lat_to_world_y(0.0, world) - 128.0).abs() < 1e-9);
        assert!((lon_to_world_x(-180.0, world) - 0.0).abs() < 1e-9);
        assert!((lon_to_world_x(180.0, world) - 256.0).abs() < 1e-9);
    }

    #[test]
    fn scaling_the_export_multiplies_both_dimensions() {
        let one = plan_viewport(BOUNDS, 11.0, 1.0).expect("1x plan");
        let four = plan_viewport(BOUNDS, 11.0, 4.0).expect("4x plan");

        // Rounding to whole pixels allows a pixel of slack per side.
        assert!((i64::from(four.width) - i64::from(one.width) * 4).abs() <= 4);
        assert!((i64::from(four.height) - i64::from(one.height) * 4).abs() <= 4);
    }

    #[test]
    fn a_scale_multiplier_matches_the_same_zoom_step() {
        // 2x at zoom 11 must be the same canvas as 1x at zoom 12.
        let scaled = plan_viewport(BOUNDS, 11.0, 2.0).expect("2x plan");
        let zoomed = plan_viewport(BOUNDS, 12.0, 1.0).expect("1x plan");

        assert_eq!(scaled.width, zoomed.width);
        assert_eq!(scaled.height, zoomed.height);
        assert!((scaled.world_size - zoomed.world_size).abs() < 1e-6);
    }

    #[test]
    fn the_canvas_corners_are_the_viewport_corners() {
        let geometry = plan_viewport(BOUNDS, 11.0, 2.0).expect("plan");
        let (min_lon, min_lat, max_lon, max_lat) = BOUNDS;

        // North-west corner projects to the origin, south-east to the far corner.
        let (x, y) = geometry.to_pixel(min_lon, max_lat);
        assert!(x.abs() < 0.5, "left edge at {x}");
        assert!(y.abs() < 0.5, "top edge at {y}");

        let (x, y) = geometry.to_pixel(max_lon, min_lat);
        assert!((x - geometry.width as f32).abs() < 1.0, "right edge at {x}");
        assert!(
            (y - geometry.height as f32).abs() < 1.0,
            "bottom edge at {y}"
        );
    }

    #[test]
    fn crop_keeps_the_full_drawn_footprint_at_each_resolution() {
        let cell = |lat, lon, alpha| HexCell {
            polygon: vec![(lat, lon), (lat + 0.01, lon), (lat, lon + 0.01)],
            color_rgba: (0, 200, 0, alpha),
            snr_db: 10.0,
            unavailable_offline: false,
            best_unit: None,
        };
        let cells = [
            cell(47.0, -122.0, 255),
            cell(47.01, -121.5, 255),
            cell(46.0, -123.0, 0),
            cell(50.0, -121.0, 1),
        ];
        let bounds = drawable_coverage_bounds(&cells, 0.25).unwrap();
        assert_eq!(bounds, (-122.0, -121.5 + 0.01, 47.0, 47.01 + 0.01));
        assert_eq!(drawable_coverage_bounds(&cells, 0.0), None);

        for scale in [1.0, 4.0] {
            let size = egui::vec2(800.0, 600.0);
            let geometry = plan_coverage_crop(bounds, size, scale).unwrap();
            let (west, east, south, north) = bounds;
            let (left, top) = geometry.to_pixel(west, north);
            let (right, bottom) = geometry.to_pixel(east, south);
            let margin = (COVERAGE_CROP_MARGIN * scale) as f32;
            assert!((left - margin).abs() < 0.001);
            assert!((top - margin).abs() < 0.001);
            assert!((-0.001..1.001).contains(&(geometry.width as f32 - right - margin)));
            assert!((-0.001..1.001).contains(&(geometry.height as f32 - bottom - margin)));
            assert!((f64::from(geometry.width) - 800.0 * scale).abs() <= 1.0);
            assert!(f64::from(geometry.height) < 100.0 * scale);
        }
    }

    #[test]
    fn oversized_requests_are_rejected_rather_than_clamped() {
        // ~74k x 83k px: far past the per-side limit, which is checked first.
        assert!(matches!(
            plan_viewport(BOUNDS, 16.0, 8.0),
            Err(PlanError::DimensionTooLarge { limit, .. }) if limit == MAX_DIMENSION
        ));

        // ~9.3k x 10.4k px: both sides are legal, but 96 MP is not.
        match plan_viewport(BOUNDS, 16.0, 1.0) {
            Err(PlanError::TooManyPixels { limit, requested }) => {
                assert_eq!(limit, MAX_TOTAL_PIXELS);
                assert!(requested > MAX_TOTAL_PIXELS);
            }
            other => panic!("expected a pixel-count rejection, got {other:?}"),
        }
    }

    #[test]
    fn a_degenerate_viewport_is_rejected() {
        assert_eq!(
            plan_viewport((1.0, 1.0, 1.0, 1.0), 11.0, 1.0),
            Err(PlanError::NoViewport)
        );
        assert_eq!(
            plan_viewport(BOUNDS, f64::NAN, 1.0),
            Err(PlanError::NoViewport)
        );
    }

    #[test]
    fn the_tile_range_covers_every_canvas_pixel() {
        let geometry = plan_viewport(BOUNDS, 11.0, 1.0).expect("plan");
        let (tile_zoom, count) = choose_tile_zoom(&geometry, 19, MAX_TILES);
        let (left, top, right, bottom) = tile_range(&geometry, tile_zoom);

        assert_eq!(
            count,
            ((right - left + 1) * (bottom - top + 1)) as usize,
            "tile count must agree with the range"
        );

        // Every canvas corner must land inside the returned tile block.
        let tile_world = (TILE_SIZE as f64) * 2.0f64.powi(i32::from(tile_zoom));
        let ratio = tile_world / geometry.world_size;
        for (x, y) in [
            (0.0, 0.0),
            (f64::from(geometry.width) - 1.0, 0.0),
            (0.0, f64::from(geometry.height) - 1.0),
            (
                f64::from(geometry.width) - 1.0,
                f64::from(geometry.height) - 1.0,
            ),
        ] {
            let tx = (((geometry.x0 + x + 0.5) * ratio) / TILE_SIZE as f64).floor() as i64;
            let ty = (((geometry.y0 + y + 0.5) * ratio) / TILE_SIZE as f64).floor() as i64;
            assert!((left..=right).contains(&tx), "x tile {tx} outside range");
            assert!((top..=bottom).contains(&ty), "y tile {ty} outside range");
        }
    }

    #[test]
    fn the_tile_zoom_respects_the_provider_maximum_and_the_tile_budget() {
        // Effective zoom 18 (map zoom 16 at 4x).
        let geometry = plan_viewport(TIGHT_BOUNDS, 16.0, 4.0).expect("plan");
        assert!(
            ((geometry.world_size / TILE_SIZE as f64).log2() - 18.0).abs() < 1e-9,
            "test fixture should sit at effective zoom 18"
        );

        // Topographic tops out at 17, so the tiles come from there.
        let (zoom, _) = choose_tile_zoom(&geometry, 17, MAX_TILES);
        assert_eq!(zoom, 17);

        // A generous provider maximum leaves the effective zoom in place.
        let (zoom, _) = choose_tile_zoom(&geometry, 19, MAX_TILES);
        assert_eq!(zoom, 18);

        // A tight tile budget steps the zoom down instead of failing.
        let (budgeted, count) = choose_tile_zoom(&geometry, 19, 16);
        assert!(budgeted < 18, "expected a step down, got zoom {budgeted}");
        assert!(count <= 16, "budget exceeded with {count} tiles");
    }

    #[test]
    fn blending_an_opaque_color_replaces_the_destination() {
        let mut pixel = [10u8, 20, 30, 255];
        blend_over(&mut pixel, (200, 100, 50, 255));
        assert_eq!(pixel, [200, 100, 50, 255]);
    }

    #[test]
    fn blending_a_half_transparent_color_averages_the_channels() {
        let mut pixel = [100u8, 100, 100, 255];
        // 128/255 is a hair over half, so each channel lands one above 150.
        blend_over(&mut pixel, (200, 200, 200, 128));
        assert_eq!(pixel, [150, 150, 150, 255]);
    }

    /// Fills `pixels` with black and returns the owner-count per pixel after
    /// filling each polygon with an opaque unique color.
    fn fill_all(polygons: &[Vec<(f32, f32)>], width: usize, height: usize) -> Vec<u8> {
        let mut pixels = vec![0u8; width * height * 4];
        for (index, polygon) in polygons.iter().enumerate() {
            let value = (index + 1) as u8;
            fill_polygon_rgba(&mut pixels, width, height, polygon, (value, 0, 0, 255));
        }
        pixels
    }

    #[test]
    fn a_square_fills_exactly_the_pixels_whose_centers_are_inside() {
        let square = vec![(1.0, 1.0), (4.0, 1.0), (4.0, 3.0), (1.0, 3.0)];
        let pixels = fill_all(&[square], 6, 5);

        for y in 0..5usize {
            for x in 0..6usize {
                let filled = pixels[(y * 6 + x) * 4] == 1;
                let expected = (1..4).contains(&x) && (1..3).contains(&y);
                assert_eq!(filled, expected, "pixel ({x}, {y})");
            }
        }
    }

    #[test]
    fn polygons_sharing_an_edge_tile_without_gaps_or_overlap() {
        // Two rectangles meeting at x = 3. No pixel may be left unpainted, and
        // none may be painted twice (which an opaque fill would not reveal, so
        // the second polygon uses a half-transparent color over the first).
        let left = vec![(0.0, 0.0), (3.0, 0.0), (3.0, 4.0), (0.0, 4.0)];
        let right = vec![(3.0, 0.0), (6.0, 0.0), (6.0, 4.0), (3.0, 4.0)];

        let mut pixels = vec![0u8; 6 * 4 * 4];
        fill_polygon_rgba(&mut pixels, 6, 4, &left, (255, 0, 0, 255));
        fill_polygon_rgba(&mut pixels, 6, 4, &right, (255, 0, 0, 255));
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[0] == 255),
            "seam left unpainted pixels"
        );

        // Re-blend both at half alpha over a fresh canvas: an overlap would
        // push a pixel past the single-blend result.
        let mut pixels = vec![0u8; 6 * 4 * 4];
        fill_polygon_rgba(&mut pixels, 6, 4, &left, (200, 0, 0, 128));
        fill_polygon_rgba(&mut pixels, 6, 4, &right, (200, 0, 0, 128));
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[0] == 100),
            "a pixel was blended more than once"
        );
    }

    #[test]
    fn a_hexagon_fills_its_interior_and_leaves_its_corners_clear() {
        // Pointy-topped hexagon centered at (8, 8) with a radius of 6.
        let hexagon: Vec<(f32, f32)> = (0..6)
            .map(|i| {
                let angle = (30.0 + i as f32 * 60.0).to_radians();
                (8.0 + 6.0 * angle.cos(), 8.0 - 6.0 * angle.sin())
            })
            .collect();
        let pixels = fill_all(&[hexagon], 16, 16);
        let filled = |x: usize, y: usize| pixels[(y * 16 + x) * 4] == 1;

        assert!(filled(8, 8), "center should be filled");
        assert!(filled(8, 3), "top vertex area should be filled");
        assert!(!filled(0, 0), "corner outside the hex should be clear");
        assert!(!filled(15, 15), "corner outside the hex should be clear");

        let count = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] == 1)
            .count();
        // Area of a hexagon with circumradius 6 is 3*sqrt(3)/2 * 36 ~= 93.5.
        assert!((80..=110).contains(&count), "filled {count} pixels");
    }

    #[test]
    fn degenerate_polygons_and_transparent_colors_are_ignored() {
        let mut pixels = vec![7u8; 4 * 4 * 4];
        fill_polygon_rgba(&mut pixels, 4, 4, &[(0.0, 0.0), (3.0, 3.0)], (1, 2, 3, 255));
        fill_polygon_rgba(
            &mut pixels,
            4,
            4,
            &[(0.0, 0.0), (4.0, 0.0), (4.0, 4.0)],
            (1, 2, 3, 0),
        );
        assert!(pixels.iter().all(|&value| value == 7));
    }

    #[test]
    fn polygons_are_clipped_to_the_canvas() {
        // Entirely negative coordinates, and coordinates past the far edge.
        let mut pixels = vec![0u8; 4 * 4 * 4];
        let outside = vec![(-20.0, -20.0), (-10.0, -20.0), (-10.0, -10.0)];
        fill_polygon_rgba(&mut pixels, 4, 4, &outside, (255, 0, 0, 255));
        assert!(pixels.iter().all(|&value| value == 0));

        let straddling = vec![(-5.0, -5.0), (9.0, -5.0), (9.0, 9.0), (-5.0, 9.0)];
        fill_polygon_rgba(&mut pixels, 4, 4, &straddling, (255, 0, 0, 255));
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[0] == 255)
        );
    }

    #[test]
    fn bilinear_sampling_returns_texels_at_their_centers_and_blends_between_them() {
        let mut tile = image::RgbaImage::new(2, 1);
        tile.put_pixel(0, 0, image::Rgba([0, 0, 0, 255]));
        tile.put_pixel(1, 0, image::Rgba([100, 100, 100, 255]));

        assert_eq!(sample_bilinear(&tile, 0.5, 0.5), [0, 0, 0, 255]);
        assert_eq!(sample_bilinear(&tile, 1.5, 0.5), [100, 100, 100, 255]);
        assert_eq!(sample_bilinear(&tile, 1.0, 0.5), [50, 50, 50, 255]);
        // Outside the tile the edge texel is held, never wrapped.
        assert_eq!(sample_bilinear(&tile, -4.0, 0.5), [0, 0, 0, 255]);
        assert_eq!(sample_bilinear(&tile, 9.0, 0.5), [100, 100, 100, 255]);
    }

    #[test]
    fn a_marker_dot_is_filled_inside_and_outlined_at_its_rim() {
        let mut pixels = vec![255u8; 32 * 32 * 4];
        draw_marker_dot(&mut pixels, 32, 32, (16.0, 16.0), 6.0, 1.5, (220, 60, 60));

        let at = |x: usize, y: usize| {
            let offset = (y * 32 + x) * 4;
            (pixels[offset], pixels[offset + 1], pixels[offset + 2])
        };
        assert_eq!(at(16, 16), (220, 60, 60), "center takes the fill");
        // The rim between radius and radius+outline is the black stroke.
        let (r, g, b) = at(16, 9);
        assert!(r < 60 && g < 60 && b < 60, "rim was {r},{g},{b}");
        assert_eq!(at(0, 0), (255, 255, 255), "far corner is untouched");
    }

    #[test]
    fn writing_an_unknown_extension_still_produces_a_png() {
        let directory = std::env::temp_dir().join("ridgecast_coverage_export_test");
        let _ = std::fs::create_dir_all(&directory);
        let path = directory.join("export_test.unknown");
        let _ = std::fs::remove_file(&path);

        write_image(&path, 2, 2, vec![9u8; 2 * 2 * 4]).expect("write");
        // Sniff the bytes rather than the extension, which is the point here.
        let bytes = std::fs::read(&path).expect("read back");
        let decoded = image::load_from_memory(&bytes).expect("decode");
        assert_eq!(decoded.width(), 2);
        assert_eq!(decoded.height(), 2);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_mismatched_pixel_buffer_is_reported_rather_than_panicking() {
        let path = std::env::temp_dir().join("ridgecast_coverage_export_bad.png");
        assert!(write_image(&path, 4, 4, vec![0u8; 8]).is_err());
    }

    #[test]
    fn rounded_rect_fills_interior_and_smooths_edges() {
        let mut pixels = vec![0u8; 32 * 32 * 4];
        draw_rounded_rect(
            &mut pixels,
            32,
            32,
            (4.0, 4.0, 28.0, 28.0),
            4.0,
            (200, 100, 50, 255),
        );

        let at = |x: usize, y: usize| {
            let offset = (y * 32 + x) * 4;
            (
                pixels[offset],
                pixels[offset + 1],
                pixels[offset + 2],
                pixels[offset + 3],
            )
        };

        // Center pixel is fully solid
        assert_eq!(at(16, 16), (200, 100, 50, 255));
        // Flat edges extend to bounds, not inset by corner radius
        assert_eq!(at(16, 5), (200, 100, 50, 255));
        assert_eq!(at(16, 26), (200, 100, 50, 255));
        assert_eq!(at(5, 16), (200, 100, 50, 255));
        assert_eq!(at(26, 16), (200, 100, 50, 255));
        // Outside is untouched
        assert_eq!(at(0, 0), (0, 0, 0, 0));
        assert_eq!(at(31, 31), (0, 0, 0, 0));
        // Corner (4, 4) is rounded off
        assert_eq!(at(4, 4).3, 0);
    }

    #[test]
    fn font_mesh_renders_text_into_canvas() {
        let ctx = egui::Context::default();
        let _ = ctx.run_test_frame(Default::default(), |_| {});
        ctx.fonts_mut(|fonts| {
            let font_id = egui::FontId::proportional(14.0);
            let galley =
                fonts.layout_no_wrap("Test Site 1".to_string(), font_id, egui::Color32::WHITE);
            let mut tessellator = egui::epaint::Tessellator::new(
                1.0,
                egui::epaint::TessellationOptions::default(),
                fonts.font_image_size(),
                Default::default(),
            );
            let mut mesh = egui::epaint::Mesh::default();
            let shape = egui::epaint::Shape::galley(
                egui::Pos2::new(10.0, 10.0),
                galley,
                egui::Color32::WHITE,
            );
            tessellator.tessellate_shape(shape, &mut mesh);

            let font_img = fonts.image();
            let mut canvas = vec![0u8; 120 * 60 * 4];
            draw_font_mesh(&mut canvas, 120, 60, &mesh, &font_img);

            let non_zero = canvas
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[3] > 0)
                .count();
            assert!(non_zero > 0, "non_zero pixels: {}", non_zero);
        });
    }

    #[test]
    fn copy_rgba_to_clipboard_does_not_panic() {
        let pixels = vec![255u8; 4 * 4 * 4];
        let handle = std::thread::spawn(move || {
            let _ = copy_rgba_to_clipboard(4, 4, &pixels);
        });
        handle.join().unwrap();
    }

    #[test]
    fn copy_image_file_to_clipboard_missing_file_reports_error() {
        let path = PathBuf::from("nonexistent_image_file_12345.png");
        let result = copy_image_file_to_clipboard(&path);
        assert!(result.is_err());
    }

    #[test]
    fn copy_image_file_to_clipboard_reads_and_copies() {
        let directory = std::env::temp_dir().join("ridgecast_clipboard_test");
        let _ = std::fs::create_dir_all(&directory);
        let path = directory.join("clipboard_test.png");
        write_image(&path, 2, 2, vec![128u8; 2 * 2 * 4]).expect("write");

        let handle = std::thread::spawn(move || {
            let _ = copy_image_file_to_clipboard(&path);
            let _ = std::fs::remove_file(&path);
        });
        handle.join().unwrap();
    }

    #[test]
    fn summary_text_formats_clipboard_outcomes() {
        let mut summary = ExportSummary {
            path: Some(PathBuf::from("test.png")),
            width: 800,
            height: 600,
            tiles_requested: 0,
            tiles_missing: 0,
            basemap_note: None,
            legend: LegendOutcome::default(),
            copied_to_clipboard: true,
            clipboard_error: None,
        };
        let text = summary_text(&summary);
        assert!(text.contains("Saved 800 x 600 px to test.png and copied to clipboard."));

        summary.copied_to_clipboard = false;
        let text = summary_text(&summary);
        assert_eq!(text, "Saved 800 x 600 px to test.png");

        summary.path = None;
        summary.copied_to_clipboard = true;
        let text = summary_text(&summary);
        assert_eq!(text, "Rendered 800 x 600 px and copied to clipboard.");

        summary.clipboard_error = Some("access denied".to_string());
        let text = summary_text(&summary);
        assert!(text.contains("Clipboard warning: access denied"));
    }
}

#[cfg(test)]
#[path = "coverage_export/partition_tests.rs"]
pub(crate) mod partition_tests;
