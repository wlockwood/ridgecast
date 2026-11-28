//! Walkers map state and offline-aware tile sources.
//!
//! Basemap selection and tile fetching live in [`crate::basemap`]; this is the
//! half that needs the map widget.

use directories::ProjectDirs;
use lru::LruCache;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use walkers::{
    HttpOptions, HttpTiles, MapMemory, Tile, TileId, TilePiece, Tiles,
    sources::{Attribution, TileSource},
};

pub use crate::basemap::{BaseMap, fetch_tile_image};
pub use crate::display::OverlayBlendMode;

struct OpenTopoMap;

impl TileSource for OpenTopoMap {
    fn tile_url(&self, tile_id: TileId) -> String {
        BaseMap::Topographic.tile_url(tile_id.zoom as i32, tile_id.x as i64, tile_id.y as i64)
    }

    fn attribution(&self) -> Attribution {
        Attribution {
            text: "© OpenStreetMap contributors, SRTM | © OpenTopoMap (CC-BY-SA)",
            url: "https://opentopomap.org/about",
            logo_light: None,
            logo_dark: None,
        }
    }

    fn max_zoom(&self) -> u8 {
        BaseMap::Topographic.max_zoom()
    }
}

struct EsriWorldImagery;

impl TileSource for EsriWorldImagery {
    fn tile_url(&self, tile_id: TileId) -> String {
        BaseMap::Satellite.tile_url(tile_id.zoom as i32, tile_id.x as i64, tile_id.y as i64)
    }

    fn attribution(&self) -> Attribution {
        Attribution {
            text: "Powered by Esri | Esri, Maxar, Earthstar Geographics, and the GIS User Community",
            url: "https://www.arcgis.com/home/item.html?id=10df2279f9684e4a9f6a7f08febac2a9",
            logo_light: None,
            logo_dark: None,
        }
    }

    fn max_zoom(&self) -> u8 {
        BaseMap::Satellite.max_zoom()
    }
}

use std::sync::{Arc, Mutex};

/// Basemap tiles retained for drawing while downloads are blocked. Matches the
/// cache size Walkers keeps internally, so enabling "Work offline" does not
/// visibly shrink the area that still renders.
const OFFLINE_TILE_CACHE_SIZE: usize = 256;

/// The `uv` of a whole tile, as opposed to a magnified piece of a lower-zoom one.
pub fn whole_tile_uv() -> egui::Rect {
    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0))
}

/// Wraps a Walkers tile provider so that "Work offline" also stops basemap
/// network traffic, not just dataset downloads.
///
/// `HttpTiles::at` schedules a download whenever the requested tile misses its
/// internal cache, so the only way to guarantee no requests are issued is to
/// avoid calling it. Tiles that have already been drawn are retained here and
/// keep rendering while offline; anything else is left undrawn until downloads
/// are re-enabled.
pub struct OfflineAwareTiles {
    inner: HttpTiles,
    /// Whole tiles previously returned by `inner`, keyed by the id they were
    /// requested for. Walkers may also return a magnified piece of a lower-zoom
    /// tile, whose texture is not valid for this id on its own, so those are not
    /// retained.
    drawn: Arc<Mutex<LruCache<TileId, Tile>>>,
    current_zoom: Option<u8>,
    previous_zoom: Option<u8>,
}

impl OfflineAwareTiles {
    fn new(inner: HttpTiles) -> Self {
        Self {
            inner,
            #[allow(clippy::unwrap_used)]
            drawn: Arc::new(Mutex::new(LruCache::new(
                NonZeroUsize::new(OFFLINE_TILE_CACHE_SIZE).unwrap(),
            ))),
            current_zoom: None,
            previous_zoom: None,
        }
    }

    fn downloads_blocked() -> bool {
        crate::engine::download_tracker::control_state()
            == crate::engine::download_tracker::DownloadControlState::Offline
    }

