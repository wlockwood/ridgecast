//! Raster coverage aligned to a common Web Mercator pixel grid.

use std::{collections::BTreeMap, fmt};

use image::ImageEncoder as _;

use crate::app::coverage_export::{
    ViewportGeometry, fill_straight_alpha_polygon, lat_to_world_y, lon_to_world_x,
};
use crate::coverage_bands::{MISSING_TERRAIN_RGBA, STANDARD_COVERAGE_ALPHA};
use crate::engine::site_finder::{GRID_LAT_M_PER_DEG, GRID_LON_M_PER_DEG};
use crate::export_job::ExportControl;
use crate::graph::models::NodeId;
use crate::jobs::HexCell;

use super::model::{CoverageInput, MERCATOR_LATITUDE_LIMIT, cell_is_visible, wrap_longitude};
use super::size::{MAX_HTML_BYTES, base64_bytes};

const MAX_SPARSE_IMAGES: usize = 16;
const SPARSE_TILE_SIDE: u32 = 1_024;

pub(crate) struct CoverageImage {
    /// None is the network-wide best-serving-site layer.
    pub(crate) site_id: Option<NodeId>,
    pub(crate) png: Vec<u8>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Geographic pixel edges in NW, NE, SE, SW order. Each point is [longitude, latitude].
    pub(crate) corners: [[f64; 2]; 4],
}

struct RasterCell<'a> {
    polygon: &'a [(f64, f64)],
    rgba: [u8; 4],
}

#[derive(Clone, Copy)]
pub(crate) struct WebRasterLimits {
    pub(crate) max_side: u32,
    pub(crate) max_pixels: u64,
    pub(crate) resolution_scale: f64,
}

impl Default for WebRasterLimits {
    fn default() -> Self {
        Self {
            max_side: 4_096,
            max_pixels: 8_388_608,
            resolution_scale: 1.0,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WebCoverageError {
    Canceled,
    Limit(String),
    Failed(String),
}

impl fmt::Display for WebCoverageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Canceled => f.write_str("Export canceled."),
            Self::Limit(message) | Self::Failed(message) => f.write_str(message),
        }
    }
}

pub(crate) fn render_web_coverage(
    input: &CoverageInput,
    limits: &WebRasterLimits,
    control: &ExportControl,
) -> Result<Vec<CoverageImage>, WebCoverageError> {
    let mut remaining = MAX_HTML_BYTES.saturating_sub(super::html::fixed_html_bytes());
    let network_cells: Vec<_> = input
        .cells
        .iter()
        .filter(|cell| cell_is_visible(cell))
        .map(|cell| RasterCell {
            polygon: &cell.polygon,
            rgba: cell_color(cell),
        })
        .collect();
    let radius = input.metadata.grid_resolution_m;
    let mut images = render_layer(
        &network_cells,
        radius,
        None,
        limits,
        control,
        &mut remaining,
    )?;
    drop(network_cells);
    for (site, cells) in site_raster_cells(input, control)? {
        images.extend(render_layer(
            &cells,
            radius,
            Some(site),
            limits,
            control,
            &mut remaining,
        )?);
    }
    Ok(images)
}

fn site_raster_cells<'a>(
    input: &'a CoverageInput,
    control: &ExportControl,
) -> Result<BTreeMap<NodeId, Vec<RasterCell<'a>>>, WebCoverageError> {
    let mut sites: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for cell in &input.cells {
        check(control)?;
        let Some(best) = &cell.best_unit else {
            continue;
        };
        for margin in &best.margins {
            let db = f64::from(margin.fade_margin_db);
            if db.is_finite()
                && db >= input.fade_threshold_db
                && let Some(site) = best.nodes.get(margin.node_index as usize)
            {
                sites.entry(site.id).or_default().push(RasterCell {
                    polygon: &cell.polygon,
                    rgba: rgba_bytes(
                        input
                            .metadata
                            .colors
                            .color_rgba(db, STANDARD_COVERAGE_ALPHA),
                    ),
                });
            }
        }
    }
    Ok(sites)
}

