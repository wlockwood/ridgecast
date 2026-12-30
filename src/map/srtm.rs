//! Custom SRTM map tile rendering for the Walkers map library.
//!
//! This module provides a tile source (`SrtmTiles`) that generates topographic
//! and elevation visualizations on the fly based on loaded SRTM terrain data.

use crate::engine::landcover::{LandCoverManager, LandCoverTile};
use crate::engine::terrain::TerrainManager;
use egui::{ColorImage, Context};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use walkers::{TileId, TilePiece, Tiles, sources::Attribution};

const TERRAIN_TILE_PIXELS: usize = 256;

struct TerrainRenderData {
    terrain: Arc<TerrainManager>,
    land_cover: Option<Arc<LandCoverManager>>,
    water: Option<Arc<super::water_vector::WaterVectorService>>,
}

/// Side length of the elevation sample grid for a tile at `zoom`; `render_tile` bilinearly expands
/// it to the full 256-pixel tile, since coarse zooms outrun the source terrain resolution.
fn terrain_sample_grid_size(zoom: u8) -> usize {
    match zoom {
        0..=5 => 32,
        6..=7 => 64,
        8..=9 => 128,
        _ => TERRAIN_TILE_PIXELS,
    }
}

/// Slope-to-light gain at the default contrast setting. `tanh(gain * slope)` reaches about 0.54
/// at a 0.2 (11 degree) sun-facing slope and about 0.9 at 0.5 (27 degrees), so ordinary terrain
/// spans most of the grey range without ever clamping.
const SHADE_BASE_GAIN: f64 = 3.0;
/// Contrast percentage that yields [`SHADE_BASE_GAIN`] (the `SrtmRenderOptions` default).
const SHADE_REFERENCE_CONTRAST_PCT: f64 = 20.0;
/// Hillshade never renders brighter than this, so the overlay can't blow out to pure white.
const SHADE_CEILING: f64 = 0.96;

/// Lets a manual test render the same view from full-resolution tiles for comparison.
#[cfg(test)]
static FORCE_FULL_DETAIL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ground metres spanned by one pixel of a 256-pixel Web Mercator tile at `zoom` and `lat_deg`.
fn tile_pixel_metres(zoom: u8, lat_deg: f64) -> f64 {
    const EQUATOR_M: f64 = 40_075_016.685_578_49;
    EQUATOR_M * lat_deg.to_radians().cos().abs().max(1e-6)
        / (TERRAIN_TILE_PIXELS as f64 * (1u64 << zoom.min(40)) as f64)
}

/// Hillshade brightness in `0.0..=1.0` for a slope facing the sun.
///
/// `facing_slope` is rise over run (metres per metre) along the light direction, positive when
/// the ground rises toward the sun side. Using true slope instead of metres per pixel makes the
/// look independent of zoom, and the smooth `tanh` response replaces the old hard clamp that
/// drove steep or zoomed-out terrain to pure black and white. Contrast scales the gain;
/// brightness sets the floor, and the response saturates at [`SHADE_CEILING`].
fn terrain_shade(facing_slope: f64, contrast_pct: f64, brightness_pct: f64) -> f64 {
    let gain = SHADE_BASE_GAIN * contrast_pct / SHADE_REFERENCE_CONTRAST_PCT;
    let lit = 0.5 * ((gain * facing_slope).tanh() + 1.0);
    let floor = (brightness_pct / 100.0).clamp(0.0, SHADE_CEILING);
    floor + (SHADE_CEILING - floor) * lit
}

/// Contour lines are fully dark within this many pixels of their level...
const CONTOUR_SOLID_HALF_WIDTH_PX: f64 = 0.4;
/// ...and fade to nothing by this distance, giving a ~1.5 px anti-aliased line.
const CONTOUR_EDGE_HALF_WIDTH_PX: f64 = 1.0;
/// An interval whose lines are closer together than this is hidden entirely...
const CONTOUR_HIDDEN_SPACING_PX: f64 = 2.0;
/// ...and is drawn at full strength once its lines are this far apart.
const CONTOUR_FULL_SPACING_PX: f64 = 4.0;
/// Slopes below this (metres per pixel) are treated as level ground.
const CONTOUR_MIN_GRADIENT_M_PER_PX: f64 = 1e-6;

/// The enabled, valid contour intervals in metres, resolved once per tile.
fn contour_intervals(options: &SrtmRenderOptions) -> Vec<f64> {
    [
        options.contour_10m.then_some(10.0),
        options.contour_100m.then_some(100.0),
        options.contour_500m.then_some(500.0),
        options.contour_custom,
    ]
    .into_iter()
    .flatten()
    .filter(|interval| interval.is_finite() && *interval > 0.0)
    .collect()
}

fn smoothstep(edge0: f64, edge1: f64, x: f64) -> f64 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// How strongly a pixel is covered by a contour line, in `[0, 1]`.
///
/// The distance to the nearest contour level is converted from metres to
/// screen pixels using the local slope, so lines keep a constant on-screen
/// width: a fixed elevation band would paint gentle valley floors as wide
/// black blobs. Level ground has no line, and an interval whose lines would
/// crowd closer than a few pixels fades out rather than filling steep slopes.
///
/// `dx` and `dy` are the elevation change per pixel along each screen axis.
fn contour_coverage(elevation_m: f64, dx: f64, dy: f64, intervals: &[f64]) -> f64 {
    let gradient_sq = dx * dx + dy * dy;
    if !elevation_m.is_finite()
        || !gradient_sq.is_finite()
        || gradient_sq < CONTOUR_MIN_GRADIENT_M_PER_PX * CONTOUR_MIN_GRADIENT_M_PER_PX
    {
        return 0.0;
    }
    // Compare squared metres first so most pixels are rejected without a
    // square root or division.
    let reach_sq = CONTOUR_EDGE_HALF_WIDTH_PX * CONTOUR_EDGE_HALF_WIDTH_PX * gradient_sq;
    let mut gradient_m_per_px = None;
    let mut coverage = 0.0f64;
    for &interval in intervals {
        // Equivalent to `rem_euclid`, without its comparatively slow `fmod`.
        let remainder = elevation_m - interval * (elevation_m / interval).floor();
        let distance_m = remainder.abs().min((interval - remainder).abs());
        if distance_m * distance_m >= reach_sq {
            continue;
        }
        let gradient_m_per_px = *gradient_m_per_px.get_or_insert_with(|| gradient_sq.sqrt());
        let spacing_px = interval / gradient_m_per_px;
        if spacing_px <= CONTOUR_HIDDEN_SPACING_PX {
            continue;
        }
        let line = 1.0
            - smoothstep(
                CONTOUR_SOLID_HALF_WIDTH_PX,
                CONTOUR_EDGE_HALF_WIDTH_PX,
                distance_m / gradient_m_per_px,
            );
        let density = smoothstep(
            CONTOUR_HIDDEN_SPACING_PX,
            CONTOUR_FULL_SPACING_PX,
            spacing_px,
        );
        coverage = coverage.max(line * density);
    }
    coverage
}

