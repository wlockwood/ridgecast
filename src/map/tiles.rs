//! Walkers map state and RidgeCast's raster tile sources.
//!
//! Basemap selection and tile fetching live in [`crate::basemap`]; this is the
//! half that needs the map widget.

use crate::basemap::interactive::{self, Reply, Request};
use crate::engine::{disk_cache, download_tracker};
use directories::ProjectDirs;
use lru::LruCache;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use walkers::{
    MapMemory, Tile, TileId, TilePiece, Tiles,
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

/// The decoded basemap cache continues to render when downloads are blocked.
const OFFLINE_TILE_CACHE_SIZE: usize = 256;

/// The `uv` of a whole tile, as opposed to a magnified piece of a lower-zoom one.
pub fn whole_tile_uv() -> egui::Rect {
    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0))
}

/// Decode and download tiles on bounded workers, retaining complete textures for
/// cache-only operation and lower-zoom interpolation.
pub struct OfflineAwareTiles {
    source: BaseMap,
    attribution: Attribution,
    online: NetworkTileReader,
    /// Whole textures keyed by their actual source coordinates.
    drawn: Arc<Mutex<LruCache<TileId, Tile>>>,
    disk: OfflineTileReader,
    current_zoom: Option<u8>,
    previous_zoom: Option<u8>,
    /// Tiles Walkers asked for since the last [`Self::prefetch_margin`] call.
    frame_span: Option<TileSpan>,
    /// Set when a requested tile was missing or only available magnified, so the
    /// frame is still loading what is on screen and prefetching would compete with it.
    frame_incomplete: bool,
    last_frame_span: Option<TileSpan>,
    canceled_span: Option<TileSpan>,
    cancel_generation: u64,
    download_control: download_tracker::DownloadControlState,
}

struct NetworkTileReader {
    requests: tokio::sync::mpsc::Sender<Request>,
    replies: std::sync::mpsc::Receiver<(Request, Reply)>,
    pending: std::collections::HashSet<TileId>,
    retry: LruCache<TileId, std::time::Instant>,
    online_ready: LruCache<TileId, ()>,
    ctx: egui::Context,
    generation: u64,
    cache_revision: u64,
}

impl NetworkTileReader {
    fn new(root: &std::path::Path, source: BaseMap, ctx: egui::Context) -> Self {
        let (requests, replies) = interactive::start(root, source, ctx.clone());
        Self {
            requests,
            replies,
            pending: Default::default(),
            retry: LruCache::new(NonZeroUsize::new(OFFLINE_TILE_CACHE_SIZE).unwrap()),
            online_ready: LruCache::new(NonZeroUsize::new(OFFLINE_TILE_CACHE_SIZE).unwrap()),
            ctx,
            generation: download_tracker::cancel_all_generation(),
            cache_revision: disk_cache::clear_revision(disk_cache::CacheCategory::MapTiles),
        }
    }

    fn request(&mut self, id: TileId, drawn: &Mutex<LruCache<TileId, Tile>>) {
        let Ok(mut drawn) = drawn.try_lock() else {
            return;
        };
        let generation = download_tracker::cancel_all_generation();
        let revision = disk_cache::clear_revision(disk_cache::CacheCategory::MapTiles);
        if revision != self.cache_revision {
            self.online_ready.clear();
        }
        if revision != self.cache_revision || generation != self.generation {
            self.pending.clear();
            self.retry.clear();
            self.generation = generation;
            self.cache_revision = revision;
        }
        for (request, reply) in self.replies.try_iter() {
            if request.generation != generation || request.cache_revision != revision {
                continue;
            }
            self.pending.remove(&request.id);
            match reply {
                Reply::Tile(tile) => {
                    drawn.put(request.id, tile);
                    self.online_ready.put(request.id, ());
                    self.retry.pop(&request.id);
                }
                Reply::Retry(delay) => {
                    self.retry
                        .put(request.id, std::time::Instant::now() + delay);
                }
                Reply::Canceled => {}
            }
        }
        if (drawn.contains(&id) && self.online_ready.get(&id).is_some())
            || self.pending.contains(&id)
        {
            return;
        }
        if let Some(delay) = self
            .retry
            .peek(&id)
            .map(|retry| retry.saturating_duration_since(std::time::Instant::now()))
            && !delay.is_zero()
        {
            self.ctx.request_repaint_after(delay);
            return;
        }
        if self
            .requests
            .try_send(Request {
                id,
                generation,
                cache_revision: revision,
            })
            .is_ok()
        {
            self.pending.insert(id);
        }
    }
}