fn render_layer(
    cells: &[RasterCell<'_>],
    radius: f64,
    site_id: Option<NodeId>,
    limits: &WebRasterLimits,
    control: &ExportControl,
    remaining: &mut u64,
) -> Result<Vec<CoverageImage>, WebCoverageError> {
    let Some(layout) = plan_raster(cells, radius, limits, control)? else {
        return Ok(Vec::new());
    };
    let mut images = Vec::with_capacity(layout.pieces.len());
    let mut projected = Vec::new();
    let mut points = Vec::new();
    for piece in layout.pieces {
        check(control)?;
        let canvas = piece.geometry;
        let mut pixels = vec![0; canvas.total_pixels() as usize * 4];
        let start_x = canvas.x0 + piece.world_offset * canvas.world_size;
        for cell in cells {
            check(control)?;
            project_cell(cell.polygon, layout.split, &mut projected);
            for &offset in offsets(layout.split) {
                points.clear();
                points.extend(projected.iter().map(|&[x, y]| {
                    (
                        (x + offset) * canvas.world_size - start_x,
                        y * canvas.world_size - canvas.y0,
                    )
                }));
                if points.iter().all(|&(x, _)| x <= 0.0)
                    || points.iter().all(|&(x, _)| x >= f64::from(canvas.width))
                    || points.iter().all(|&(_, y)| y <= 0.0)
                    || points.iter().all(|&(_, y)| y >= f64::from(canvas.height))
                {
                    continue;
                }
                fill_straight_alpha_polygon(
                    &mut pixels,
                    (canvas.width as usize, canvas.height as usize),
                    &points,
                    cell.rgba,
                    &control.flag,
                );
            }
        }
        check(control)?;
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(control.writer(&mut png))
            .write_image(
                &pixels,
                canvas.width,
                canvas.height,
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|error| {
                check(control).err().unwrap_or_else(|| {
                    WebCoverageError::Failed(format!("Could not encode coverage image. {error}"))
                })
            })?;
        check(control)?;
        *remaining = remaining.checked_sub(image_bytes(png.len())).ok_or_else(|| {
            WebCoverageError::Limit("The coverage layers exceed the single-file HTML limit. Try Reduced coverage detail or share fewer sites.".into())
        })?;
        let w = f64::from(canvas.width);
        let h = f64::from(canvas.height);
        images.push(CoverageImage {
            site_id,
            png,
            width: canvas.width,
            height: canvas.height,
            corners: [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)].map(|(x, y)| {
                let (lon, lat) = canvas.to_lon_lat(x, y);
                [lon, lat]
            }),
        });
    }
    Ok(images)
}

pub(super) fn image_bytes(png_len: usize) -> u64 {
    base64_bytes(png_len as u64) + 256
}

fn check(control: &ExportControl) -> Result<(), WebCoverageError> {
    control.check().map_err(|_| WebCoverageError::Canceled)
}

pub(super) fn cell_color(cell: &HexCell) -> [u8; 4] {
    if cell.color_rgba.3 == 0 && cell.unavailable_offline {
        rgba_bytes(MISSING_TERRAIN_RGBA)
    } else {
        rgba_bytes(cell.color_rgba)
    }
}

pub(super) fn rgba_bytes((red, green, blue, alpha): (u8, u8, u8, u8)) -> [u8; 4] {
    [red, green, blue, alpha]
}

struct RasterLayout {
    split: bool,
    pieces: Vec<RasterPiece>,
}

fn offsets(split: bool) -> &'static [f64] {
    if split { &[0.0] } else { &[-1.0, 0.0, 1.0] }
}

struct RasterPiece {
    geometry: ViewportGeometry,
    world_offset: f64,
}

#[derive(Clone, Copy)]
struct Extent {
    west: f64,
    east: f64,
    north: f64,
    south: f64,
}

impl Default for Extent {
    fn default() -> Self {
        Self {
            west: f64::INFINITY,
            east: f64::NEG_INFINITY,
            north: f64::INFINITY,
            south: f64::NEG_INFINITY,
        }
    }
}

impl Extent {
    fn add(&mut self, [x, y]: [f64; 2]) {
        self.west = self.west.min(x);
        self.east = self.east.max(x);
        self.north = self.north.min(y);
        self.south = self.south.max(y);
    }