    /// Serves a tile from `drawn`, magnifying a piece of an already-drawn
    /// lower-zoom tile when the exact one is not held.
    ///
    /// This mirrors the interpolation Walkers performs online, so zooming past a
    /// provider's `max_zoom` while offline keeps showing a coarser cached tile
    /// instead of leaving the map blank. A zoom distance of zero yields the
    /// whole tile, so exact hits take the same path.
    fn interpolate_from_drawn(&mut self, tile_id: TileId) -> Option<TilePiece> {
        let mut donor_zoom = tile_id.zoom;
        let mut drawn = self.drawn.lock().ok()?;

        loop {
            let (donor, uv) = donor_tile(tile_id, donor_zoom);
            if let Some(tile) = drawn.get(&donor) {
                return Some(TilePiece::new(tile.clone(), uv));
            }
            donor_zoom = donor_zoom.checked_sub(1)?;
        }
    }

    pub fn drawn_handle(&self) -> Arc<Mutex<LruCache<TileId, Tile>>> {
        Arc::clone(&self.drawn)
    }

    pub fn previous_zoom(&self) -> Option<u8> {
        self.previous_zoom
    }

    pub fn has_exact(&self, tile_id: &TileId) -> bool {
        self.drawn
            .lock()
            .map(|drawn| drawn.contains(tile_id))
            .unwrap_or(false)
    }
}

/// Maps `tile_id` onto the tile at `donor_zoom` that contains it, along with the
/// sub-rect of that tile covering `tile_id`. A `donor_zoom` equal to the tile's
/// own zoom yields the tile itself and the whole-tile `uv`.
pub fn donor_tile(tile_id: TileId, donor_zoom: u8) -> (TileId, egui::Rect) {
    let zoom_distance = 2u32.pow((tile_id.zoom - donor_zoom) as u32);
    let donor = TileId {
        x: tile_id.x / zoom_distance,
        y: tile_id.y / zoom_distance,
        zoom: donor_zoom,
    };

    let scale = (zoom_distance as f32).recip();
    let min = egui::pos2(
        (tile_id.x % zoom_distance) as f32 * scale,
        (tile_id.y % zoom_distance) as f32 * scale,
    );

    (
        donor,
        egui::Rect::from_min_max(min, egui::pos2(min.x + scale, min.y + scale)),
    )
}

/// Converts tile grid coordinates (x, y) at a given zoom level into geographic (lon, lat) degrees.
/// The result is the tile's north-west corner; pass `x + 1, y + 1` for the south-east one.
pub fn tile_to_lat_lon(x: u32, y: u32, zoom: u8) -> (f64, f64) {
    let n = 2.0_f64.powi(zoom as i32);
    let lon_deg = x as f64 / n * 360.0 - 180.0;
    let lat_rad = (std::f64::consts::PI * (1.0 - 2.0 * y as f64 / n))
        .sinh()
        .atan();
    (lon_deg, lat_rad.to_degrees())
}

/// Converts geographic (lon, lat) degrees to tile grid coordinates (x, y) at a given zoom level.
/// Results are clamped to the grid, so latitudes beyond Web Mercator's limit land on the edge row.
pub fn lat_lon_to_tile(lon: f64, lat: f64, zoom: u8) -> (u32, u32) {
    let n = 2.0_f64.powi(zoom as i32);
    // The 1e-9 nudge keeps a tile's own corner (from `tile_to_lat_lon`) from flooring into the
    // previous tile through rounding error.
    let x = (((lon + 180.0) / 360.0 * n) + 1e-9).clamp(0.0, n - 1.0) as u32;
    let lat_rad = lat.to_radians();
    let y = ((((1.0 - (lat_rad.tan() + (1.0 / lat_rad.cos())).ln() / std::f64::consts::PI) / 2.0)
        * n)
        + 1e-9)
        .clamp(0.0, n - 1.0) as u32;
    (x, y)
}