/// Darkens `color` toward black by contour `coverage`, keeping its alpha.
fn apply_contour(color: egui::Color32, coverage: f64) -> egui::Color32 {
    if coverage <= 0.0 {
        return color;
    }
    let keep = (1.0 - coverage).clamp(0.0, 1.0);
    let scale = |channel: u8| (f64::from(channel) * keep).round() as u8;
    egui::Color32::from_rgba_premultiplied(
        scale(color.r()),
        scale(color.g()),
        scale(color.b()),
        color.a(),
    )
}

/// Defines the visual styling for the generated SRTM tiles.
#[derive(Clone, Copy, PartialEq)]
pub enum SrtmDrawMode {
    /// Render slope shading as a transparent grayscale image (hillshade).
    GrayScaledSlope,
    /// Color by absolute elevation, heavily shaded by slope.
    ColoredSlopeAbsolute,
    /// Color by relative elevation (within the render options bounds), shaded by slope.
    ColoredSlopeRelative,
    /// Simple elevation-to-grayscale mapping, where higher is brighter.
    XRay,
    /// Inverted elevation-to-grayscale, where lower is brighter.
    XRayInverted,
    /// Rainbow color mapping based on elevation.
    Rainbow,
}

/// Parameters controlling the visual rendering of SRTM tiles.
#[derive(Clone, PartialEq)]
pub struct SrtmRenderOptions {
    pub draw_mode: SrtmDrawMode,
    /// Lower bound for elevation color mapping.
    pub bottom_elevation_m: f64,
    /// Upper bound for elevation color mapping.
    pub top_elevation_m: f64,
    /// Adjusts shading contrast.
    pub contrast_pct: f64,
    /// Adjusts base shading brightness.
    pub brightness_pct: f64,
    /// Direction of the virtual sun for hillshading (degrees clockwise from North).
    pub light_azimuth_deg: f64,
    pub contour_10m: bool,
    pub contour_100m: bool,
    pub contour_500m: bool,
    pub contour_custom: Option<f64>,
    /// Global opacity of the generated tile.
    pub opacity: f32,
}

impl Default for SrtmRenderOptions {
    fn default() -> Self {
        Self {
            draw_mode: SrtmDrawMode::GrayScaledSlope,
            bottom_elevation_m: -20.0,
            top_elevation_m: 116.0,
            contrast_pct: 20.0,
            brightness_pct: 20.0,
            light_azimuth_deg: 335.0,
            contour_10m: false,
            contour_100m: false,
            contour_500m: false,
            contour_custom: None,
            opacity: 0.5,
        }
    }
}

/// A custom `walkers::Tiles` provider that synthesizes elevation map tiles asynchronously.
///
/// `SrtmTiles` acts as a local tile server for the Walkers map widget. When Walkers requests
/// a tile, it returns a cached image if available, or spawns a background thread to generate
/// the tile data using the `TerrainManager`.
pub struct SrtmTiles {
    terrain_manager: Arc<TerrainManager>,
    land_cover_manager: Option<Arc<LandCoverManager>>,
    land_cover_revision: usize,
    water: Option<Arc<super::water_vector::WaterVectorService>>,
    water_versions: HashMap<TileId, Option<super::water_vector::WaterRenderIdentity>>,
    /// Water service revision last checked against retained offscreen tiles.
    water_revision: u64,
    terrain_revision: u64,
    config_revision: u64,
    options: SrtmRenderOptions,
    tiles: super::opacity_tiles::OpacityTiles,
}

impl SrtmTiles {
    pub fn new(terrain_manager: Arc<TerrainManager>, egui_ctx: Context) -> Self {
        let terrain_revision = terrain_manager.terrain_data_version();
        let config_revision = terrain_manager.configuration_revision();
        Self {
            terrain_manager,
            terrain_revision,
            config_revision,
            land_cover_manager: None,
            land_cover_revision: 0,
            water: None,
            water_versions: HashMap::new(),
            water_revision: 0,
            options: SrtmRenderOptions::default(),
            tiles: super::opacity_tiles::OpacityTiles::new(egui_ctx, 0),
        }
    }

    /// Refine the display water mask from already decoded land-cover tiles.
    /// This does not change propagation settings or trigger downloads.
    pub fn with_land_cover(mut self, manager: Arc<LandCoverManager>) -> Self {
        self.land_cover_revision = manager.data_revision();
        self.land_cover_manager = Some(manager);
        self
    }

    /// Add regional vector shorelines. Acquisition runs on the service's
    /// workers; terrain rendering consumes only validated decoded geometry.
    pub fn with_water(mut self, service: Arc<super::water_vector::WaterVectorService>) -> Self {
        self.water = Some(service);
        self
    }

    /// Recolor retained pixels for opacity alone; other options rebuild content.
    pub fn set_options(&mut self, options: SrtmRenderOptions) {
        if self.options != options {
            let mut old_content_options = self.options.clone();
            old_content_options.opacity = options.opacity;
            if old_content_options == options {
                self.tiles.invalidate_paint();
            } else {
                self.tiles.invalidate_content();
            }
            self.options = options;
        }
    }