/// A bounded disk-only queue keeps first-time offline views off the UI thread.
struct OfflineTileReader {
    requests: std::sync::mpsc::SyncSender<TileId>,
    replies: std::sync::mpsc::Receiver<(TileId, Option<Tile>)>,
    pending: std::collections::HashSet<TileId>,
    misses: LruCache<TileId, std::time::Instant>,
    max_zoom: u8,
}

impl OfflineTileReader {
    fn new(root: PathBuf, source: BaseMap, ctx: egui::Context) -> Self {
        let (requests, work) = std::sync::mpsc::sync_channel(32);
        let (results, replies) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Some(cache) = crate::basemap::cache::TileCache::new(&root, source) else {
                return;
            };
            for id in work {
                let tile = cache.image(tile_key(id)).map(|rgba| {
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [rgba.width() as usize, rgba.height() as usize],
                        rgba.as_raw(),
                    );
                    Tile::Raster(ctx.load_texture("offline basemap", image, Default::default()))
                });
                if results.send((id, tile)).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        Self {
            requests,
            replies,
            pending: Default::default(),
            misses: LruCache::new(NonZeroUsize::new(OFFLINE_TILE_CACHE_SIZE).unwrap()),
            max_zoom: source.max_zoom(),
        }
    }

    fn restore(&mut self, id: TileId, drawn: &Mutex<LruCache<TileId, Tile>>) {
        let Ok(mut drawn) = drawn.try_lock() else {
            return;
        };
        for (id, result) in self.replies.try_iter() {
            self.pending.remove(&id);
            if let Some(tile) = result {
                drawn.put(id, tile);
            } else {
                self.misses.put(id, std::time::Instant::now());
            }
        }
        let id = donor_tile(id, id.zoom.min(self.max_zoom)).0;
        if !drawn.contains(&id)
            && !self.pending.contains(&id)
            && self
                .misses
                .peek(&id)
                .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(10))
            && self.requests.try_send(id).is_ok()
        {
            self.pending.insert(id);
        }
    }
}

/// Inclusive rectangle of tiles at one zoom level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TileSpan {
    zoom: u8,
    min: (u32, u32),
    max: (u32, u32),
}

/// Prefetching is skipped for views spanning more tiles than this on either axis. A
/// zoomed-out view would otherwise queue a ring of dozens of tiles the user may never see.
const MAX_PREFETCH_SPAN: u32 = 12;

impl OfflineAwareTiles {
    fn new(
        root: &std::path::Path,
        source: BaseMap,
        attribution: Attribution,
        ctx: egui::Context,
    ) -> Self {
        Self {
            source,
            attribution,
            online: NetworkTileReader::new(root, source, ctx.clone()),
            disk: OfflineTileReader::new(root.to_path_buf(), source, ctx),
            drawn: Arc::new(Mutex::new(LruCache::new(
                const { NonZeroUsize::new(OFFLINE_TILE_CACHE_SIZE).unwrap() },
            ))),
            current_zoom: None,
            previous_zoom: None,
            frame_span: None,
            frame_incomplete: false,
            last_frame_span: None,
            canceled_span: None,
            cancel_generation: download_tracker::cancel_all_generation(),
            download_control: download_tracker::control_state(),
        }
    }

    fn note_request(&mut self, tile_id: TileId) {
        self.frame_span = Some(match self.frame_span {
            Some(span) if span.zoom == tile_id.zoom => TileSpan {
                zoom: span.zoom,
                min: (span.min.0.min(tile_id.x), span.min.1.min(tile_id.y)),
                max: (span.max.0.max(tile_id.x), span.max.1.max(tile_id.y)),
            },
            _ => TileSpan {
                zoom: tile_id.zoom,
                min: (tile_id.x, tile_id.y),
                max: (tile_id.x, tile_id.y),
            },
        });
    }

