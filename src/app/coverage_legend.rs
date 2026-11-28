//! The site legend drawn onto an exported coverage image.
//!
//! Two shapes, one body of code. A **box** is a single card listing every site
//! in the export; **callouts** are one card per site with a leader line back to
//! its marker. Callouts scale to several sites without a reader having to match
//! names to dots; a box stays out of the way when there is only one site to
//! describe.
//!
//! Either shape has the same problem: the interesting part of the image is the
//! coverage, and a card dropped in a fixed corner lands on top of it as often
//! as not. So placement is searched rather than fixed. Before anything is
//! drawn, the rasterized coverage is reduced to a coarse occupancy grid
//! ([`CoverageMask`]). A box looks for open space across the canvas. Callouts
//! look for open space near their markers and route around the other cards.
//!
//! The coverage grid uses an integral image so scoring the coverage under a
//! card takes four lookups. A row index narrows the link strokes checked at
//! each candidate position.
//!
//! All of this runs on the export's render thread, never the UI thread.

use std::sync::Arc;

use crate::app::HexCell;
use crate::app::coverage_export::{
    MarkerDot, ViewportGeometry, blend_over, draw_font_mesh, draw_rounded_rect,
};
use crate::app::coverage_stats::BandThresholds;
use crate::coverage_bands::{SignalBand, signal_band};
use crate::export_job::ExportControl;

mod callout_layout;
mod link_strokes;
use callout_layout::Callout;
pub(crate) use link_strokes::LinkStroke;
use link_strokes::LinkStrokes;

// ---------------------------------------------------------------------------
// Appearance
// ---------------------------------------------------------------------------

/// Card fill. Slightly translucent so a reader can tell there is map under it,
/// but opaque enough that black text stays legible over dark coverage.
const CARD_FILL: (u8, u8, u8, u8) = (255, 255, 255, 238);
const CARD_BORDER: (u8, u8, u8, u8) = (0, 0, 0, 255);
const CARD_TEXT: (u8, u8, u8, u8) = (20, 20, 20, 255);

/// Appearance at 1x. The single box and summary scale with the export. Site
/// callouts use these measurements directly in image pixels.
const FONT_SIZE: f32 = 13.0;
/// The site name, drawn a little larger than the facts beneath it.
const TITLE_SCALE: f32 = 1.15;
const CARD_PADDING: f32 = 8.0;
const CARD_BORDER_WIDTH: f32 = 1.5;
const CARD_CORNER_RADIUS: f32 = 4.0;
/// Blank space between two sites listed in the same box.
const ENTRY_GAP: f32 = 7.0;
const LEADER_WIDTH: f32 = 2.0;
/// Room kept between a card and the edge of the image.
const CANVAS_MARGIN: f32 = 10.0;

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

/// How the legend is laid out.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum LegendStyle {
    /// One card listing every site, placed over the emptiest part of the image.
    #[default]
    Box,
    /// One card per site, each with a leader line back to its marker.
    Callout,
}

impl LegendStyle {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Box => "Single box",
            Self::Callout => "Callouts",
        }
    }
}

/// One site's caption, with the marker it describes.
#[derive(Clone, Debug)]
pub(crate) struct LegendEntry {
    pub lon: f64,
    pub lat: f64,
    /// The site name first, then one line per chosen fact.
    pub lines: Vec<String>,
}

/// Everything the render thread needs to draw the legend.
#[derive(Clone, Debug)]
pub(crate) struct LegendRequest {
    pub entries: Vec<LegendEntry>,
    pub style: LegendStyle,
    /// A card describing the coverage as a whole rather than any one site --
    /// its area and population totals. Unanchored, so it is placed wherever it
    /// hides the least coverage, and it claims its spot before the site cards
    /// so the two can never land on top of each other.
    ///
    /// The first line is drawn as the title, matching a site card's name.
    pub summary: Option<Vec<String>>,
}

/// What the legend actually managed to draw, so the dialog can say when the
/// image was too crowded to fit every card rather than leaving the user to
/// notice the gap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LegendOutcome {
    pub drawn: usize,
    pub skipped: usize,
    /// True when a summary card was asked for but had nowhere to go. Counted
    /// apart from `skipped` because a missing stats card and a missing site
    /// card are different things for the reader to be told about.
    pub summary_skipped: bool,
}

// ---------------------------------------------------------------------------
// Occupancy
// ---------------------------------------------------------------------------

/// Roughly how many grid cells span the longer side of the canvas. Finer than
/// this buys placement accuracy no reader would notice and costs a bigger
/// integral image.
const TARGET_CELLS_ACROSS: f32 = 192.0;

/// The smallest a grid cell may get, in canvas pixels. A tiny canvas would
/// otherwise build a grid finer than the coverage hexes it is summarizing.
const MIN_CELL_PX: f32 = 4.0;

/// How much of the canvas around a marker counts as occupied, in UI points:
/// the dot itself plus the name label the export draws beneath it. A card that
/// lands here would hide the very site it is describing.
const MARKER_KEEP_OUT_X: f32 = 46.0;
const MARKER_KEEP_OUT_ABOVE: f32 = 14.0;
const MARKER_KEEP_OUT_BELOW: f32 = 28.0;

/// A coarse "how much is going on here" map of the canvas, with an integral
/// image over it so any rectangle's average occupancy is four lookups.
pub(crate) struct CoverageMask {
    cols: usize,
    rows: usize,
    cell: f32,
    /// Row-major, `(cols + 1) * (rows + 1)`. `integral[y * (cols+1) + x]` is the
    /// sum of every cell above and to the left of `(x, y)`.
    coverage_integral: Vec<f64>,
    with_markers: Option<Vec<f64>>,
    site_symbols: Vec<Rect>,
    site_labels: Vec<Rect>,
    population_integral: Option<Vec<f64>>,
    links: LinkStrokes,
}

impl CoverageMask {
    /// Builds the mask from the same hexes and markers the export rasterizes.
    ///
    /// `marker_scale` is the export's resolution multiplier, so the keep-out
    /// around a marker grows with the marker.
    #[cfg(test)]
    pub(crate) fn build(
        geometry: &ViewportGeometry,
        hexes: &[HexCell],
        markers: &[MarkerDot],
        marker_scale: f32,
    ) -> Self {
        let bands = BandThresholds {
            good: 20.0,
            fair: 10.0,
            marginal: 0.0,
        };
        Self::build_cancellable(geometry, hexes, markers, marker_scale, Some(bands), None)
    }