/// Renders retained tiles from a previous zoom level as a fallback covering `current_tid`
/// until the current zoom level's tile is ready.
pub fn render_retained_fallback<F, M>(
    ui: &egui::Ui,
    current_tid: TileId,
    prev_zoom: u8,
    rect: egui::Rect,
    blend_mode: OverlayBlendMode,
    get_tile: F,
    multiply_cb: M,
) where
    F: Fn(&TileId) -> Option<Tile>,
    M: Fn(TileId, egui::Rect, egui::Rect) -> Option<egui::PaintCallback>,
{
    for_each_retained_piece(current_tid, prev_zoom, rect, |id, rect, uv| {
        if let Some(tile) = get_tile(&id)
            && ui.is_rect_visible(rect)
        {
            if blend_mode == OverlayBlendMode::Multiply
                && let Some(callback) = multiply_cb(id, rect, uv)
            {
                ui.painter().add(callback);
            } else {
                let Tile::Raster(ref texture) = tile;
                ui.painter()
                    .image(texture.id(), rect, uv, egui::Color32::WHITE);
            }
        }
    });
}

/// Visit each retained texture and UV slice covering a requested tile.
pub(crate) fn for_each_retained_piece(
    current: TileId,
    prev_zoom: u8,
    rect: egui::Rect,
    mut visit: impl FnMut(TileId, egui::Rect, egui::Rect),
) {
    if current.zoom > prev_zoom {
        let (parent, uv) = donor_tile(current, prev_zoom);
        visit(parent, rect, uv);
    } else if current.zoom < prev_zoom && prev_zoom - current.zoom <= 3 {
        // More than three levels would require visiting over 64 children per tile.
        let scale = 1u32 << (prev_zoom - current.zoom);
        let step = rect.size() / scale as f32;
        for dy in 0..scale {
            for dx in 0..scale {
                let child = TileId {
                    x: current.x * scale + dx,
                    y: current.y * scale + dy,
                    zoom: prev_zoom,
                };
                let min = rect.min + step * egui::vec2(dx as f32, dy as f32);
                let max = rect.min + step * egui::vec2((dx + 1) as f32, (dy + 1) as f32);
                visit(child, egui::Rect::from_min_max(min, max), whole_tile_uv());
            }
        }
    }
}

impl Tiles for OfflineAwareTiles {
    fn at(&mut self, tile_id: TileId) -> Option<TilePiece> {
        if self.current_zoom != Some(tile_id.zoom) {
            self.previous_zoom = self.current_zoom;
            self.current_zoom = Some(tile_id.zoom);
        }

        if Self::downloads_blocked() {
            return self.interpolate_from_drawn(tile_id);
        }

        if let Some(piece) = self.inner.at(tile_id) {
            if piece.uv == whole_tile_uv()
                && let Ok(mut drawn) = self.drawn.lock()
            {
                drawn.put(tile_id, piece.tile.clone());
            }
            Some(piece)
        } else {
            self.interpolate_from_drawn(tile_id)
        }
    }

    fn attribution(&self) -> Attribution {
        self.inner.attribution()
    }

    fn tile_size(&self) -> u32 {
        self.inner.tile_size()
    }
}

/// `MapManager` handles the state required for the map display.
///
/// It holds the map's memory (pan, zoom), the background map tile provider (OSM via HTTP),
/// and an optional `SrtmTiles` provider for rendering custom SRTM elevation overlays.
pub struct MapManager {
    #[cfg(test)]
    cache_dir: PathBuf,
    /// Walkers MapMemory keeps track of map position, zoom, and dragging state.
    pub memory: MapMemory,
    pub base_map: BaseMap,
    /// Separate providers keep tile caches and in-flight requests isolated.
    pub road_tiles: OfflineAwareTiles,
    pub topographic_tiles: OfflineAwareTiles,
    pub satellite_tiles: OfflineAwareTiles,
    /// Custom SRTM tile provider. If Some, these tiles are drawn over the standard `tiles`.
    pub srtm_tiles: Option<crate::map::srtm::SrtmTiles>,
    /// Custom Land Cover tile provider. If Some, these tiles are drawn over the standard `tiles`.
    pub land_cover_tiles: Option<crate::map::landcover::LandCoverTiles>,
    /// Cache-only hillshade of DSM surfaces actually used by ITM.
    pub dsm_tiles: Option<crate::map::dsm::DsmTiles>,
}