    /// Warms the cache with the ring of tiles just outside what the map drew since
    /// the previous call, so a pan reveals tiles that are already decoded.
    ///
    /// Call once per frame after the map has been shown. It does nothing while the
    /// frame's visible tiles are still loading, while downloads are blocked, or for
    /// views too wide for a ring to be worth fetching.
    pub fn prefetch_margin(&mut self, margin: u32) {
        let span = self.frame_span.take();
        let incomplete = std::mem::take(&mut self.frame_incomplete);
        let Some(span) = span else { return };
        self.last_frame_span = Some(span);
        if let Some(canceled_span) = self.canceled_span {
            if span != canceled_span {
                self.canceled_span = None;
                self.online.ctx.request_repaint();
            }
            return;
        }
        if incomplete
            || Self::downloads_blocked()
            || span.max.0 - span.min.0 > MAX_PREFETCH_SPAN
            || span.max.1 - span.min.1 > MAX_PREFETCH_SPAN
        {
            return;
        }
        for tile_id in prefetch_ring(span.min, span.max, span.zoom, margin) {
            let donor = donor_tile(tile_id, tile_id.zoom.min(self.source.max_zoom())).0;
            self.online.request(donor, &self.drawn);
        }
    }

    fn downloads_blocked() -> bool {
        crate::engine::download_tracker::control_state()
            != crate::engine::download_tracker::DownloadControlState::Running
    }