    fn include(&mut self, polygon: Self, offset: f64, band: usize) {
        let left = band as f64;
        let west = (polygon.west + offset).max(left);
        let east = (polygon.east + offset).min(left + 1.0);
        if west < east {
            self.add([west, polygon.north]);
            self.add([east, polygon.south]);
        }
    }

    fn pixels(self, world_size: f64, band: usize) -> Option<PixelBounds> {
        if self.west >= self.east || self.north >= self.south {
            return None;
        }
        let world_offset = band as f64;
        Some(PixelBounds {
            left: ((self.west - world_offset) * world_size).floor() as u64,
            right: ((self.east - world_offset) * world_size).ceil() as u64,
            top: (self.north * world_size).floor() as u64,
            bottom: (self.south * world_size).ceil() as u64,
        })
    }
}

#[derive(Clone, Copy)]
struct PixelBounds {
    left: u64,
    right: u64,
    top: u64,
    bottom: u64,
}

impl PixelBounds {
    fn size(self) -> (u64, u64) {
        (self.right - self.left, self.bottom - self.top)
    }

    fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            right: self.right.max(other.right),
            top: self.top.min(other.top),
            bottom: self.bottom.max(other.bottom),
        }
    }

    fn raster_piece(self, world_size: f64, band: usize) -> RasterPiece {
        let (width, height) = self.size();
        RasterPiece {
            geometry: ViewportGeometry {
                world_size,
                x0: self.left as f64,
                y0: self.top as f64,
                width: width as u32,
                height: height as u32,
            },
            world_offset: band as f64,
        }
    }
}