impl MapManager {
    /// Creates a new `MapManager`.
    ///
    /// The manager initializes `walkers` tile providers. It sets up `HttpOptions` to caching tiles
    /// persistently on disk to reduce network traffic and improve performance.
    /// Creates the cache directory synchronously, so call it off the UI thread when the
    /// directory may be slow; `new_prepared` skips that step.
    pub fn new(
        egui_ctx: egui::Context,
        cache_dir_override: Option<PathBuf>,
        base_map: BaseMap,
    ) -> Self {
        Self::new_with_prepared_cache(egui_ctx, cache_dir_override, base_map, false)
    }

    /// Use when the cache directory was prepared on a worker before rebind; skips the
    /// directory creation (blocking I/O) that `new` performs.
    pub(crate) fn new_prepared(
        egui_ctx: egui::Context,
        cache_dir_override: Option<PathBuf>,
        base_map: BaseMap,
    ) -> Self {
        Self::new_with_prepared_cache(egui_ctx, cache_dir_override, base_map, true)
    }

    fn new_with_prepared_cache(
        egui_ctx: egui::Context,
        cache_dir_override: Option<PathBuf>,
        base_map: BaseMap,
        cache_prepared: bool,
    ) -> Self {
        let cache_dir = cache_dir_override.unwrap_or_else(|| {
            let proj_dirs = ProjectDirs::from("com", "ridgecast", "ridgecast")
                .map(|directories| directories.cache_dir().to_path_buf())
                .unwrap_or_else(|| std::env::temp_dir().join("ridgecast"));
            proj_dirs.join("map_tiles")
        });

        if !cache_prepared {
            std::fs::create_dir_all(&cache_dir).unwrap_or_default();
        }

        // Custom HttpOptions for Walkers.
        // We supply a cache directory for local storage of tile images, which allows
        // offline usage and faster load times.
        // We also provide a custom user-agent "ridgecast", which is required by many
        // tile servers (like OpenStreetMap) to adhere to their usage policies.
        let http_options = |source: &str| HttpOptions {
            cache: Some(cache_dir.join(source)),
            user_agent: Some(walkers::HeaderValue::from_static(
                "ridgecast/0.1 (desktop map client)",
            )),
            ..Default::default()
        };

        let road_tiles = OfflineAwareTiles::new(HttpTiles::with_options(
            walkers::sources::OpenStreetMap,
            http_options("road"),
            egui_ctx.clone(),
        ));
        let topographic_tiles = OfflineAwareTiles::new(HttpTiles::with_options(
            OpenTopoMap,
            http_options("topographic"),
            egui_ctx.clone(),
        ));
        let satellite_tiles = OfflineAwareTiles::new(HttpTiles::with_options(
            EsriWorldImagery,
            http_options("satellite"),
            egui_ctx,
        ));

        Self {
            #[cfg(test)]
            cache_dir,
            memory: MapMemory::default(),
            base_map,
            road_tiles,
            topographic_tiles,
            satellite_tiles,
            srtm_tiles: None,
            land_cover_tiles: None,
            dsm_tiles: None,
        }
    }

    /// Directory that contains the per-provider map tile caches.
    #[cfg(test)]
    pub fn cache_dir(&self) -> &std::path::Path {
        &self.cache_dir
    }
}

#[cfg(test)]
mod tests {
    use super::{TileId, donor_tile, whole_tile_uv};