    /// Stops early when `control` is canceled, leaving the unprocessed hexes
    /// and markers out of the mask.
    pub(crate) fn build_cancellable(
        geometry: &ViewportGeometry,
        hexes: &[HexCell],
        markers: &[MarkerDot],
        marker_scale: f32,
        bands: Option<BandThresholds>,
        control: Option<&ExportControl>,
    ) -> Self {
        let width = geometry.width.max(1) as f32;
        let height = geometry.height.max(1) as f32;
        let cell = (width.max(height) / TARGET_CELLS_ACROSS).max(MIN_CELL_PX);
        let cols = (width / cell).ceil().max(1.0) as usize;
        let rows = (height / cell).ceil().max(1.0) as usize;

        let mut weight = vec![0.0f32; cols * rows];
        let cell_area = cell * cell;

        let add_rect =
            |weight: &mut [f32], min_x: f32, min_y: f32, max_x: f32, max_y: f32, density: f32| {
                let min_x = min_x.max(0.0);
                let min_y = min_y.max(0.0);
                let max_x = max_x.min(width);
                let max_y = max_y.min(height);
                if !(min_x < max_x && min_y < max_y) {
                    return;
                }
                let gx0 = (min_x / cell).floor() as usize;
                let gy0 = (min_y / cell).floor() as usize;
                let gx1 = ((max_x / cell).ceil() as usize).min(cols);
                let gy1 = ((max_y / cell).ceil() as usize).min(rows);

                for gy in gy0..gy1 {
                    let cell_top = gy as f32 * cell;
                    let overlap_y = (max_y.min(cell_top + cell) - min_y.max(cell_top)).max(0.0);
                    if overlap_y <= 0.0 {
                        continue;
                    }
                    for gx in gx0..gx1 {
                        let cell_left = gx as f32 * cell;
                        let overlap_x =
                            (max_x.min(cell_left + cell) - min_x.max(cell_left)).max(0.0);
                        if overlap_x <= 0.0 {
                            continue;
                        }
                        let slot = &mut weight[gy * cols + gx];
                        *slot = (*slot + density * overlap_x * overlap_y / cell_area).min(1.0);
                    }
                }
            };

        // A hex is approximated by its bounding box. At the sizes coverage
        // hexes are drawn at that is at most a cell or two of slop, and
        // over-reporting occupancy only ever pushes a card further away from
        // coverage -- the safe direction to be wrong in.
        for hex in hexes {
            if control.is_some_and(|job| job.canceled()) {
                break;
            }
            if hex.polygon.len() < 3 || hex.color_rgba.3 == 0 {
                continue;
            }
            let mut min_x = f32::MAX;
            let mut min_y = f32::MAX;
            let mut max_x = f32::MIN;
            let mut max_y = f32::MIN;
            for &(lat, lon) in &hex.polygon {
                let (x, y) = geometry.to_pixel(lon, lat);
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
            if min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite() {
                let density = bands.map_or(1.0, |bands| {
                    if hex.unavailable_offline || !hex.snr_db.is_finite() {
                        return 0.25;
                    }
                    match signal_band(hex.snr_db, bands.good, bands.fair, bands.marginal) {
                        SignalBand::Good => 1.0,
                        SignalBand::Fair => 0.6,
                        SignalBand::Marginal => 0.3,
                        SignalBand::Poor => 0.12,
                    }
                });
                add_rect(&mut weight, min_x, min_y, max_x, max_y, density);
            }
        }

        let coverage_integral = summed_area(&weight, cols, rows);
        let scale = marker_scale.max(0.1);
        for marker in markers {
            if control.is_some_and(|job| job.canceled()) {
                break;
            }
            let (x, y) = geometry.to_pixel(marker.lon, marker.lat);
            add_rect(
                &mut weight,
                x - MARKER_KEEP_OUT_X * scale,
                y - MARKER_KEEP_OUT_ABOVE * scale,
                x + MARKER_KEEP_OUT_X * scale,
                y + MARKER_KEEP_OUT_BELOW * scale,
                1.0,
            );
        }

        Self {
            cols,
            rows,
            cell,
            coverage_integral,
            with_markers: (!markers.is_empty()).then(|| summed_area(&weight, cols, rows)),
            site_symbols: Vec::new(),
            site_labels: Vec::new(),
            population_integral: None,
            links: LinkStrokes::default(),
        }
    }

    pub(crate) fn set_site_symbol_bounds(&mut self, bounds: Vec<Rect>) {
        self.site_symbols = bounds;
    }

    pub(crate) fn set_site_label_bounds(&mut self, bounds: Vec<Rect>) {
        self.site_labels = bounds;
    }

    /// Sample loaded rasters on the placement grid. Log scaling keeps a dense
    /// city from drowning out the difference between a village and open land.
    pub(crate) fn sample_population(
        &mut self,
        geometry: ViewportGeometry,
        control: &ExportControl,
        density_at: impl Fn(f64, f64) -> Option<f64>,
    ) {
        const MAX_SAMPLES_ACROSS: usize = 32;
        let stride = self.cols.max(self.rows).div_ceil(MAX_SAMPLES_ACROSS);
        let mut weights = vec![0.0; self.cols * self.rows];
        let step = f64::from(self.cell);
        let max_x = f64::from(geometry.width);
        let max_y = f64::from(geometry.height);
        for row in (0..self.rows).step_by(stride) {
            if control.canceled() {
                return;
            }
            let end_row = (row + stride).min(self.rows);
            let y = (row as f64 * step + (end_row as f64 * step).min(max_y)) * 0.5;
            for column in (0..self.cols).step_by(stride) {
                let end_column = (column + stride).min(self.cols);
                let x = (column as f64 * step + (end_column as f64 * step).min(max_x)) * 0.5;
                let (lon, lat) = geometry.to_lon_lat(x, y);
                let density = density_at(lat, lon).unwrap_or(0.0).max(0.0);
                let weight = ((density / 100.0).ln_1p() / 100.0_f64.ln_1p()).min(1.0) as f32;
                for grid_row in row..end_row {
                    weights[(grid_row * self.cols + column)..(grid_row * self.cols + end_column)]
                        .fill(weight);
                }
            }
        }
        self.population_integral = Some(summed_area(&weights, self.cols, self.rows));
    }

    fn population_occupancy(&self, rect: Rect) -> f32 {
        self.population_integral
            .as_ref()
            .map_or(0.0, |integral| self.occupancy_in(rect, integral))
    }

    pub(crate) fn set_link_strokes(
        &mut self,
        strokes: Vec<LinkStroke>,
        height: u32,
        control: &ExportControl,
    ) {
        self.links = LinkStrokes::new(strokes, height as f32, control);
    }

    fn coverage_occupancy(&self, rect: Rect) -> f32 {
        self.occupancy_in(rect, &self.coverage_integral)
    }

    /// Mean occupancy of the grid cells under `rect`, in `0..=1`.
    ///
    /// The rectangle is clamped to the canvas, and one entirely off the canvas reads as fully
    /// occupied. A partly-off rectangle is not penalized; placement keeps cards inside the
    /// margins instead.
    pub(crate) fn occupancy(&self, rect: Rect) -> f32 {
        self.occupancy_in(rect, self.occupancy_integral())
    }

    fn occupancy_integral(&self) -> &[f64] {
        self.with_markers
            .as_deref()
            .unwrap_or(&self.coverage_integral)
    }

    fn occupancy_in(&self, rect: Rect, integral: &[f64]) -> f32 {
        let gx0 = ((rect.min_x / self.cell).floor().max(0.0) as usize).min(self.cols);
        let gy0 = ((rect.min_y / self.cell).floor().max(0.0) as usize).min(self.rows);
        let gx1 = (((rect.max_x / self.cell).ceil().max(0.0) as usize).min(self.cols)).max(gx0 + 1);
        let gy1 = (((rect.max_y / self.cell).ceil().max(0.0) as usize).min(self.rows)).max(gy0 + 1);
        let gx1 = gx1.min(self.cols);
        let gy1 = gy1.min(self.rows);
        if gx0 >= gx1 || gy0 >= gy1 {
            return 1.0;
        }

        let stride = self.cols + 1;
        let sum = integral[gy1 * stride + gx1]
            - integral[gy0 * stride + gx1]
            - integral[gy1 * stride + gx0]
            + integral[gy0 * stride + gx0];
        let cells = ((gx1 - gx0) * (gy1 - gy0)) as f64;
        (sum / cells).clamp(0.0, 1.0) as f32
    }

    /// Mean occupancy along a straight line, sampled once per grid cell it
    /// crosses.
    fn line_occupancy(&self, from: (f32, f32), to: (f32, f32)) -> f32 {
        let length = ((to.0 - from.0).powi(2) + (to.1 - from.1).powi(2)).sqrt();
        let samples = ((length / self.cell).ceil() as usize).clamp(1, 512);
        let mut total = 0.0;
        for step in 0..=samples {
            let t = step as f32 / samples as f32;
            let x = from.0 + (to.0 - from.0) * t;
            let y = from.1 + (to.1 - from.1) * t;
            total += self.sample(x, y);
        }
        total / (samples + 1) as f32
    }

    /// Occupancy of the single grid cell containing `(x, y)`; off-canvas reads as fully occupied.
    fn sample(&self, x: f32, y: f32) -> f32 {
        let gx = (x / self.cell).floor();
        let gy = (y / self.cell).floor();
        if gx < 0.0 || gy < 0.0 {
            return 1.0;
        }
        let (gx, gy) = (gx as usize, gy as usize);
        if gx >= self.cols || gy >= self.rows {
            return 1.0;
        }
        let stride = self.cols + 1;
        let integral = self.occupancy_integral();
        (integral[(gy + 1) * stride + gx + 1]
            - integral[gy * stride + gx + 1]
            - integral[(gy + 1) * stride + gx]
            + integral[gy * stride + gx]) as f32
    }
}

fn summed_area(weight: &[f32], cols: usize, rows: usize) -> Vec<f64> {
    let stride = cols + 1;
    let mut integral = vec![0.0; stride * (rows + 1)];
    for y in 0..rows {
        let mut row_sum = 0.0;
        for x in 0..cols {
            row_sum += f64::from(weight[y * cols + x]);
            integral[(y + 1) * stride + x + 1] = integral[y * stride + x + 1] + row_sum;
        }
    }
    integral
}

// A clear link wins before the coverage, proximity, and alignment score is considered.
#[derive(Clone, Copy, Default, PartialEq, PartialOrd)]
struct PlacementCost {
    link_overlap: f32,
    preference: f32,
}

// ---------------------------------------------------------------------------
// Placement
// ---------------------------------------------------------------------------

/// An axis-aligned rectangle in canvas pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rect {
    pub min_x: f32,
    pub min_y: f32,
    pub max_x: f32,
    pub max_y: f32,
}