    /// Explicitly clear the cached tile images and trigger a repaint.
    pub fn clear_cache(&mut self) {
        self.tiles.invalidate_content();
    }

    /// Refresh source data progressively, retaining painted tiles until their replacements
    /// are ready. Configuration changes still discard incompatible content immediately.
    pub fn set_visible_tiles(&mut self, visible_tiles: HashSet<TileId>) {
        self.set_viewport_tiles(visible_tiles, HashSet::new());
    }

    /// As [`Self::set_visible_tiles`], plus a ring of `prefetch_tiles` just outside the view
    /// that [`Self::prefetch_tile`] may build ahead of need. Water for the ring is loaded
    /// with the visible tiles', so prefetched tiles need no rebuild when it arrives late.
    pub fn set_viewport_tiles(
        &mut self,
        visible_tiles: HashSet<TileId>,
        prefetch_tiles: HashSet<TileId>,
    ) {
        if let Some(service) = &self.water {
            let wanted: HashSet<_> = visible_tiles
                .iter()
                .chain(&prefetch_tiles)
                .copied()
                .map(super::tiles::tile_key)
                .collect();
            service.set_visible_tiles(&wanted);
            // Visible and prefetched tiles are checked every frame. Tiles only retained
            // offscreen are checked when water data changes, so a returning tile never
            // shows shorelines from before the change.
            let revision = service.revision();
            let offscreen: Vec<TileId> = if revision == self.water_revision {
                Vec::new()
            } else {
                self.water_versions
                    .keys()
                    .filter(|tile| !wanted.contains(&super::tiles::tile_key(**tile)))
                    .copied()
                    .collect()
            };
            self.water_revision = revision;
            for tile in visible_tiles
                .iter()
                .chain(&prefetch_tiles)
                .chain(&offscreen)
            {
                if let Some(identity) = service.render_identity(super::tiles::tile_key(*tile))
                    && self.water_versions.get(tile) != Some(&identity)
                {
                    self.water_versions.insert(*tile, identity);
                    self.tiles.invalidate_tile_content(*tile);
                }
            }
            self.water_versions.retain(|tile, _| {
                wanted.contains(&super::tiles::tile_key(*tile))
                    || self.tiles.has_content(tile)
                    || self.tiles.get_tile(tile).is_some()
            });
        }
        let revision = self
            .land_cover_manager
            .as_ref()
            .map_or(0, |m| m.data_revision());
        let terrain_revision = self.terrain_manager.terrain_data_version();
        let config_revision = self.terrain_manager.configuration_revision();
        if self.config_revision != config_revision {
            self.clear_cache();
        } else if self.land_cover_revision != revision || self.terrain_revision != terrain_revision
        {
            self.tiles.refresh_content();
        }
        self.land_cover_revision = revision;
        self.terrain_revision = terrain_revision;
        self.config_revision = config_revision;
        self.tiles.set_visible(visible_tiles);
        self.tiles.set_prefetch(prefetch_tiles);
    }

    pub fn get_tile(&self, id: &TileId) -> Option<&walkers::Tile> {
        self.tiles.get_tile(id)
    }

    /// Fade-in progress of `id` (1 once settled); see `OpacityTiles::fade`.
    pub fn fade(&self, id: &TileId) -> f32 {
        self.tiles.fade(id)
    }

    /// Builds a ring tile declared in [`Self::set_viewport_tiles`] if workers are spare.
    pub fn prefetch_tile(&mut self, tile_id: TileId) {
        if self.tiles.wants_prefetch(&tile_id) {
            self.request_tile(tile_id, true);
        }
    }

    pub fn previous_zoom(&self) -> Option<u8> {
        self.tiles.previous_zoom()
    }

    pub(crate) fn painted_rgba(&self, id: TileId) -> Option<Arc<[u8]>> {
        self.tiles.painted_rgba(id)
    }

    /// Converts a Walkers Tile ID (Web Mercator x,y,zoom) into geographic coordinates (Longitude, Latitude).
    ///
    /// This uses the standard Web Mercator projection formulas to establish the bounding box
    /// constraints for a given tile. `x` and `y` represent the tile's coordinates in the grid
    /// at the given `zoom` level.
    fn tile_to_lonlat(x: u32, y: u32, zoom: u8) -> (f64, f64) {
        let n = 2.0_f64.powi(zoom as i32);
        let lon_deg = x as f64 / n * 360.0 - 180.0;
        let lat_rad = (std::f64::consts::PI * (1.0 - 2.0 * y as f64 / n))
            .sinh()
            .atan();
        let lat_deg = lat_rad.to_degrees();
        (lon_deg, lat_deg)
    }

    /// Computes a continuous, anti-aliased water coverage mask for this tile.
    ///
    /// Samples decoded land cover at pixel centres, falling back to fractional
    /// polygon coverage where land cover is absent. Returns `None` if `version` no longer
    /// equals `expected_version` (the tile was cancelled).
    pub(super) fn compute_water_mask(
        bounds: crate::engine::terrain::RasterBounds,
        dimensions: (usize, usize),
        water_polygons: &[f32],
        land_cover_tiles: &[Arc<LandCoverTile>],
        version: &AtomicUsize,
        expected_version: usize,
    ) -> Option<Vec<f32>> {
        let (width, height) = dimensions;
        let mut raw_water = vec![0.0f32; width * height];
        for py in 0..height {
            if py % 32 == 0 && version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            let lat = super::mercator_latitude(bounds, (py as f64 + 0.5) / height as f64);
            let row_offset = py * width;
            for px in 0..width {
                let lon =
                    bounds.west + (bounds.east - bounds.west) * (px as f64 + 0.5) / width as f64;
                let coverage = land_cover_tiles
                    .iter()
                    .filter(|tile| tile.contains(lat, lon))
                    .find_map(|tile| tile.water_coverage(lat, lon));
                raw_water[row_offset + px] = match coverage {
                    Some(c) => c as f32,
                    None => water_polygons[row_offset + px],
                };
            }
        }

        Some(raw_water)
    }