    #[test]
    fn donor_at_the_same_zoom_is_the_tile_itself() {
        let tile_id = TileId {
            x: 41,
            y: 92,
            zoom: 8,
        };

        let (donor, uv) = donor_tile(tile_id, 8);

        assert_eq!(donor, tile_id);
        assert_eq!(uv, whole_tile_uv());
    }

    #[test]
    fn donor_at_lower_zoom_selects_the_containing_quadrant() {
        // One zoom level out, tile (3, 5) sits in the lower-right quadrant of
        // its parent (1, 2).
        let tile_id = TileId {
            x: 3,
            y: 5,
            zoom: 4,
        };

        let (donor, uv) = donor_tile(tile_id, 3);

        assert_eq!(
            donor,
            TileId {
                x: 1,
                y: 2,
                zoom: 3
            }
        );
        assert_eq!(
            uv,
            egui::Rect::from_min_max(egui::pos2(0.5, 0.5), egui::pos2(1.0, 1.0))
        );
    }

    #[test]
    fn lat_lon_tile_conversions_roundtrip() {
        use super::{lat_lon_to_tile, tile_to_lat_lon};
        let zoom = 10;
        let test_tiles = [(0, 0), (512, 512), (1023, 1023), (163, 395)];
        for (x, y) in test_tiles {
            let (lon, lat) = tile_to_lat_lon(x, y, zoom);
            let (rx, ry) = lat_lon_to_tile(lon, lat, zoom);
            assert_eq!((x, y), (rx, ry), "roundtrip mismatch for ({x}, {y})");
        }
    }

    #[test]
    fn zoom_out_child_subdivision_covers_full_rect() {
        let zoom = 8;
        let prev_zoom = 9;
        let d = prev_zoom - zoom;
        let scale = 1u32 << d;
        assert_eq!(scale, 2);

        let parent_rect =
            egui::Rect::from_min_max(egui::pos2(100.0, 100.0), egui::pos2(300.0, 300.0));
        let uv_scale = (scale as f32).recip();
        let w = parent_rect.width();
        let h = parent_rect.height();

        let mut covered_area = 0.0f32;
        for dy in 0..scale {
            for dx in 0..scale {
                let child_rect = egui::Rect::from_min_max(
                    egui::pos2(
                        parent_rect.min.x + dx as f32 * uv_scale * w,
                        parent_rect.min.y + dy as f32 * uv_scale * h,
                    ),
                    egui::pos2(
                        parent_rect.min.x + (dx + 1) as f32 * uv_scale * w,
                        parent_rect.min.y + (dy + 1) as f32 * uv_scale * h,
                    ),
                );
                assert_eq!(child_rect.width(), w / 2.0);
                assert_eq!(child_rect.height(), h / 2.0);
                covered_area += child_rect.width() * child_rect.height();
            }
        }
        assert!((covered_area - (w * h)).abs() < 1e-4);
    }
}

#[cfg(test)]
mod map_cache_tests {
    use super::MapManager;
    use crate::basemap::BaseMap;

    /// Companion to `config`'s cache-consumer test, which covers the headless
    /// consumers. The map cache is the one that needs an egui context, so it is
    /// asserted here rather than dragging the widget into `config`'s tests.
    #[test]
    fn the_map_cache_honors_the_selected_cache_path() {
        let root = std::env::temp_dir().join(format!(
            "ridgecast_map_cache_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_nanos())
                .unwrap_or_default()
        ));
        let tiles = root.join("map_tiles");
        std::fs::create_dir_all(&tiles).expect("map tile cache directory should be created");

        let map = MapManager::new(egui::Context::default(), Some(tiles.clone()), BaseMap::None);
        assert_eq!(map.cache_dir(), tiles);
        assert!(map.cache_dir().starts_with(&root));

        drop(map);
        let _ = std::fs::remove_dir_all(root);
    }
}