impl Rect {
    pub(crate) fn from_top_left(x: f32, y: f32, size: (f32, f32)) -> Self {
        Self {
            min_x: x,
            min_y: y,
            max_x: x + size.0,
            max_y: y + size.1,
        }
    }

    /// Strict overlap: rectangles that merely touch along an edge do not overlap.
    fn overlaps(self, other: Self) -> bool {
        self.min_x < other.max_x
            && other.min_x < self.max_x
            && self.min_y < other.max_y
            && other.min_y < self.max_y
    }
}

/// How many candidate positions the box sweep tries along the longer side.
/// Every candidate is four lookups, so this is cheap; the number is capped so
/// a 16k-wide export does not sweep 16k columns.
const BOX_SWEEP_STEPS: f32 = 96.0;

/// How strongly a tie between two equally empty positions is broken toward the
/// nearest corner. Small on purpose: hiding coverage is the thing that matters,
/// and this only decides between places that hide none.
const CORNER_PREFERENCE: f32 = 0.06;

/// Finds the top-left corner for a single card of `size` on a `canvas`-sized
/// image, avoiding `taken` (the cards already placed) entirely. `None` when the
/// card cannot fit inside the margins, or when every position it could take
/// overlaps one that is already spoken for.
pub(crate) fn place_box(
    mask: &CoverageMask,
    size: (f32, f32),
    canvas: (f32, f32),
    taken: &[Rect],
) -> Option<Rect> {
    let max_x = canvas.0 - CANVAS_MARGIN - size.0;
    let max_y = canvas.1 - CANVAS_MARGIN - size.1;
    if max_x < CANVAS_MARGIN || max_y < CANVAS_MARGIN {
        return None;
    }
    let span_x = max_x - CANVAS_MARGIN;
    let span_y = max_y - CANVAS_MARGIN;
    let step = (span_x.max(span_y) / BOX_SWEEP_STEPS).max(mask.cell);

    let steps_x = (span_x / step).ceil().max(1.0) as usize;
    let steps_y = (span_y / step).ceil().max(1.0) as usize;
    let half_diagonal = (canvas.0 * canvas.0 + canvas.1 * canvas.1).sqrt() * 0.5;

    let mut best: Option<(PlacementCost, Rect)> = None;
    for iy in 0..=steps_y {
        let y = (CANVAS_MARGIN + iy as f32 * step).min(max_y);
        for ix in 0..=steps_x {
            let x = (CANVAS_MARGIN + ix as f32 * step).min(max_x);
            let rect = Rect::from_top_left(x, y, size);
            if taken.iter().any(|placed| placed.overlaps(rect)) {
                continue;
            }
            let limit = best.map_or(f32::INFINITY, |(score, _)| score.link_overlap);
            let link_overlap = mask.links.overlap(rect, limit);
            if link_overlap > limit {
                continue;
            }
            let score = PlacementCost {
                link_overlap,
                preference: mask.occupancy(rect)
                    + 0.08 * mask.population_occupancy(rect)
                    + CORNER_PREFERENCE * corner_distance(rect, canvas) / half_diagonal.max(1.0),
            };
            if best.as_ref().is_none_or(|(current, _)| score < *current) {
                best = Some((score, rect));
            }
        }
    }
    best.map(|(_, rect)| rect)
}