fn plan_raster(
    cells: &[RasterCell<'_>],
    radius: f64,
    limits: &WebRasterLimits,
    control: &ExportControl,
) -> Result<Option<RasterLayout>, WebCoverageError> {
    check(control)?;
    if !(0.0 < limits.resolution_scale && limits.resolution_scale <= 1.0) {
        return Err(WebCoverageError::Failed(
            "Choose a coverage resolution above zero and at most 100%.".into(),
        ));
    }
    let mut canonical = Extent::default();
    let mut wrapped = Extent::default();
    let mut min_abs_lat = 90.0_f64;
    let mut north_lat = f64::NEG_INFINITY;
    let mut south_lat = f64::INFINITY;
    for cell in cells {
        check(control)?;
        if cell.polygon.len() < 3 {
            return Err(WebCoverageError::Failed(
                "An RF coverage cell has an invalid polygon.".into(),
            ));
        }
        for &(lat, lon) in cell.polygon {
            if !lon.is_finite() || !(-90.0..=90.0).contains(&lat) {
                return Err(WebCoverageError::Failed(
                    "An RF coverage cell has invalid coordinates.".into(),
                ));
            }
            if lat.abs() > MERCATOR_LATITUDE_LIMIT {
                return Err(WebCoverageError::Failed("The RF coverage extends outside Web Mercator (85.051° latitude). Export with coverage disabled to share the sites and links.".into()));
            }
            let x = lon_to_world_x(wrap_longitude(lon), 1.0);
            let y = lat_to_world_y(lat, 1.0).clamp(0.0, 1.0);
            canonical.add([x, y]);
            wrapped.add([if x < 0.5 { x + 1.0 } else { x }, y]);
            min_abs_lat = min_abs_lat.min(lat.abs());
            north_lat = north_lat.max(lat);
            south_lat = south_lat.min(lat);
        }
    }
    if !canonical.west.is_finite() {
        return Ok(None);
    }
    // A regional footprint on both sides of 180° is compact when unwrapped.
    // Keep its two halves as separate overlays with a pixel edge on that meridian.
    let split = canonical.east - canonical.west > 0.5
        && wrapped.east - wrapped.west < canonical.east - canonical.west;
    let mut extents = [Extent::default(); 2];
    let mut projected = Vec::new();
    for cell in cells {
        check(control)?;
        let bands = cell_extents(cell.polygon, split, &mut projected);
        for (extent, band) in extents.iter_mut().zip(bands) {
            if band.west < band.east && band.north < band.south {
                extent.add([band.west, band.north]);
                extent.add([band.east, band.south]);
            }
        }
    }

    if south_lat <= 0.0 && north_lat >= 0.0 {
        min_abs_lat = 0.0;
    }
    // The shared RF grid defines the nominal hex width and height. Use the
    // smaller projected axis to keep at least two pixels across an ordinary
    // cell at full resolution, including at high latitudes.
    let cell_width = radius * 3.0_f64.sqrt() / GRID_LON_M_PER_DEG / 360.0;
    let cell_height = 2.0 * radius / GRID_LAT_M_PER_DEG / 360.0 / min_abs_lat.to_radians().cos();
    let world_size = (2.0 / cell_width.min(cell_height) * limits.resolution_scale).ceil();
    if !(1.0..=(1u64 << 52) as f64).contains(&world_size) {
        return Err(WebCoverageError::Failed(
            "The completed RF run has an unsupported coverage grid resolution.".into(),
        ));
    }
    let bounds: Vec<_> = extents
        .into_iter()
        .enumerate()
        .filter_map(|(band, extent)| extent.pixels(world_size, band).map(|pixels| (band, pixels)))
        .collect();
    if fits(&bounds, limits) {
        return Ok(Some(make_layout(split, world_size, bounds)));
    }
    if let Some(sparse) = sparse_layout(cells, split, world_size, limits, control)? {
        return Ok(Some(sparse));
    }
    let dimension_labels = bounds
        .iter()
        .map(|(_, pixels)| {
            let (width, height) = pixels.size();
            format!("{width} × {height}")
        })
        .collect::<Vec<_>>();
    Err(WebCoverageError::Limit(format!(
        "Coverage needs {} px at this resolution. The limits are {} px per side and {} total pixels. Choose a lower coverage resolution.",
        dimension_labels.join(" and "),
        limits.max_side,
        limits.max_pixels,
    )))
}

fn fits(bounds: &[(usize, PixelBounds)], limits: &WebRasterLimits) -> bool {
    let side = u64::from(limits.max_side);
    let max_pixels = limits.max_pixels.min((usize::MAX / 4) as u64);
    let mut total = 0_u64;
    bounds.iter().all(|(_, pixels)| {
        let (width, height) = pixels.size();
        total = total.saturating_add(width.saturating_mul(height));
        width <= side && height <= side && total <= max_pixels
    })
}

fn make_layout(split: bool, world_size: f64, bounds: Vec<(usize, PixelBounds)>) -> RasterLayout {
    RasterLayout {
        split,
        pieces: bounds
            .into_iter()
            .map(|(band, pixels)| pixels.raster_piece(world_size, band))
            .collect(),
    }
}

/// Keep only blocks touched by coverage, trimming each to its occupied pixel bounds. All block
/// edges are integer coordinates in the original grid, and share its scale and pixel centers.
fn sparse_layout(
    cells: &[RasterCell<'_>],
    split: bool,
    world_size: f64,
    limits: &WebRasterLimits,
    control: &ExportControl,
) -> Result<Option<RasterLayout>, WebCoverageError> {
    let side = u64::from(SPARSE_TILE_SIDE.min(limits.max_side));
    if side == 0 {
        return Ok(None);
    }
    let mut tiles = BTreeMap::<(usize, u64, u64), PixelBounds>::new();
    let mut projected = Vec::new();
    for cell in cells {
        check(control)?;
        let bands = cell_extents(cell.polygon, split, &mut projected);
        for (band, extent) in bands.into_iter().enumerate() {
            let Some(pixels) = extent.pixels(world_size, band) else {
                continue;
            };
            let (width, height) = pixels.size();
            if width == 0 || height == 0 {
                continue;
            }
            for y in pixels.top / side..=(pixels.bottom - 1) / side {
                for x in pixels.left / side..=(pixels.right - 1) / side {
                    let part = PixelBounds {
                        left: pixels.left.max(x * side),
                        right: pixels.right.min((x + 1) * side),
                        top: pixels.top.max(y * side),
                        bottom: pixels.bottom.min((y + 1) * side),
                    };
                    tiles
                        .entry((band, y, x))
                        .and_modify(|bounds| *bounds = bounds.union(part))
                        .or_insert(part);
                    if tiles.len() > MAX_SPARSE_IMAGES {
                        return Ok(None);
                    }
                }
            }
        }
    }
    let bounds: Vec<_> = tiles
        .into_iter()
        .map(|((band, _, _), pixels)| (band, pixels))
        .collect();
    Ok(fits(&bounds, limits).then(|| make_layout(split, world_size, bounds)))
}

fn cell_extents(cell: &[(f64, f64)], split: bool, projected: &mut Vec<[f64; 2]>) -> [Extent; 2] {
    project_cell(cell, split, projected);
    let mut polygon = Extent::default();
    for &point in projected.iter() {
        polygon.add(point);
    }
    let mut extents = [Extent::default(); 2];
    let band_count = if split { 2 } else { 1 };
    for (band, extent) in extents[..band_count].iter_mut().enumerate() {
        for &offset in offsets(split) {
            extent.include(polygon, offset, band);
        }
    }
    extents
}

fn project_cell(cell: &[(f64, f64)], split: bool, projected: &mut Vec<[f64; 2]>) {
    projected.clear();
    let Some(&(_, lon)) = cell.first() else {
        return;
    };
    let mut anchor = lon_to_world_x(wrap_longitude(lon), 1.0);
    if split && anchor < 0.5 {
        anchor += 1.0;
    }
    projected.extend(cell.iter().map(|&(lat, lon)| {
        let x = lon_to_world_x(wrap_longitude(lon), 1.0);
        let delta = x - anchor;
        let nearby = if (-0.5..0.5).contains(&delta) {
            x
        } else {
            x - delta.round()
        };
        [nearby, lat_to_world_y(lat, 1.0).clamp(0.0, 1.0)]
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::web_map_export::model::coverage_fixture;

    fn rect(west: f64, south: f64, east: f64, north: f64, color: (u8, u8, u8, u8)) -> HexCell {
        HexCell {
            polygon: vec![(south, west), (south, east), (north, east), (north, west)],
            color_rgba: color,
            snr_db: 10.0,
            unavailable_offline: false,
            best_unit: None,
        }
    }

    fn png(image: &CoverageImage) -> image::RgbaImage {
        let png = image::load_from_memory_with_format(&image.png, image::ImageFormat::Png)
            .unwrap()
            .into_rgba8();
        assert_eq!(png.dimensions(), (image.width, image.height));
        png
    }

    fn projected_pixel(image: &CoverageImage, lon: f64, lat: f64) -> (u32, u32) {
        let [nw, ne, se, _] = image.corners;
        let x = (lon - nw[0]) / (ne[0] - nw[0]);
        let y = (lat_to_world_y(lat, 1.0) - lat_to_world_y(nw[1], 1.0))
            / (lat_to_world_y(se[1], 1.0) - lat_to_world_y(nw[1], 1.0));
        (
            (x * f64::from(image.width)).floor() as u32,
            (y * f64::from(image.height)).floor() as u32,
        )
    }

    #[test]
    fn web_map_site_rasters_include_a_radio_where_another_radio_wins() {
        use crate::jobs::{BestUnitCoverage, CoverageNodeMargin, CoverageNodeSummary};
        let nodes = [
            CoverageNodeSummary {
                id: 1,
                name: "West".into(),
            },
            CoverageNodeSummary {
                id: 2,
                name: "East".into(),
            },
        ]
        .into();
        let coverage = BestUnitCoverage {
            nodes,
            winner_index: 0,
            margins: vec![
                CoverageNodeMargin {
                    node_index: 0,
                    fade_margin_db: 22.0,
                },
                CoverageNodeMargin {
                    node_index: 1,
                    fade_margin_db: 12.0,
                },
            ],
            directional_margins: Vec::new(),
        };
        let input = coverage_fixture(
            vec![HexCell {
                snr_db: 22.0,
                best_unit: Some(coverage),
                ..rect(0.0, 0.0, 0.01, 0.01, (80, 30, 220, 255))
            }],
            50.0,
        );
        let images = render_web_coverage(
            &input,
            &WebRasterLimits::default(),
            &ExportControl::default(),
        )
        .unwrap();
        assert_eq!(
            images.iter().map(|image| image.site_id).collect::<Vec<_>>(),
            [None, Some(1), Some(2)]
        );
        let sample = |image: &CoverageImage| {
            let (x, y) = projected_pixel(image, 0.005, 0.005);
            png(image).get_pixel(x, y).0
        };
        let fade = |db| {
            rgba_bytes(
                input
                    .metadata
                    .colors
                    .color_rgba(db, STANDARD_COVERAGE_ALPHA),
            )
        };
        assert_eq!(sample(&images[0]), [80, 30, 220, 255]);
        assert_eq!(sample(&images[1]), fade(22.0));
        assert_eq!(sample(&images[2]), fade(12.0));
        assert_ne!(fade(22.0), fade(12.0));
    }

    #[test]
    fn web_map_coverage_preserves_alpha_and_missing_terrain() {
        let west = rect(0.0, 0.0, 0.01, 0.02, (220, 100, 60, 128));
        let east = rect(0.01, 0.0, 0.02, 0.02, (20, 160, 200, 255));
        let unavailable = HexCell {
            unavailable_offline: true,
            ..rect(0.02, 0.0, 0.03, 0.01, MISSING_TERRAIN_RGBA)
        };
        let input = coverage_fixture(vec![west, east, unavailable], 100.0);
        let images = render_web_coverage(
            &input,
            &WebRasterLimits::default(),
            &ExportControl::default(),
        )
        .unwrap();
        assert_eq!(images.len(), 1);
        let image = &images[0];
        let raster = png(image);
        for (lon, lat, expected) in [
            (0.005, 0.005, [220, 100, 60, 128]),
            (0.015, 0.005, [20, 160, 200, 255]),
            (0.025, 0.005, rgba_bytes(MISSING_TERRAIN_RGBA)),
            (0.025, 0.015, [0, 0, 0, 0]),
        ] {
            let (x, y) = projected_pixel(image, lon, lat);
            assert_eq!(raster.get_pixel(x, y).0, expected);
        }
        let (shared, row) = projected_pixel(image, 0.01, 0.01);
        for x in shared - 2..=shared + 2 {
            assert!(matches!(raster.get_pixel(x, row).0[3], 128 | 255));
        }
    }

    #[test]
    fn web_map_coverage_matches_projected_pixel_edges() {
        let radius = 150.0;
        let (west, south, east, north) = (16.0123, 76.0067, 16.0441, 76.0249);
        let control_point = rect(16.024, 76.013, 16.028, 76.017, (200, 10, 20, 255));
        let background = rect(west, south, east, north, (100, 100, 100, 128));
        let input = coverage_fixture(vec![background, control_point], radius);
        let images = render_web_coverage(
            &input,
            &WebRasterLimits::default(),
            &ExportControl::default(),
        )
        .unwrap();
        let image = &images[0];
        let raster = png(image);
        let world_size = (2.0 / (radius * 3.0_f64.sqrt() / GRID_LON_M_PER_DEG / 360.0)).ceil();
        let x0 = lon_to_world_x(west, world_size).floor();
        let y0 = lat_to_world_y(north, world_size).floor();
        assert_eq!(
            f64::from(image.width),
            lon_to_world_x(east, world_size).ceil() - x0
        );
        assert_eq!(
            f64::from(image.height),
            lat_to_world_y(south, world_size).ceil() - y0
        );
        assert!((lon_to_world_x(image.corners[0][0], world_size) - x0).abs() < 1e-8);
        assert!(
            (lat_to_world_y(image.corners[2][1], world_size) - y0 - f64::from(image.height)).abs()
                < 1e-8
        );
        let (x, y) = projected_pixel(image, 16.026, 76.015);
        let mut color_count = 0;
        let mut center = (0, 0);
        for (x, y, pixel) in raster.enumerate_pixels() {
            if pixel.0 == [200, 10, 20, 255] {
                center.0 += x;
                center.1 += y;
                color_count += 1;
            }
        }
        assert!(color_count > 0);
        assert!(x.abs_diff(center.0 / color_count) <= 1);
        assert!(y.abs_diff(center.1 / color_count) <= 1);
    }

    #[test]
    fn web_map_coverage_splits_at_antimeridian() {
        let input = coverage_fixture(
            vec![rect(179.99, 0.0, -179.99, 0.01, (19, 62, 101, 128))],
            100.0,
        );
        let images = render_web_coverage(
            &input,
            &WebRasterLimits::default(),
            &ExportControl::default(),
        )
        .unwrap();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].corners[1][0], 180.0);
        assert_eq!(images[1].corners[0][0], -180.0);
        assert_eq!(images[0].corners[0][1], images[1].corners[0][1]);
        assert_eq!(images[0].height, images[1].height);
        assert_eq!(
            png(&images[0])
                .get_pixel(images[0].width - 1, images[0].height / 2)
                .0,
            [19, 62, 101, 128]
        );
        assert_eq!(
            png(&images[1]).get_pixel(0, images[1].height / 2).0,
            [19, 62, 101, 128]
        );
    }

    #[test]
    fn web_map_coverage_enforces_budget_before_allocation() {
        let input = coverage_fixture(
            vec![rect(-122.2, 46.9, -121.9, 47.2, (80, 80, 80, 128))],
            50.0,
        );
        let limits = WebRasterLimits {
            max_pixels: 1000,
            ..Default::default()
        };
        assert!(
            matches!(render_web_coverage(&input, &limits, &ExportControl::default()), Err(WebCoverageError::Limit(message)) if message.contains("×") && message.contains("1000 total pixels"))
        );
        let input = coverage_fixture(
            vec![rect(0.0, 84.99, 0.01, 85.055, (80, 80, 80, 128))],
            50.0,
        );
        assert!(
            matches!(render_web_coverage(&input, &WebRasterLimits::default(), &ExportControl::default()), Err(WebCoverageError::Failed(message)) if message.contains("Web Mercator"))
        );
    }

    #[test]
    fn web_map_coverage_sparse_clusters_keep_full_resolution() {
        let input = coverage_fixture(
            vec![
                rect(0.0, 0.0, 0.012, 0.008, (140, 20, 190, 128)),
                rect(2.0, 0.0, 2.011, 0.008, (20, 160, 100, 255)),
            ],
            100.0,
        );
        let control = ExportControl::default();
        let reference = render_web_coverage(&input, &WebRasterLimits::default(), &control).unwrap();
        assert_eq!(reference.len(), 1);
        let reference_raster = png(&reference[0]);
        let limits = WebRasterLimits {
            max_side: 128,
            max_pixels: 1_000,
            resolution_scale: 1.0,
        };
        let images = render_web_coverage(&input, &limits, &control).unwrap();
        assert!(images.len() > 1 && images.len() <= MAX_SPARSE_IMAGES);
        let decoded_pixels: u64 = images
            .iter()
            .map(|image| u64::from(image.width) * u64::from(image.height))
            .sum();
        assert!(decoded_pixels <= limits.max_pixels);
        assert!(
            images
                .iter()
                .all(|image| image.width <= 128 && image.height <= 128)
        );

        let world_size = (111_320.0_f64 * 360.0 / 100.0).ceil();
        let reference_nw = reference[0].corners[0];
        let mut nontransparent_pixels = 0;
        for image in &images {
            let nw = image.corners[0];
            let x = (lon_to_world_x(nw[0], world_size)
                - lon_to_world_x(reference_nw[0], world_size))
            .round() as u32;
            let y = (lat_to_world_y(nw[1], world_size)
                - lat_to_world_y(reference_nw[1], world_size))
            .round() as u32;
            for (i, j, pixel) in png(image).enumerate_pixels() {
                assert_eq!(pixel, reference_raster.get_pixel(x + i, y + j));
                nontransparent_pixels += usize::from(pixel.0[3] > 0);
            }
        }
        assert_eq!(
            nontransparent_pixels,
            reference_raster
                .pixels()
                .filter(|pixel| pixel.0[3] > 0)
                .count()
        );
    }
}