    /// Serves a tile from `drawn`, magnifying a piece of an already-drawn
    /// lower-zoom tile when the exact one is not held.
    ///
    /// Zooming past a provider's `max_zoom` keeps showing a coarser cached tile.
    /// A zoom distance of zero supplies the exact tile.
    fn interpolate_from_drawn(&mut self, tile_id: TileId) -> Option<TilePiece> {
        let mut donor_zoom = tile_id.zoom;
        let mut drawn = self.drawn.try_lock().ok()?;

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
            .try_lock()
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

/// Tile coordinates in the inclusive rectangle `min..=max`, nearest the rectangle's centre
/// first. Starting expensive per-tile work in this order fills the middle of the screen
/// before its edges.
pub fn center_out_tiles(min: (u32, u32), max: (u32, u32)) -> Vec<(u32, u32)> {
    let mut tiles: Vec<(u32, u32)> = (min.0..=max.0)
        .flat_map(|x| (min.1..=max.1).map(move |y| (x, y)))
        .collect();
    // Doubled coordinates keep the centre exact for even-sized rectangles.
    let center = (
        i64::from(min.0) + i64::from(max.0),
        i64::from(min.1) + i64::from(max.1),
    );
    tiles.sort_by_key(|&(x, y)| {
        let dx = 2 * i64::from(x) - center.0;
        let dy = 2 * i64::from(y) - center.1;
        dx * dx + dy * dy
    });
    tiles
}

/// Tiles within `margin` tiles outside the inclusive rectangle `min..=max`, clamped to the
/// world grid at `zoom` and ordered nearest-the-centre first.
pub fn prefetch_ring(min: (u32, u32), max: (u32, u32), zoom: u8, margin: u32) -> Vec<TileId> {
    let last = 1u32
        .checked_shl(u32::from(zoom))
        .map_or(u32::MAX, |n| n - 1);
    let lo = (min.0.saturating_sub(margin), min.1.saturating_sub(margin));
    let hi = (
        max.0.saturating_add(margin).min(last),
        max.1.saturating_add(margin).min(last),
    );
    center_out_tiles(lo, hi)
        .into_iter()
        .filter(|&(x, y)| x < min.0 || x > max.0 || y < min.1 || y > max.1)
        .map(|(x, y)| TileId { x, y, zoom })
        .collect()
}

/// Colour that multiplies a premultiplied tile texture to `fade` (0 = invisible, 1 = as is).
pub fn fade_tint(fade: f32) -> egui::Color32 {
    egui::Color32::from_white_alpha((fade.clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// Converts tile grid coordinates (x, y) at a given zoom level into geographic (lon, lat) degrees.
pub use crate::slippy::{lat_lon_to_tile, tile_to_lat_lon};

pub(crate) fn tile_key(tile: TileId) -> crate::slippy::TileId {
    crate::slippy::TileId {
        x: tile.x,
        y: tile.y,
        zoom: tile.zoom,
    }
}

pub(crate) fn tile_bounds(tile: TileId) -> crate::engine::terrain::RasterBounds {
    crate::slippy::tile_bounds(tile_key(tile))
}

/// How [`render_retained_fallback`] draws its tiles.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FallbackPaint {
    pub blend_mode: OverlayBlendMode,
    /// How visible the fallback is, 0..=1. Normal blend applies it as a tint and Multiply
    /// blend as a scale on the tile's alpha.
    pub opacity: f32,
}

impl FallbackPaint {
    /// Fully visible, for a tile that has nothing newer drawn over it.
    pub fn opaque(blend_mode: OverlayBlendMode) -> Self {
        Self {
            blend_mode,
            opacity: 1.0,
        }
    }

    /// Fading out as the tile that replaces it, `fade` of the way in, fades in over it.
    pub fn fading_out(blend_mode: OverlayBlendMode, fade: f32) -> Self {
        Self {
            blend_mode,
            opacity: (1.0 - fade).clamp(0.0, 1.0),
        }
    }
}

/// Renders retained tiles from a previous zoom level as a fallback covering `current_tid`
/// until the current zoom level's tile is ready.
pub fn render_retained_fallback<F, M>(
    ui: &egui::Ui,
    current_tid: TileId,
    prev_zoom: u8,
    rect: egui::Rect,
    paint: FallbackPaint,
    get_tile: F,
    multiply_cb: M,
) where
    F: Fn(&TileId) -> Option<Tile>,
    M: Fn(TileId, egui::Rect, egui::Rect, f32) -> Option<egui::PaintCallback>,
{
    for_each_retained_piece(current_tid, prev_zoom, rect, |id, rect, uv| {
        if let Some(tile) = get_tile(&id)
            && ui.is_rect_visible(rect)
        {
            if paint.blend_mode == OverlayBlendMode::Multiply
                && let Some(callback) = multiply_cb(id, rect, uv, paint.opacity)
            {
                ui.painter().add(callback);
            } else {
                let Tile::Raster(ref texture) = tile;
                ui.painter()
                    .image(texture.id(), rect, uv, fade_tint(paint.opacity));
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
        let side = 1u32.checked_shl(tile_id.zoom.into())?;
        if tile_id.x >= side || tile_id.y >= side {
            return None;
        }
        if self.current_zoom != Some(tile_id.zoom) {
            self.previous_zoom = self.current_zoom;
            self.current_zoom = Some(tile_id.zoom);
        }
        let control = download_tracker::control_state();
        let generation = download_tracker::cancel_all_generation();
        if self.cancel_generation != generation {
            self.canceled_span = self.last_frame_span;
            self.cancel_generation = generation;
        }
        if self.download_control != control {
            self.canceled_span = None;
            self.download_control = control;
        }
        self.note_request(tile_id);

        if control != download_tracker::DownloadControlState::Running
            || self.canceled_span.is_some()
        {
            self.disk.restore(tile_id, &self.drawn);
        } else {
            let donor = donor_tile(tile_id, tile_id.zoom.min(self.source.max_zoom())).0;
            self.online.request(donor, &self.drawn);
        }
        let piece = self.interpolate_from_drawn(tile_id);
        if piece.as_ref().is_none_or(|p| p.uv != whole_tile_uv()) {
            self.frame_incomplete = true;
        }
        piece
    }

    fn attribution(&self) -> Attribution {
        self.attribution.clone()
    }

    fn tile_size(&self) -> u32 {
        256
    }
}

/// `MapManager` handles the state required for the map display.
///
/// It holds the map's memory (pan, zoom), the background map tile provider (OSM via HTTP),
/// and an optional `SrtmTiles` provider for rendering custom SRTM elevation overlays.
pub struct MapManager {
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
    /// Sets up raster tile providers with persistent HTTP caches.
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

        let make_reader = |source, attribution| {
            OfflineAwareTiles::new(&cache_dir, source, attribution, egui_ctx.clone())
        };
        let road_tiles = make_reader(BaseMap::Road, walkers::sources::OpenStreetMap.attribution());
        let topographic_tiles = make_reader(BaseMap::Topographic, OpenTopoMap.attribution());
        let satellite_tiles = make_reader(BaseMap::Satellite, EsriWorldImagery.attribution());

        Self {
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
    pub fn cache_dir(&self) -> &std::path::Path {
        &self.cache_dir
    }

    pub(crate) fn attribution(&self) -> Option<Attribution> {
        match self.base_map {
            BaseMap::None => None,
            BaseMap::Road => Some(self.road_tiles.attribution()),
            BaseMap::Topographic => Some(self.topographic_tiles.attribution()),
            BaseMap::Satellite => Some(self.satellite_tiles.attribution()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FallbackPaint, OverlayBlendMode, TileId, center_out_tiles, donor_tile, fade_tint,
        prefetch_ring, whole_tile_uv,
    };

    #[test]
    fn center_out_visits_every_tile_once_starting_in_the_middle() {
        let tiles = center_out_tiles((10, 20), (14, 22));
        assert_eq!(tiles.len(), 5 * 3);
        assert_eq!(tiles[0], (12, 21), "centre tile first");
        let mut sorted = tiles.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), tiles.len());
        // Distance from the centre never decreases along the order.
        let distance = |&(x, y): &(u32, u32)| {
            let (dx, dy) = (2 * x as i64 - 24, 2 * y as i64 - 42);
            dx * dx + dy * dy
        };
        assert!(tiles.windows(2).all(|w| distance(&w[0]) <= distance(&w[1])));
        assert_eq!(center_out_tiles((3, 3), (3, 3)), vec![(3, 3)]);
    }

    #[test]
    fn prefetch_ring_surrounds_the_view_without_overlapping_it() {
        let ring = prefetch_ring((10, 20), (12, 21), 8, 1);
        // A 3x2 view inside a 5x4 box leaves 20 - 6 tiles.
        assert_eq!(ring.len(), 14);
        assert!(ring.iter().all(|t| t.zoom == 8));
        assert!(ring.iter().all(|t| {
            let inside = (10..=12).contains(&t.x) && (20..=21).contains(&t.y);
            !inside && (9..=13).contains(&t.x) && (19..=22).contains(&t.y)
        }));
    }

    #[test]
    fn prefetch_ring_is_clamped_to_the_world_grid() {
        // Zoom 1 has a 2x2 grid; a view of the whole world has no neighbours.
        assert!(prefetch_ring((0, 0), (1, 1), 1, 1).is_empty());
        // A view in the corner only grows inward.
        let ring = prefetch_ring((0, 0), (0, 0), 3, 1);
        assert_eq!(ring.len(), 3);
        assert!(ring.iter().all(|t| t.x <= 1 && t.y <= 1));
        let far = prefetch_ring((7, 7), (7, 7), 3, 2);
        assert!(far.iter().all(|t| t.x <= 7 && t.y <= 7));
    }

    #[test]
    fn fade_tint_scales_premultiplied_white() {
        assert_eq!(fade_tint(1.0), egui::Color32::WHITE);
        assert_eq!(fade_tint(0.0), egui::Color32::from_white_alpha(0));
        assert_eq!(fade_tint(2.0), egui::Color32::WHITE);
        assert_eq!(fade_tint(-1.0), egui::Color32::from_white_alpha(0));
    }

    #[test]
    fn fallback_fades_out_as_the_new_tile_fades_in_for_either_blend() {
        for mode in [OverlayBlendMode::Normal, OverlayBlendMode::Multiply] {
            assert_eq!(FallbackPaint::opaque(mode).opacity, 1.0);
            assert_eq!(FallbackPaint::fading_out(mode, 0.0).opacity, 1.0);
            assert_eq!(FallbackPaint::fading_out(mode, 0.25).opacity, 0.75);
            assert_eq!(FallbackPaint::fading_out(mode, 1.0).opacity, 0.0);
            assert_eq!(FallbackPaint::fading_out(mode, 3.0).opacity, 0.0);
        }
    }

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