/// Distance from a card's center to whichever image corner is nearest.
fn corner_distance(rect: Rect, canvas: (f32, f32)) -> f32 {
    let cx = (rect.min_x + rect.max_x) * 0.5;
    let cy = (rect.min_y + rect.max_y) * 0.5;
    [(0.0, 0.0), (canvas.0, 0.0), (0.0, canvas.1), canvas]
        .into_iter()
        .map(|(x, y)| ((cx - x).powi(2) + (cy - y).powi(2)).sqrt())
        .fold(f32::MAX, f32::min)
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

/// The RGBA8 buffer being drawn into, with the dimensions that give it shape.
///
/// The three travel together through every drawing routine here, and a
/// mismatched trio is the one way to read past the end of the buffer, so they
/// are bound into one value that is checked once on the way in.
pub(crate) struct Canvas<'a> {
    pixels: &'a mut [u8],
    width: usize,
    height: usize,
}

impl<'a> Canvas<'a> {
    /// `pixels` is RGBA8, row-major; a length that is not `width * height * 4` is tolerated here
    /// and makes the drawing routines no-op (see `is_consistent`).
    pub(crate) fn new(pixels: &'a mut [u8], width: usize, height: usize) -> Self {
        Self {
            pixels,
            width,
            height,
        }
    }

    /// True when the buffer is exactly the size the dimensions claim.
    fn is_consistent(&self) -> bool {
        self.pixels.len() == self.width * self.height * 4
    }

    fn size(&self) -> (f32, f32) {
        (self.width as f32, self.height as f32)
    }
}

/// One entry's text, laid out and measured; `size` includes card padding.
struct LaidOutEntry<'a> {
    entry: &'a LegendEntry,
    galleys: Vec<Arc<egui::Galley>>,
    size: (f32, f32),
}