    /// Generates a single 256x256 pixel image for a given tile based on SRTM data.
    ///
    /// This function computes the exact geographic bounding box for the tile,
    /// samples elevation on a zoom-dependent grid, and applies shading/coloring logic.
    /// Runs on a worker thread and returns `None` if the tile was cancelled (`version` no longer
    /// equals `expected_version`). Colors are unmultiplied RGB with land coverage in alpha;
    /// user opacity is applied later by the tile cache.
    fn render_tile(
        tile_id: TileId,
        options: SrtmRenderOptions,
        data: TerrainRenderData,
        version: Arc<AtomicUsize>,
        expected_version: usize,
    ) -> Option<ColorImage> {
        // Step 1: Calculate the geographic bounding box constraints for this specific tile.
        // This maps the 256x256 pixel grid to real-world latitude and longitude bounds.
        let (lon_min, lat_max) = Self::tile_to_lonlat(tile_id.x, tile_id.y, tile_id.zoom);
        let (lon_max, lat_min) = Self::tile_to_lonlat(tile_id.x + 1, tile_id.y + 1, tile_id.zoom);

        let width = TERRAIN_TILE_PIXELS;
        let height = TERRAIN_TILE_PIXELS;
        let mut pixels = vec![egui::Color32::TRANSPARENT; width * height];

        let bounds = crate::engine::terrain::RasterBounds {
            west: lon_min,
            east: lon_max,
            south: lat_min,
            north: lat_max,
        };
        let vector_water = data.water.as_ref().and_then(|service| {
            service.rasterize(
                super::tiles::tile_key(tile_id),
                width,
                height,
                &version,
                expected_version,
            )
        });
        let water_mask = if let Some(vector_water) = vector_water {
            // A successfully decoded empty tile is authoritative land too.
            // Raster land cover must not erase vector islands or shore detail.
            vector_water
        } else {
            let water = super::water::WaterMask::global().rasterize(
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

            Self::compute_water_mask(
                bounds,
                (width, height),
                &water,
                &land_cover_tiles,
                &version,
                expected_version,
            )?
        };

        let sample_size = terrain_sample_grid_size(tile_id.zoom);
        let mut samples = vec![0.0f64; sample_size * sample_size];
        // Pixels this coarse can't show 10 m detail, so the sampler may read ~100 m overviews
        // instead of decoding full-resolution tiles (tens of GiB across a regional view).
        let pixel_metres = tile_pixel_metres(tile_id.zoom, (lat_min + lat_max) / 2.0);
        #[cfg(test)]
        let pixel_metres = if FORCE_FULL_DETAIL.load(Ordering::Relaxed) {
            0.0
        } else {
            pixel_metres
        };
        let sampler = data.terrain.cached_sampler_for_pixels(pixel_metres);

        // Step 2: Sample a zoom-appropriate grid. At state and continental
        // scales, one screen pixel covers far more ground than the source
        // terrain resolution, so a full 256x256 terrain lookup is wasted work.
        for sy in 0..sample_size {
            if sy % 8 == 0 && version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            #[cfg(test)]
            crate::map::opacity_test_support::sampled("srtm", tile_id, sample_size);
            let y_fraction = sy as f64 / (sample_size - 1) as f64;
            let lat = super::mercator_latitude(bounds, y_fraction);
            for sx in 0..sample_size {
                let x_fraction = sx as f64 / (sample_size - 1) as f64;
                let lon = lon_min + (lon_max - lon_min) * x_fraction;
                // Cache-only: the overlay renders from terrain already loaded
                // by the prefetcher/calculations, and must never itself queue
                // downloads for the visible area (a zoomed-out view would
                // otherwise request thousands of tiles). The terrain-data
                // version watcher re-renders these tiles as new data arrives.
                samples[sy * sample_size + sx] = sampler.elevation(lat, lon);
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

        // Web Mercator pixels are square on the ground but shrink toward the poles, so the
        // metres-per-pixel scale that turns elevation steps into true slope varies by row.
        let row_pixel_m: Vec<f64> = (0..height)
            .map(|py| {
                let lat = super::mercator_latitude(bounds, py as f64 / (height - 1) as f64);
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

                // The dot product of the slope vector and the light vector gives the light
                // intensity; dividing by the pixel's ground size makes it a true slope.
                let facing_slope = -(dx * light_dx + dy * light_dy) / row_pixel_m[py];
                let shade =
                    terrain_shade(facing_slope, options.contrast_pct, options.brightness_pct);

                // Normalize the elevation within the user-defined limits.
                let norm_e = ((e - options.bottom_elevation_m) / range.max(1.0)).clamp(0.0, 1.0);

                // Image Blending Math (Multiply vs Overlay):
                // We store unmultiplied RGB in content and land_coverage in alpha.
                // Later, recolor applies the final user opacity and premultiplication.
                let color = match options.draw_mode {
                    SrtmDrawMode::GrayScaledSlope => {
                        let c = (shade * 255.0) as u8;
                        egui::Color32::from_rgba_premultiplied(c, c, c, land_coverage)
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

                        egui::Color32::from_rgba_premultiplied(
                            r as u8,
                            g as u8,
                            b as u8,
                            land_coverage,
                        )
                    }
                    SrtmDrawMode::XRay => {
                        let c = (norm_e * 255.0) as u8;
                        egui::Color32::from_rgba_premultiplied(c, c, c, land_coverage)
                    }
                    SrtmDrawMode::XRayInverted => {
                        let c = ((1.0 - norm_e) * 255.0) as u8;
                        egui::Color32::from_rgba_premultiplied(c, c, c, land_coverage)
                    }
                    SrtmDrawMode::Rainbow => {
                        let hue = norm_e;
                        let rgba = egui::ecolor::Hsva::new(hue as f32, 0.9, 0.9, 1.0)
                            .to_rgba_unmultiplied();
                        egui::Color32::from_rgba_premultiplied(
                            (rgba[0] * 255.) as u8,
                            (rgba[1] * 255.) as u8,
                            (rgba[2] * 255.) as u8,
                            land_coverage,
                        )
                    }
                };

                pixels[idx] = if contour_intervals.is_empty() {
                    color
                } else {
                    apply_contour(color, contour_coverage(e, dx, dy, &contour_intervals))
                };
            }
        }

        Some(ColorImage::new([width, height], pixels))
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
}

impl super::raster_overlay::RasterLayer for SrtmTiles {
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

impl Tiles for SrtmTiles {
    /// Walkers tile mapping logic integration.
    ///
    /// The map widget calls this function on every frame for every tile that is visible in the viewport.
    /// 1. We process any newly generated tiles received from background threads.
    /// 2. If the requested tile is in our cache, we return a `TilePiece` allowing Walkers to render it immediately.
    /// 3. If it's not cached and not currently being generated, we spawn a Rayon task to generate it asynchronously.
    ///    This non-blocking approach ensures the UI remains responsive while heavy terrain sampling occurs.
    fn at(&mut self, tile_id: TileId) -> Option<TilePiece> {
        self.request_tile(tile_id, false)
    }

    fn attribution(&self) -> Attribution {
        if self.water.is_some() {
            return Attribution {
                text: "3DEP / GLO-30 / SRTM · © OpenMapTiles · © OpenStreetMap contributors",
                url: "https://openfreemap.org/",
                logo_light: None,
                logo_dark: None,
            };
        }
        Attribution {
            text: "3DEP / GLO-30 / SRTM",
            url: "https://elevation.nationalmap.gov/",
            logo_light: None,
            logo_dark: None,
        }
    }

    fn tile_size(&self) -> u32 {
        256
    }
}

impl SrtmTiles {
    /// Shared by [`Tiles::at`] (`prefetch == false`, returns the tile) and
    /// [`Self::prefetch_tile`] (builds it ahead of need and returns `None`).
    fn request_tile(&mut self, tile_id: TileId, prefetch: bool) -> Option<TilePiece> {
        // `x != x` only for NaN fields: skip rendering with NaN options, as the previous
        // completed-options comparison did.
        if !self.options.eq(&self.options) {
            return None;
        }
        // The odd revision denotes an in-progress source configuration update.
        if !self
            .terrain_manager
            .configuration_revision()
            .is_multiple_of(2)
        {
            return None;
        }
        let data = TerrainRenderData {
            terrain: self.terrain_manager.clone(),
            land_cover: self.land_cover_manager.clone(),
            water: self.water.clone(),
        };
        let mut options = self.options.clone();
        // Opacity is applied by the cache, so tiles render at full opacity and opacity changes
        // recolor retained pixels instead of re-rendering (see `set_options`).
        let alpha = (options.opacity * 255.0) as u8;
        options.opacity = 1.0;
        let build = move |version: Arc<AtomicUsize>, expected: usize| {
            Self::render_tile(tile_id, options, data, version, expected)
        };
        if prefetch {
            self.tiles.prefetch(tile_id, alpha, build);
            None
        } else {
            self.tiles.at(tile_id, alpha, build)
        }
    }
}

#[cfg(test)]
mod tests {
    mod vector_water_tests {
        include!("srtm/vector_water_tests.rs");
    }

    use super::{SrtmTiles, terrain_sample_grid_size, terrain_shade, tile_pixel_metres};
    use std::collections::HashSet;

    #[test]
    fn terrain_shade_never_reaches_pure_black_or_white() {
        for slope in [-1000.0, -5.0, -0.5, 0.0, 0.5, 5.0, 1000.0] {
            for (contrast, brightness) in [(20.0, 20.0), (100.0, 20.0), (200.0, 20.0)] {
                let byte = (terrain_shade(slope, contrast, brightness) * 255.0) as u8;
                assert!(
                    (1..255).contains(&byte),
                    "slope {slope} contrast {contrast} gave {byte}"
                );
            }
        }
    }

    #[test]
    fn terrain_shade_is_monotonic_and_flat_ground_is_mid_grey() {
        let mut previous = -1.0;
        for step in -40..=40 {
            let shade = terrain_shade(step as f64 * 0.05, 20.0, 20.0);
            assert!(shade > previous);
            previous = shade;
        }
        let flat = terrain_shade(0.0, 20.0, 20.0);
        assert!((0.5..0.7).contains(&flat), "flat shade {flat}");
    }

    #[test]
    fn terrain_shade_contrast_and_brightness_do_what_they_say() {
        let slope = 0.3;
        let low = terrain_shade(slope, 20.0, 20.0);
        let high = terrain_shade(slope, 60.0, 20.0);
        assert!(high > low, "contrast should exaggerate a lit slope");
        assert!(terrain_shade(-slope, 60.0, 20.0) < terrain_shade(-slope, 20.0, 20.0));
        assert!(terrain_shade(slope, 20.0, 40.0) > low);
        // Zero contrast flattens everything to one grey.
        assert_eq!(
            terrain_shade(0.7, 0.0, 20.0),
            terrain_shade(-0.7, 0.0, 20.0)
        );
    }

    #[test]
    fn tile_pixel_metres_halves_per_zoom_and_shrinks_with_latitude() {
        let z10 = tile_pixel_metres(10, 0.0);
        assert!((z10 - 152.874).abs() < 0.01, "{z10}");
        assert!((tile_pixel_metres(11, 0.0) * 2.0 - z10).abs() < 1e-9);
        let at_47 = tile_pixel_metres(10, 47.0);
        assert!((at_47 / z10 - 47f64.to_radians().cos()).abs() < 1e-9);
    }
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use walkers::TileId;

    fn render_constant_terrain(
        lat: f64,
        lon: f64,
        elevation: f32,
        options: super::SrtmRenderOptions,
    ) -> egui::ColorImage {
        render_constant_terrain_with_class(lat, lon, elevation, options, None)
    }

    fn render_constant_terrain_with_class(
        lat: f64,
        lon: f64,
        elevation: f32,
        options: super::SrtmRenderOptions,
        class: Option<u8>,
    ) -> egui::ColorImage {
        render_terrain_with_class(lat, lon, [elevation; 4], options, class)
    }

    fn render_terrain_with_class(
        lat: f64,
        lon: f64,
        elevations: [f32; 4],
        options: super::SrtmRenderOptions,
        class: Option<u8>,
    ) -> egui::ColorImage {
        let fixture = TerrainFixture::new(lat, lon, (2, 2), &elevations, class);
        fixture.render(fixture.tile_id(12), options)
    }

    /// A cached one-degree terrain tile (and optional land cover) that
    /// `render_tile` can sample without touching the network.
    struct TerrainFixture {
        _cache: tempfile::TempDir,
        lat: f64,
        lon: f64,
        terrain: Arc<crate::engine::terrain::TerrainManager>,
        land_cover: Option<Arc<crate::engine::landcover::LandCoverManager>>,
    }

    impl TerrainFixture {
        fn new(
            lat: f64,
            lon: f64,
            (width, height): (u32, u32),
            elevations: &[f32],
            class: Option<u8>,
        ) -> Self {
            use crate::engine::terrain::{TerrainManager, TerrainManagerConfig};
            use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
            let cache = tempfile::tempdir().unwrap();
            let directory = cache.path().join("glo30");
            std::fs::create_dir_all(&directory).unwrap();
            let mut encoder = TiffEncoder::new(
                std::fs::File::create(directory.join(format!(
                    "Copernicus_DSM_COG_10_{}{:02}_00_{}{:03}_00_DEM.tif",
                    if lat >= 0.0 { 'N' } else { 'S' },
                    (lat.floor() as i32).abs(),
                    if lon >= 0.0 { 'E' } else { 'W' },
                    (lon.floor() as i32).abs()
                )))
                .unwrap(),
            )
            .unwrap();
            encoder
                .new_image::<Gray32Float>(width, height)
                .unwrap()
                .write_data(elevations)
                .unwrap();
            let terrain = Arc::new(TerrainManager::with_config_prepared(
                Some(cache.path().to_path_buf()),
                TerrainManagerConfig {
                    enable_3dep: false,
                    enable_3dep_s3_mirror: false,
                    enable_glo30: true,
                    enable_legacy_skadi_fallback: false,
                    ..Default::default()
                },
            ));
            let sampled = terrain.get_elevation_sample_blocking(lat, lon).elevation_m;
            assert!(sampled.is_finite());
            if elevations
                .iter()
                .all(|elevation| *elevation == elevations[0])
            {
                assert_eq!(sampled, f64::from(elevations[0]));
            }
            let land_cover = class.map(|class| {
                let directory = cache.path().join("landcover");
                std::fs::create_dir_all(&directory).unwrap();
                let mut encoder = TiffEncoder::new(
                    std::fs::File::create(directory.join(format!(
                        "nlcd_{}{:02}_{}{:03}.tif",
                        if lat >= 0.0 { 'n' } else { 's' },
                        (lat.floor() as i32).abs(),
                        if lon >= 0.0 { 'e' } else { 'w' },
                        (lon.floor() as i32).abs()
                    )))
                    .unwrap(),
                )
                .unwrap();
                encoder
                    .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
                    .unwrap()
                    .write_data(&[class; 4])
                    .unwrap();
                let manager = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
                    directory,
                )));
                manager.load_cached_tile_for_point(lat, lon);
                assert!(manager.data_revision() > 0);
                manager
            });
            Self {
                _cache: cache,
                lat,
                lon,
                terrain,
                land_cover,
            }
        }

        fn tile_id(&self, zoom: u8) -> TileId {
            let n = 2.0_f64.powi(zoom as i32);
            TileId {
                x: ((self.lon + 180.0) / 360.0 * n).floor() as u32,
                y: ((1.0 - self.lat.to_radians().tan().asinh() / std::f64::consts::PI) / 2.0 * n)
                    .floor() as u32,
                zoom,
            }
        }

        fn render(&self, tile_id: TileId, options: super::SrtmRenderOptions) -> egui::ColorImage {
            SrtmTiles::render_tile(
                tile_id,
                options,
                super::TerrainRenderData {
                    terrain: self.terrain.clone(),
                    land_cover: self.land_cover.clone(),
                    water: None,
                },
                Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                0,
            )
            .unwrap()
        }
    }

    /// Rolling hills (~200 m relief) with flattened lows, so contours cross
    /// both steep slopes and broad, nearly level valley floors.
    fn hilly_fixture(lat: f64, lon: f64) -> TerrainFixture {
        const SIZE: u32 = 512;
        let elevations: Vec<f32> = (0..SIZE * SIZE)
            .map(|i| {
                let x = (i % SIZE) as f32 / SIZE as f32 * std::f32::consts::TAU;
                let y = (i / SIZE) as f32 / SIZE as f32 * std::f32::consts::TAU;
                let hills = (x * 37.0).sin() * (y * 29.0).cos() + 0.5 * (x * 83.0 + y * 61.0).sin();
                120.0 + 100.0 * hills.max(-0.4)
            })
            .collect();
        TerrainFixture::new(lat, lon, (SIZE, SIZE), &elevations, None)
    }

    /// Release-mode timing for the per-pixel contour pass. Run with
    /// `cargo test --release -- --ignored --nocapture contour_render_timing`.
    #[test]
    #[ignore = "timing benchmark; run manually in release mode"]
    fn contour_render_timing() {
        let fixture = hilly_fixture(47.37, -122.03);
        let base = fixture.tile_id(15);
        let tiles: Vec<TileId> = (0..16)
            .map(|i| TileId {
                x: base.x + i % 4,
                y: base.y + i / 4,
                zoom: 15,
            })
            .collect();
        let without_contours = super::SrtmRenderOptions {
            opacity: 1.0,
            contour_custom: None,
            ..Default::default()
        };
        let with_contours = super::SrtmRenderOptions {
            contour_10m: true,
            contour_100m: true,
            contour_500m: true,
            contour_custom: Some(50.0),
            ..without_contours.clone()
        };
        let ms_per_tile = |options: &super::SrtmRenderOptions| {
            let mut best = std::time::Duration::MAX;
            for _ in 0..20 {
                let start = std::time::Instant::now();
                for tile in &tiles {
                    std::hint::black_box(fixture.render(*tile, options.clone()));
                }
                best = best.min(start.elapsed());
            }
            best.as_secs_f64() * 1000.0 / tiles.len() as f64
        };
        ms_per_tile(&without_contours);
        let off = ms_per_tile(&without_contours);
        let on = ms_per_tile(&with_contours);
        println!(
            "contour_render_timing: off {off:.3} ms/tile, on {on:.3} ms/tile, contours {:.3} ms/tile",
            on - off
        );

        // Whole-tile timings are dominated by terrain and water sampling, so
        // also time the contour step alone against the fixed elevation band
        // it replaced, over one tile of rolling terrain.
        const N: usize = super::TERRAIN_TILE_PIXELS;
        let grid: Vec<f64> = (0..N * N)
            .map(|i| {
                let (x, y) = ((i % N) as f64, (i / N) as f64);
                120.0 + 0.3 * x + 0.2 * y + 15.0 * (x / 23.0).sin() * (y / 31.0).cos()
            })
            .collect();
        let intervals = super::contour_intervals(&with_contours);
        let pass_ms = |pixel: &dyn Fn(usize, usize) -> f64| {
            let mut best = std::time::Duration::MAX;
            for _ in 0..200 {
                let start = std::time::Instant::now();
                let mut sum = 0.0;
                for y in 1..N - 1 {
                    for x in 1..N - 1 {
                        sum += pixel(x, y);
                    }
                }
                std::hint::black_box(sum);
                best = best.min(start.elapsed());
            }
            best.as_secs_f64() * 1000.0
        };
        let at = |x: usize, y: usize| grid[y * N + x];
        let current = pass_ms(&|x, y| {
            let dx = (at(x + 1, y) - at(x - 1, y)) / 2.0;
            let dy = (at(x, y + 1) - at(x, y - 1)) / 2.0;
            super::contour_coverage(at(x, y), dx, dy, &intervals)
        });
        let band = pass_ms(&|x, y| {
            let e = at(x, y);
            let neighbours = [at(x - 1, y), at(x + 1, y), at(x, y - 1), at(x, y + 1)];
            let min_e = neighbours.iter().fold(e, |a, b| a.min(*b));
            let max_e = neighbours.iter().fold(e, |a, b| a.max(*b));
            let hit = [(10.0, 0.5), (100.0, 0.5), (500.0, 0.5), (50.0, 2.0)]
                .iter()
                .any(|(interval, thickness)| min_e < max_e && e.rem_euclid(*interval) < *thickness);
            f64::from(u8::from(hit))
        });
        println!(
            "contour_render_timing: contour step alone {current:.3} ms/tile (fixed band {band:.3} ms/tile)"
        );
    }

    /// Renders the middle row of an east-west sloping plane with and without
    /// one contour interval, returning `(plain, contoured)`.
    fn sloped_row_with_contour(
        rise_m: f32,
        zoom: u8,
        interval: f64,
        custom: bool,
    ) -> (Vec<egui::Color32>, Vec<egui::Color32>) {
        let fixture =
            TerrainFixture::new(36.24, -116.5, (2, 2), &[0.0, rise_m, 0.0, rise_m], Some(31));
        let tile = fixture.tile_id(zoom);
        let options = |interval: Option<f64>| super::SrtmRenderOptions {
            draw_mode: super::SrtmDrawMode::XRay,
            bottom_elevation_m: -10_000.0,
            top_elevation_m: 10_000.0,
            contour_10m: !custom && interval == Some(10.0),
            contour_100m: !custom && interval == Some(100.0),
            contour_custom: if custom { interval } else { None },
            opacity: 1.0,
            ..Default::default()
        };
        let row = |image: egui::ColorImage| image.pixels[128 * 256 + 1..128 * 256 + 255].to_vec();
        (
            row(fixture.render(tile, options(None))),
            row(fixture.render(tile, options(Some(interval)))),
        )
    }

    #[test]
    fn unchecked_contours_leave_default_terrain_shading_unchanged() {
        let fixture = hilly_fixture(36.24, -116.5);
        let options = super::SrtmRenderOptions {
            draw_mode: super::SrtmDrawMode::XRay,
            bottom_elevation_m: -10_000.0,
            top_elevation_m: 10_000.0,
            opacity: 1.0,
            ..Default::default()
        };
        let mut explicitly_disabled = options.clone();
        explicitly_disabled.contour_custom = None;
        let plain = fixture.render(fixture.tile_id(12), explicitly_disabled.clone());
        let mut enabled = explicitly_disabled;
        enabled.contour_100m = true;
        assert!(
            fixture.render(fixture.tile_id(12), enabled).pixels != plain.pixels,
            "the fixture must cross visible contour levels"
        );
        assert!(
            fixture.render(fixture.tile_id(12), options).pixels == plain.pixels,
            "unchecked contour controls must not leave a hidden interval enabled"
        );
    }

    #[test]
    fn steep_terrain_fades_crowded_contours_and_keeps_sparse_ones() {
        for custom in [false, true] {
            // The tile's 255 horizontal steps span 360/4096 degrees. A
            // two-column, area-registered 1-degree TIFF doubles that fraction,
            // so 8704 m between source pixels gives exactly 6 m/map pixel.
            let (plain, dense) = sloped_row_with_contour(8704.0, 12, 10.0, custom);
            assert!(plain.iter().all(|pixel| pixel.a() == 255));
            assert_eq!(
                dense, plain,
                "10 m lines only 1.7 px apart must fade out instead of painting the slope black"
            );

            let (plain, sparse) = sloped_row_with_contour(8704.0, 12, 100.0, custom);
            let solid = sparse.iter().filter(|pixel| pixel.r() == 0).count();
            let touched = sparse.iter().zip(&plain).filter(|(a, b)| a != b).count();
            assert!(solid > 0, "100 m lines 17 px apart must still be drawn");
            assert!(
                touched < sparse.len() / 4,
                "steep terrain must keep its shading between lines; darkened {touched}/{}",
                sparse.len()
            );
        }
    }

    #[test]
    fn gentle_slopes_draw_thin_contour_lines_not_blobs() {
        for custom in [false, true] {
            // 696 m across the plane is ~0.06 m per zoom-15 pixel: a valley
            // floor. A fixed 0.5 m elevation band painted ~8 px wide lines here.
            let interval = if custom { 2.0 } else { 10.0 };
            let (plain, contoured) = sloped_row_with_contour(696.0, 15, interval, custom);
            let mut runs = Vec::new();
            let mut run = 0;
            for (a, b) in contoured.iter().zip(&plain) {
                if a != b {
                    run += 1;
                } else if run > 0 {
                    runs.push(run);
                    run = 0;
                }
            }
            if run > 0 {
                runs.push(run);
            }
            assert!(
                !runs.is_empty(),
                "contour levels crossing the tile must be drawn"
            );
            assert!(
                runs.iter().all(|run| *run <= 2),
                "contour lines must stay ~1.5 px wide on gentle slopes; runs {runs:?}"
            );
        }
    }

    #[test]
    fn flat_surfaces_are_not_painted_as_solid_contours() {
        let image = render_constant_terrain(
            43.95,
            -78.8,
            75.0,
            super::SrtmRenderOptions {
                contour_custom: Some(25.0),
                ..Default::default()
            },
        );
        assert!(
            image
                .pixels
                .iter()
                .all(|pixel| pixel.a() > 0 && pixel.r() > 0),
            "a flat surface matching a contour level must keep its shading"
        );
    }

    #[test]
    fn water_is_transparent_in_every_terrain_style_while_negative_land_remains_visible() {
        for draw_mode in [
            super::SrtmDrawMode::GrayScaledSlope,
            super::SrtmDrawMode::ColoredSlopeAbsolute,
            super::SrtmDrawMode::ColoredSlopeRelative,
            super::SrtmDrawMode::XRay,
            super::SrtmDrawMode::XRayInverted,
            super::SrtmDrawMode::Rainbow,
        ] {
            let options = super::SrtmRenderOptions {
                draw_mode,
                opacity: 1.0,
                ..Default::default()
            };
            let lake = render_constant_terrain(43.8, -78.7, 75.0, options.clone());
            assert!(
                lake.pixels.iter().all(|pixel| pixel.a() == 0),
                "water must show the basemap through all terrain styles"
            );
            let low_land = render_constant_terrain(36.24, -116.82, -86.0, options);
            assert!(
                low_land.pixels.iter().all(|pixel| pixel.a() == 255),
                "land below sea level must remain visible"
            );
        }
    }

    #[test]
    fn cached_land_cover_refines_the_global_water_mask_without_downloads() {
        let options = super::SrtmRenderOptions {
            opacity: 1.0,
            ..Default::default()
        };
        // A water patch too small for the global cartographic polygons.
        let water =
            render_constant_terrain_with_class(43.95, -78.8, 75.0, options.clone(), Some(11));
        assert!(water.pixels.iter().all(|pixel| pixel.a() == 0));
        // Known land takes precedence at a generalized water boundary.
        let land = render_constant_terrain_with_class(43.8, -78.7, 75.0, options.clone(), Some(31));
        assert!(land.pixels.iter().all(|pixel| pixel.a() == 255));
        // Missing classifications must not erase the global water classification.
        let unknown = render_constant_terrain_with_class(43.8, -78.7, 75.0, options, Some(0));
        assert!(unknown.pixels.iter().all(|pixel| pixel.a() == 0));
    }

    #[test]
    fn broad_terrain_views_use_bounded_sample_grids() {
        assert_eq!(terrain_sample_grid_size(4), 32);
        assert_eq!(terrain_sample_grid_size(6), 64);
        assert_eq!(terrain_sample_grid_size(8), 128);
        assert_eq!(terrain_sample_grid_size(10), 256);
    }

    #[test]
    fn queued_tiles_from_before_a_data_refresh_are_discarded() {
        let cache = tempfile::tempdir().unwrap();
        let terrain = Arc::new(
            crate::engine::terrain::TerrainManager::with_config_prepared(
                Some(cache.path().to_path_buf()),
                Default::default(),
            ),
        );
        let mut tiles = SrtmTiles::new(terrain, egui::Context::default());
        let tile_id = TileId {
            x: 1,
            y: 2,
            zoom: 4,
        };
        tiles.tiles.queue_test_image(
            tile_id,
            egui::ColorImage::filled([256, 256], egui::Color32::BLACK),
        );
        tiles.clear_cache();
        assert!(
            !tiles.tiles.poll_test_tile(tile_id),
            "a tile shaded before a water-data refresh must not repopulate the cache"
        );
    }

    #[test]
    fn changed_terrain_options_cancels_stale_generation_on_a_bounded_pool() {
        let cache = std::env::temp_dir().join(format!(
            "ridgecast_srtm_options_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time must follow Unix epoch")
                .as_nanos()
        ));
        let terrain = Arc::new(
            crate::engine::terrain::TerrainManager::with_config_prepared(
                Some(cache.clone()),
                Default::default(),
            ),
        );
        let mut tiles = SrtmTiles::new(terrain, egui::Context::default());
        assert_eq!(
            tiles
                .tiles
                .pool
                .as_ref()
                .expect("terrain overlay pool should initialize")
                .current_num_threads(),
            tiles.tiles.worker_count
        );

        let first = HashSet::from([TileId {
            x: 1,
            y: 2,
            zoom: 4,
        }]);
        tiles.set_visible_tiles(first.clone());
        let first_version = tiles.tiles.generation_version.load(Ordering::Relaxed);
        tiles.set_visible_tiles(first);
        assert_eq!(
            tiles.tiles.generation_version.load(Ordering::Relaxed),
            first_version
        );

        let new_options = crate::map::srtm::SrtmRenderOptions {
            opacity: 0.8,
            ..crate::map::srtm::SrtmRenderOptions::default()
        };
        tiles.set_options(new_options);

        assert!(
            tiles.tiles.generation_version.load(Ordering::Relaxed) > first_version,
            "changed rendering options must invalidate queued terrain rendering"
        );

        drop(tiles);
        let _ = std::fs::remove_dir_all(cache);
    }
}

#[cfg(test)]
#[path = "srtm/opacity_oracle.rs"]
mod opacity_oracle;

#[cfg(test)]
#[path = "srtm/opacity_tests.rs"]
mod opacity_tests;