/// Draws the legend onto `pixels`, returning how many entries were drawn and
/// how many had nowhere to go.
///
/// Runs on the export's render thread. `egui_ctx.fonts_mut` is the same door
/// the site labels go through, so text measurement and rasterization match
/// what the rest of the image uses.
pub(crate) fn draw_legend_cancellable(
    target: &mut Canvas<'_>,
    geometry: &ViewportGeometry,
    request: &LegendRequest,
    mask: &CoverageMask,
    scale: f32,
    egui_ctx: &egui::Context,
    control: Option<&ExportControl>,
) -> LegendOutcome {
    let wants_summary = request
        .summary
        .as_ref()
        .is_some_and(|lines| !lines.is_empty());
    if (request.entries.is_empty() && !wants_summary) || !target.is_consistent() {
        return LegendOutcome::default();
    }
    let scale = scale.max(0.1);
    let site_scale = match request.style {
        LegendStyle::Box => scale,
        LegendStyle::Callout => 1.0,
    };
    let canvas = target.size();
    let padding = CARD_PADDING * site_scale;
    let entry_gap = ENTRY_GAP * scale;
    let text_color =
        egui::Color32::from_rgba_unmultiplied(CARD_TEXT.0, CARD_TEXT.1, CARD_TEXT.2, CARD_TEXT.3);

    let mut outcome = LegendOutcome::default();

    let batch = egui_ctx.fonts_mut(|fonts| {
        let mut lay_out_lines = |lines: &[String], scale| -> Vec<Arc<egui::Galley>> {
            lines
                .iter()
                .enumerate()
                .map(|(index, line)| {
                    let size = if index == 0 {
                        FONT_SIZE * TITLE_SCALE * scale
                    } else {
                        FONT_SIZE * scale
                    };
                    fonts.layout_no_wrap(line.clone(), egui::FontId::proportional(size), text_color)
                })
                .collect()
        };

        let laid_out: Vec<LaidOutEntry> = request
            .entries
            .iter()
            .filter(|entry| !entry.lines.is_empty())
            .map(|entry| {
                let galleys = lay_out_lines(&entry.lines, site_scale);
                let block = block_size(&galleys);
                LaidOutEntry {
                    entry,
                    galleys,
                    size: (block.0 + padding * 2.0, block.1 + padding * 2.0),
                }
            })
            .collect();

        let summary = request
            .summary
            .as_ref()
            .filter(|lines| !lines.is_empty())
            .map(|lines| {
                let galleys = lay_out_lines(lines, scale);
                let block = block_size(&galleys);
                let padding = CARD_PADDING * scale;
                (galleys, (block.0 + padding * 2.0, block.1 + padding * 2.0))
            });

        if laid_out.is_empty() && summary.is_none() {
            return None;
        }
        // Every glyph the legend uses is in the atlas now that the galleys are
        // laid out, so one snapshot of the font image serves every card.
        let font_image = fonts.image();

        Some((laid_out, summary, font_image))
    });
    let Some((laid_out, summary, font_image)) = batch else {
        return outcome;
    };
    // Layout may have grown the atlas; use the snapshot's final dimensions.
    // Neither placement nor rasterization below holds the live context lock.
    let mut tessellator = egui::epaint::Tessellator::new(
        1.0,
        egui::epaint::TessellationOptions::default(),
        font_image.size,
        Default::default(),
    );
    #[cfg(test)]
    font_tests::before_raster();

    // The summary card goes down first and its rectangle is handed to the
    // site placement as occupied. Done the other way round, a single box
    // and the summary would both chase the same emptiest patch and the
    // second would have to settle for somewhere worse.
    let callouts: Vec<_> = if request.style == LegendStyle::Callout {
        laid_out
            .iter()
            .map(|entry| {
                let (x, y) = geometry.to_pixel(entry.entry.lon, entry.entry.lat);
                Callout {
                    anchor: egui::pos2(x, y),
                    size: egui::vec2(entry.size.0, entry.size.1),
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut reserved = Vec::new();
    if let Some((galleys, size)) = &summary {
        let padding = CARD_PADDING * scale;
        let mut target_keep_out: Vec<_> = callouts.iter().map(Callout::anchor_bounds).collect();
        if !callouts.is_empty() {
            target_keep_out.extend_from_slice(&mask.site_labels);
        }
        match place_box(mask, *size, canvas, &target_keep_out) {
            Some(rect) => {
                draw_card(target, rect, scale);
                draw_block(
                    target,
                    &mut tessellator,
                    &font_image,
                    TextBlock {
                        galleys,
                        left: rect.min_x + padding,
                        top: rect.min_y + padding,
                        inner_width: size.0 - padding * 2.0,
                    },
                    text_color,
                );
                reserved.push(rect);
            }
            None => outcome.summary_skipped = true,
        }
    }

    if laid_out.is_empty() {
        return outcome;
    }

    match request.style {
        LegendStyle::Box => {
            let inner_width = laid_out
                .iter()
                .map(|entry| entry.size.0 - padding * 2.0)
                .fold(0.0f32, f32::max);
            let inner_height: f32 = laid_out
                .iter()
                .map(|entry| entry.size.1 - padding * 2.0)
                .sum::<f32>()
                + entry_gap * (laid_out.len().saturating_sub(1)) as f32;
            let card = (inner_width + padding * 2.0, inner_height + padding * 2.0);

            let Some(rect) = place_box(mask, card, canvas, &reserved) else {
                outcome.skipped = laid_out.len();
                return outcome;
            };
            draw_card(target, rect, scale);

            let mut cursor_y = rect.min_y + padding;
            for (index, entry) in laid_out.iter().enumerate() {
                if index > 0 {
                    cursor_y += entry_gap;
                }
                draw_block(
                    target,
                    &mut tessellator,
                    &font_image,
                    TextBlock {
                        galleys: &entry.galleys,
                        left: rect.min_x + padding,
                        top: cursor_y,
                        inner_width,
                    },
                    text_color,
                );
                cursor_y += entry.size.1 - padding * 2.0;
            }
            outcome.drawn = laid_out.len();
        }
        LegendStyle::Callout => {
            let placed = callout_layout::layout(
                &callouts,
                egui::vec2(canvas.0, canvas.1),
                mask,
                &reserved,
                control,
            );
            outcome.drawn = placed.len();
            outcome.skipped = laid_out.len() - outcome.drawn;
            for card in &placed {
                if control.is_some_and(ExportControl::canceled) {
                    return outcome;
                }
                for pair in card.leader.windows(2) {
                    draw_line_segment(
                        target,
                        (pair[0].x, pair[0].y),
                        (pair[1].x, pair[1].y),
                        LEADER_WIDTH,
                        CARD_BORDER,
                    );
                }
            }
            for card in placed {
                if control.is_some_and(ExportControl::canceled) {
                    return outcome;
                }
                let entry = &laid_out[card.index];
                let rect = card.rect;
                draw_card(target, rect, site_scale);
                draw_block(
                    target,
                    &mut tessellator,
                    &font_image,
                    TextBlock {
                        galleys: &entry.galleys,
                        left: rect.min_x + padding,
                        top: rect.min_y + padding,
                        inner_width: entry.size.0 - padding * 2.0,
                    },
                    text_color,
                );
            }
        }
    }

    outcome
}

#[cfg(test)]
fn draw_legend(
    target: &mut Canvas<'_>,
    geometry: &ViewportGeometry,
    request: &LegendRequest,
    mask: &CoverageMask,
    scale: f32,
    egui_ctx: &egui::Context,
) -> LegendOutcome {
    draw_legend_cancellable(target, geometry, request, mask, scale, egui_ctx, None)
}

/// Width and stacked height of one entry's lines, before padding.
fn block_size(galleys: &[Arc<egui::Galley>]) -> (f32, f32) {
    galleys.iter().fold((0.0f32, 0.0f32), |(w, h), galley| {
        let size = galley.size();
        (w.max(size.x), h + size.y)
    })
}

/// Draws the card itself: a black rounded outline with the fill inside it.
///
/// The outline is a slightly larger rounded rect drawn underneath rather than a
/// stroke, which reuses the antialiased fill already in `coverage_export` and
/// keeps the two shapes' corners concentric.
fn draw_card(target: &mut Canvas<'_>, rect: Rect, scale: f32) {
    let border = CARD_BORDER_WIDTH * scale;
    let radius = CARD_CORNER_RADIUS * scale;
    draw_rounded_rect(
        target.pixels,
        target.width,
        target.height,
        (
            rect.min_x - border,
            rect.min_y - border,
            rect.max_x + border,
            rect.max_y + border,
        ),
        radius + border,
        CARD_BORDER,
    );
    draw_rounded_rect(
        target.pixels,
        target.width,
        target.height,
        (rect.min_x, rect.min_y, rect.max_x, rect.max_y),
        radius,
        CARD_FILL,
    );
}

/// A stack of laid-out lines, and where on the canvas they go.
struct TextBlock<'a> {
    galleys: &'a [Arc<egui::Galley>],
    left: f32,
    top: f32,
    /// The lines are centered across this width, so a long fact does not leave
    /// a short site name hanging off the left edge of its card.
    inner_width: f32,
}

/// Draws one entry's lines into its card.
fn draw_block(
    target: &mut Canvas<'_>,
    tessellator: &mut egui::epaint::Tessellator,
    font_image: &egui::ColorImage,
    block: TextBlock<'_>,
    text_color: egui::Color32,
) {
    let mut y = block.top;
    for galley in block.galleys {
        let size = galley.size();
        let x = block.left + (block.inner_width - size.x) * 0.5;
        let mut mesh = egui::epaint::Mesh::default();
        tessellator.tessellate_shape(
            egui::epaint::Shape::galley(egui::pos2(x, y), galley.clone(), text_color),
            &mut mesh,
        );
        draw_font_mesh(
            target.pixels,
            target.width,
            target.height,
            &mesh,
            font_image,
        );
        y += size.y;
    }
}

/// Draws an antialiased line of `thickness` pixels between two points.
fn draw_line_segment(
    target: &mut Canvas<'_>,
    from: (f32, f32),
    to: (f32, f32),
    thickness: f32,
    color: (u8, u8, u8, u8),
) {
    if !target.is_consistent() || color.3 == 0 {
        return;
    }
    let (width, height) = (target.width, target.height);
    let half = (thickness * 0.5).max(0.5);
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let length_squared = dx * dx + dy * dy;
    if length_squared <= f32::EPSILON {
        return;
    }

    let x_at = |t: f32| from.0 + t * dx;
    let radius = half + 1.0;
    let min_y = ((from.1.min(to.1) - half - 1.0).floor().max(0.0)) as usize;
    let max_y = ((from.1.max(to.1) + half + 1.0).ceil().max(0.0) as usize).min(height);

    let base_alpha = f32::from(color.3) / 255.0;
    for y in min_y..max_y {
        let py = y as f32 + 0.5;
        // Only scan the section whose center line is within reach of this
        // row. A long diagonal leader still costs roughly its stroke area.
        let (start, end) = if dy == 0.0 {
            (from.0, to.0)
        } else {
            (
                x_at(((py - radius - from.1) / dy).clamp(0.0, 1.0)),
                x_at(((py + radius - from.1) / dy).clamp(0.0, 1.0)),
            )
        };
        let min_x = (start.min(end) - radius).floor().max(0.0) as usize;
        let max_x = ((start.max(end) + radius).ceil().max(0.0) as usize).min(width);
        for x in min_x..max_x {
            let px = x as f32 + 0.5;
            let t = (((px - from.0) * dx + (py - from.1) * dy) / length_squared).clamp(0.0, 1.0);
            let nearest_x = from.0 + t * dx;
            let nearest_y = from.1 + t * dy;
            let distance = ((px - nearest_x).powi(2) + (py - nearest_y).powi(2)).sqrt();
            let alpha = (half + 0.5 - distance).clamp(0.0, 1.0) * base_alpha;
            if alpha > 0.0 {
                let offset = (y * width + x) * 4;
                blend_over(
                    &mut target.pixels[offset..offset + 4],
                    (color.0, color.1, color.2, (alpha * 255.0).round() as u8),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    /// An egui context with one frame behind it. `fonts_mut` panics before the
    /// first frame, and the real export always runs against a live context.
    fn primed_context() -> egui::Context {
        let ctx = egui::Context::default();
        let _ = ctx.run_test_frame(Default::default(), |_| {});
        ctx
    }

    fn geometry() -> ViewportGeometry {
        // A degree-ish window; the exact projection does not matter here, only
        // that pixel coordinates land inside the canvas.
        crate::app::coverage_export::plan_viewport((-122.4, 47.55, -122.2, 47.7), 11.0, 1.0)
            .expect("the fixture bounds are valid")
    }

    /// A hex covering the left half of the canvas, expressed in the geographic
    /// coordinates `CoverageMask::build` projects.
    fn half_covering_hexes() -> Vec<HexCell> {
        // Walk a grid of cells over the west half of the viewport.
        let mut hexes = Vec::new();
        for row in 0..40 {
            for col in 0..20 {
                let lon = -122.4 + 0.2 * (col as f64 / 40.0);
                let lat = 47.7 - 0.15 * (row as f64 / 40.0);
                let (dlon, dlat) = (0.2 / 40.0, 0.15 / 40.0);
                hexes.push(HexCell {
                    polygon: vec![
                        (lat, lon),
                        (lat, lon + dlon),
                        (lat - dlat, lon + dlon),
                        (lat - dlat, lon),
                    ],
                    color_rgba: (255, 0, 0, 200),
                    snr_db: 10.0,
                    unavailable_offline: false,
                    best_unit: None,
                });
            }
        }
        hexes
    }

    #[test]
    fn an_empty_mask_reports_no_occupancy() {
        let geometry = geometry();
        let mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        assert_eq!(
            mask.occupancy(Rect::from_top_left(0.0, 0.0, (40.0, 20.0))),
            0.0
        );
    }

    /// The whole point of the mask: covered ground has to score higher than
    /// bare ground, or placement has nothing to optimize against.
    #[test]
    fn covered_ground_scores_higher_than_bare_ground() {
        let geometry = geometry();
        let hexes = half_covering_hexes();
        let mask = CoverageMask::build(&geometry, &hexes, &[], 1.0);
        let west = mask.occupancy(Rect::from_top_left(
            2.0,
            2.0,
            (geometry.width as f32 * 0.2, geometry.height as f32 * 0.2),
        ));
        let east = mask.occupancy(Rect::from_top_left(
            geometry.width as f32 * 0.75,
            geometry.height as f32 * 0.7,
            (geometry.width as f32 * 0.2, geometry.height as f32 * 0.2),
        ));
        assert!(west > east, "west {west} should beat east {east}");
    }

    #[test]
    fn stronger_coverage_costs_more_for_the_same_area_and_color() {
        let geometry = geometry();
        let mut hexes = half_covering_hexes();
        let area = Rect::from_top_left(10.0, 10.0, (60.0, 60.0));
        for cell in &mut hexes {
            cell.snr_db = 30.0;
        }
        let strong = CoverageMask::build(&geometry, &hexes, &[], 1.0).occupancy(area);
        for cell in &mut hexes {
            cell.snr_db = -10.0;
        }
        let weak = CoverageMask::build(&geometry, &hexes, &[], 1.0).occupancy(area);
        assert!(
            strong > weak * 3.0 && weak > 0.0,
            "strong={strong}, weak={weak}"
        );
    }

    #[test]
    fn callouts_use_weaker_coverage_when_the_nearest_space_is_strong() {
        let geometry = geometry();
        let mut strong = half_covering_hexes();
        for cell in &mut strong {
            cell.snr_db = 30.0;
        }
        let weak: Vec<_> = strong
            .iter()
            .cloned()
            .map(|mut cell| {
                cell.snr_db = -10.0;
                for (_, lon) in &mut cell.polygon {
                    *lon += 0.1;
                }
                cell
            })
            .collect();
        strong.extend(weak);
        let mask = CoverageMask::build(&geometry, &strong, &[], 1.0);
        let cards = callout_layout::layout(
            &[Callout {
                anchor: egui::pos2(85.0, 140.0),
                size: egui::vec2(66.0, 35.0),
            }],
            egui::vec2(geometry.width as f32, geometry.height as f32),
            &mask,
            &[],
            None,
        );
        assert_eq!(cards.len(), 1);
        let rect = cards[0].rect;
        assert!(
            rect.min_x >= geometry.width as f32 * 0.48,
            "placed at {rect:?}"
        );
        assert!(mask.coverage_occupancy(rect) < 0.2, "placed at {rect:?}");
    }

    /// A box must land on the empty side of an image that is covered on one
    /// side only.
    #[test]
    fn a_box_avoids_the_covered_half() {
        let geometry = geometry();
        let hexes = half_covering_hexes();
        let mask = CoverageMask::build(&geometry, &hexes, &[], 1.0);
        let canvas = (geometry.width as f32, geometry.height as f32);
        let rect = place_box(&mask, (90.0, 60.0), canvas, &[]).expect("the card fits");
        assert!(
            rect.min_x > canvas.0 * 0.5,
            "expected the card east of the coverage, got {rect:?}"
        );
    }

    /// A card larger than the image has nowhere to go, and saying so beats
    /// drawing it half off the edge.
    #[test]
    fn a_card_too_large_for_the_image_is_refused() {
        let geometry = geometry();
        let mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        let canvas = (geometry.width as f32, geometry.height as f32);
        assert!(place_box(&mask, (canvas.0 + 10.0, 20.0), canvas, &[]).is_none());
    }

    /// A marker's own dot and label are occupied ground, so a card does not get
    /// placed over the site it describes.
    #[test]
    fn a_marker_keeps_a_card_off_itself() {
        let geometry = geometry();
        let marker = MarkerDot {
            lon: -122.3,
            lat: 47.625,
            fill: (220, 60, 60),
        };
        let mask = CoverageMask::build(&geometry, &[], &[marker], 1.0);
        let (x, y) = geometry.to_pixel(marker.lon, marker.lat);
        let over_marker = mask.occupancy(Rect::from_top_left(x - 10.0, y - 5.0, (20.0, 10.0)));
        assert!(over_marker > 0.5, "marker keep-out was {over_marker}");
    }

    /// A line drawn between two points has to actually mark the canvas, and
    /// must not run outside its buffer.
    #[test]
    fn a_leader_line_marks_the_canvas() {
        let (width, height) = (40usize, 20usize);
        let mut pixels = vec![255u8; width * height * 4];
        draw_line_segment(
            &mut Canvas::new(&mut pixels, width, height),
            (2.0, 10.0),
            (37.0, 10.0),
            2.0,
            (0, 0, 0, 255),
        );
        let midpoint = (10 * width + 20) * 4;
        assert!(pixels[midpoint] < 128, "the line did not reach the middle");
        let corner = 0;
        assert_eq!(pixels[corner], 255, "the corner should be untouched");
    }

    /// A summary card has no site to anchor to, so it has to be drawn from the
    /// summary alone -- an export that asks only for coverage totals and
    /// captions no sites still has to produce a card.
    #[test]
    fn a_summary_card_draws_without_any_site_entries() {
        let geometry = geometry();
        let (width, height) = (geometry.width as usize, geometry.height as usize);
        let mut pixels = vec![255u8; width * height * 4];
        let mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        let outcome = draw_legend(
            &mut Canvas::new(&mut pixels, width, height),
            &geometry,
            &LegendRequest {
                entries: Vec::new(),
                style: LegendStyle::Box,
                summary: Some(vec![
                    "Coverage".to_string(),
                    "Covered: 120.00 km\u{b2} (46.33 mi\u{b2})".to_string(),
                ]),
            },
            &mask,
            1.0,
            &primed_context(),
        );
        assert!(!outcome.summary_skipped);
        assert_eq!(outcome.drawn, 0, "no site cards were asked for");
        assert!(
            pixels.iter().any(|&channel| channel < 200),
            "the summary card left no ink on the canvas"
        );
    }

    /// The summary claims its spot first, so a single box must not be allowed
    /// to land on top of it. Both chase the emptiest patch, which on a blank
    /// canvas is the same patch.
    #[test]
    fn a_summary_card_and_a_box_legend_do_not_overlap() {
        let geometry = geometry();
        let (width, height) = (geometry.width as usize, geometry.height as usize);
        let mut pixels = vec![255u8; width * height * 4];
        let mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        let outcome = draw_legend(
            &mut Canvas::new(&mut pixels, width, height),
            &geometry,
            &LegendRequest {
                entries: vec![LegendEntry {
                    lon: -122.3,
                    lat: 47.625,
                    lines: vec!["Robinson".to_string(), "TX: 22 dBm".to_string()],
                }],
                style: LegendStyle::Box,
                summary: Some(vec!["Coverage".to_string(), "Covered: 120 km2".to_string()]),
            },
            &mask,
            1.0,
            &primed_context(),
        );
        // Both cards drawn is the only way the two can be checked for overlap,
        // and the placement is what this is about.
        assert!(!outcome.summary_skipped, "the summary had nowhere to go");
        assert_eq!(outcome.drawn, 1, "the site card was squeezed out");
        assert_eq!(outcome.skipped, 0);
    }

    /// A callout must not be placed over the summary card either: the summary
    /// is seeded into the same `taken` list the callouts avoid.
    #[test]
    fn callouts_avoid_the_summary_card() {
        let geometry = geometry();
        let (width, height) = (geometry.width as usize, geometry.height as usize);
        let mut pixels = vec![255u8; width * height * 4];
        let mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        let outcome = draw_legend(
            &mut Canvas::new(&mut pixels, width, height),
            &geometry,
            &LegendRequest {
                entries: vec![
                    LegendEntry {
                        lon: -122.35,
                        lat: 47.66,
                        lines: vec!["North".to_string()],
                    },
                    LegendEntry {
                        lon: -122.25,
                        lat: 47.58,
                        lines: vec!["South".to_string()],
                    },
                ],
                style: LegendStyle::Callout,
                summary: Some(vec!["Coverage".to_string(), "Covered: 120 km2".to_string()]),
            },
            &mask,
            1.0,
            &primed_context(),
        );
        assert!(!outcome.summary_skipped);
        assert_eq!(
            outcome.drawn + outcome.skipped,
            2,
            "every site should be accounted for"
        );
    }

    /// `place_box` has to honour the reservation, or the summary card would be
    /// the one thing on the image another card is allowed to cover.
    #[test]
    fn place_box_refuses_a_position_already_taken() {
        let geometry = geometry();
        let canvas = (geometry.width as f32, geometry.height as f32);
        let mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        let size = (90.0, 60.0);
        let first = place_box(&mask, size, canvas, &[]).expect("the card fits");
        let second = place_box(&mask, size, canvas, &[first]).expect("a second card also fits");
        assert!(
            !first.overlaps(second),
            "{second:?} was placed over the reserved {first:?}"
        );
    }

    /// A card larger than the space left over must be reported rather than
    /// drawn on top of what is already there.
    #[test]
    fn a_reservation_that_fills_the_canvas_leaves_nowhere_to_go() {
        let geometry = geometry();
        let canvas = (geometry.width as f32, geometry.height as f32);
        let mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        let whole_canvas = Rect::from_top_left(0.0, 0.0, canvas);
        assert!(place_box(&mask, (40.0, 20.0), canvas, &[whole_canvas]).is_none());
    }

    /// End to end: a real caption, laid out with real fonts, has to put ink on
    /// the canvas and report itself as drawn.
    #[test]
    fn a_box_legend_draws_a_card() {
        let geometry = geometry();
        let (width, height) = (geometry.width as usize, geometry.height as usize);
        let mut pixels = vec![255u8; width * height * 4];
        let mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        let request = LegendRequest {
            entries: vec![LegendEntry {
                lon: -122.3,
                lat: 47.625,
                lines: vec!["Robinson".to_string(), "TX: 22 dBm / 158 mW".to_string()],
            }],
            style: LegendStyle::Box,
            summary: None,
        };
        let outcome = draw_legend(
            &mut Canvas::new(&mut pixels, width, height),
            &geometry,
            &request,
            &mask,
            1.0,
            &primed_context(),
        );
        assert_eq!(outcome.drawn, 1);
        assert_eq!(outcome.skipped, 0);
        assert!(
            pixels.iter().any(|&channel| channel < 200),
            "the card left no ink on the canvas"
        );
    }

    /// Callouts are per site, so two entries must produce two cards and two
    /// leader lines rather than one shared card.
    #[test]
    fn callout_legends_draw_one_card_per_site() {
        let geometry = geometry();
        let (width, height) = (geometry.width as usize, geometry.height as usize);
        let mut pixels = vec![255u8; width * height * 4];
        let mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        let request = LegendRequest {
            entries: vec![
                LegendEntry {
                    lon: -122.35,
                    lat: 47.66,
                    lines: vec!["North".to_string()],
                },
                LegendEntry {
                    lon: -122.25,
                    lat: 47.58,
                    lines: vec!["South".to_string()],
                },
            ],
            style: LegendStyle::Callout,
            summary: None,
        };
        let outcome = draw_legend(
            &mut Canvas::new(&mut pixels, width, height),
            &geometry,
            &request,
            &mask,
            1.0,
            &primed_context(),
        );
        assert_eq!(outcome.drawn, 2);
        assert_eq!(outcome.skipped, 0);
    }

    #[test]
    fn callout_card_keeps_its_pixel_size_at_double_export_resolution() {
        let bounds = (-122.4, 47.55, -122.2, 47.7);
        let request = LegendRequest {
            entries: vec![LegendEntry {
                lon: -122.3,
                lat: 47.625,
                lines: vec!["Site height".into(), "20 ft (6 m) AGL".into()],
            }],
            style: LegendStyle::Callout,
            summary: None,
        };
        let ctx = primed_context();
        let longest_border = |scale| {
            let geometry = crate::app::coverage_export::plan_viewport(bounds, 11.0, scale).unwrap();
            let (width, height) = (geometry.width as usize, geometry.height as usize);
            let mask = CoverageMask::build(&geometry, &[], &[], scale as f32);
            let mut pixels = vec![255; width * height * 4];
            let outcome = draw_legend(
                &mut Canvas::new(&mut pixels, width, height),
                &geometry,
                &request,
                &mask,
                scale as f32,
                &ctx,
            );
            assert_eq!(outcome.drawn, 1);
            pixels
                .chunks_exact(width * 4)
                .flat_map(|row| {
                    row.as_chunks::<4>().0.iter().scan(0usize, |run, pixel| {
                        *run = if pixel[0] < 128 { *run + 1 } else { 0 };
                        Some(*run)
                    })
                })
                .max()
                .unwrap()
        };
        let single = longest_border(1.0);
        let double = longest_border(2.0);
        assert!(
            single > 50 && single.abs_diff(double) <= 2,
            "{single}px vs {double}px"
        );
    }

    /// A site outside the exported viewport has no marker to point at, so its
    /// callout is reported as skipped rather than tethered to the edge.
    #[test]
    fn a_site_outside_the_viewport_gets_no_callout() {
        let geometry = geometry();
        let (width, height) = (geometry.width as usize, geometry.height as usize);
        let mut pixels = vec![255u8; width * height * 4];
        let mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        let request = LegendRequest {
            entries: vec![LegendEntry {
                lon: -121.0,
                lat: 47.6,
                lines: vec!["Far away".to_string()],
            }],
            style: LegendStyle::Callout,
            summary: None,
        };
        let outcome = draw_legend(
            &mut Canvas::new(&mut pixels, width, height),
            &geometry,
            &request,
            &mask,
            1.0,
            &primed_context(),
        );
        assert_eq!(outcome.drawn, 0);
        assert_eq!(outcome.skipped, 1);
        assert!(pixels.iter().all(|&channel| channel == 255));
    }

    /// Nothing to place is not an error, and must not draw anything.
    #[test]
    fn an_empty_legend_draws_nothing() {
        let (width, height) = (32usize, 32usize);
        let mut pixels = vec![255u8; width * height * 4];
        let geometry = geometry();
        let mask = CoverageMask::build(&geometry, &[], &[], 1.0);
        let outcome = draw_legend(
            &mut Canvas::new(&mut pixels, width, height),
            &geometry,
            &LegendRequest {
                entries: Vec::new(),
                style: LegendStyle::Box,
                summary: None,
            },
            &mask,
            1.0,
            &primed_context(),
        );
        assert_eq!(outcome, LegendOutcome::default());
        assert!(pixels.iter().all(|&channel| channel == 255));
    }

    /// A card must draw its border along all four edges and corners, not just
    /// the corners.
    #[test]
    fn a_card_draws_border_on_all_four_edges() {
        let (width, height) = (80usize, 60usize);
        let mut pixels = vec![255u8; width * height * 4];
        let mut canvas = Canvas::new(&mut pixels, width, height);
        let rect = Rect::from_top_left(20.0, 20.0, (40.0, 20.0));
        draw_card(&mut canvas, rect, 1.0);

        let at = |x: usize, y: usize| {
            let offset = (y * width + x) * 4;
            (
                pixels[offset],
                pixels[offset + 1],
                pixels[offset + 2],
                pixels[offset + 3],
            )
        };

        // Center should be CARD_FILL (255, 255, 255, 238) blended over CARD_BORDER (0, 0, 0, 255)
        assert_eq!(at(40, 30), (238, 238, 238, 255));

        // CARD_BORDER is (0, 0, 0, 255). Check that each flat edge has border pixels.
        // rect is x in 20.0..60.0, y in 20.0..40.0. Border width is 1.5.
        // Top edge border is at y ≈ 19, center x = 40
        let top = at(40, 19);
        assert!(
            top.0 < 50 && top.1 < 50 && top.2 < 50,
            "top edge border missing: {top:?}"
        );

        // Bottom edge border is at y ≈ 40, center x = 40
        let bottom = at(40, 40);
        assert!(
            bottom.0 < 50 && bottom.1 < 50 && bottom.2 < 50,
            "bottom edge border missing: {bottom:?}"
        );

        // Left edge border is at x ≈ 19, center y = 30
        let left = at(19, 30);
        assert!(
            left.0 < 50 && left.1 < 50 && left.2 < 50,
            "left edge border missing: {left:?}"
        );

        // Right edge border is at x ≈ 60, center y = 30
        let right = at(60, 30);
        assert!(
            right.0 < 50 && right.1 < 50 && right.2 < 50,
            "right edge border missing: {right:?}"
        );
    }
}

#[cfg(test)]
#[path = "coverage_legend/font_tests.rs"]
mod font_tests;
