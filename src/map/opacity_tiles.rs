//! Exact tile opacity conversion without repeating sampling or shading.
use egui::{Color32, ColorImage, Context};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    time::{Duration, Instant},
};
use walkers::{Tile, TileId, TilePiece};

const MAX_WORKERS_PER_LAYER: usize = 16;
const UPLOADS_PER_FRAME: usize = 4;
/// How long a freshly built tile takes to fade in over whatever is beneath it.
const FADE_IN: Duration = Duration::from_millis(180);
/// Painted textures kept for tiles that are neither visible, prefetched, nor a retained
/// previous-zoom fallback, so panning back or zooming out shows them without a rebuild.
/// Each holds a 256 KiB texture plus a 256 KiB multiply-blend copy, so 32 per layer is
/// about 16 MiB.
const OFFSCREEN_TEXTURES: usize = 32;
static NEXT_SERIAL: AtomicUsize = AtomicUsize::new(1);
const CONTENT_BYTES: usize = 16 * 1024 * 1024;

/// Opaque-alpha tile image retained so a pure opacity change can recolour without
/// re-sampling. `touched` orders least-recently-used eviction.
struct Content {
    image: Arc<ColorImage>,
    touched: u64,
}

/// A tile job in flight. A reply is accepted only if its `serial` matches; raising `cancel`
/// above zero tells the worker (and `poll`) to discard the result.
struct Active {
    serial: usize,
    cancel: Arc<AtomicUsize>,
    /// The job samples the tile from source data rather than recolouring retained content.
    /// Only these take long enough to be worth fading in.
    fresh: bool,
}

/// A worker's result, tagged with the generations it started under so `poll` can drop
/// whatever became stale. `content` is `None` if the build was cancelled; `painted` is
/// `None` if only the paint pass was cancelled or superseded.
struct Reply {
    id: TileId,
    serial: usize,
    content_generation: usize,
    paint_generation: usize,
    content: Option<Arc<ColorImage>>,
    painted: Option<(ColorImage, Arc<[u8]>)>,
}

/// Each provider retains at most 16 MiB of lossless opaque RGB/validity pixels.
/// Admitted jobs include completed replies, so repeated changes cannot
/// create a Rayon backlog or an unbounded channel of tile payloads.
///
/// Two invalidation levels: `invalidate_content` (the underlying data or style changed, so
/// tiles must be re-sampled) and `invalidate_paint` (only opacity changed, so retained
/// content is recoloured). All methods run on the UI thread; rendering happens on a
/// dedicated CPU-aware pool and results come back over `rx`. Three overlay pools
/// divide the available processors, leaving headroom on machines with four or more.
pub(crate) struct OpacityTiles {
    ctx: Context,
    layer: u8,
    wake: Arc<dyn Fn() + Send + Sync>,
    cache: HashMap<TileId, Tile>,
    multiply: HashMap<TileId, (usize, Arc<[u8]>)>,
    content: HashMap<TileId, Content>,
    content_bytes: usize,
    content_generation: usize,
    pub(super) generation_version: Arc<AtomicUsize>,
    active: HashMap<TileId, Active>,
    dirty: HashSet<TileId>,
    visible: HashSet<TileId>,
    /// Tiles just outside the view, built ahead of need while workers are idle.
    prefetch: HashSet<TileId>,
    /// Fresh tiles still fading in, by the moment they were first drawn.
    fading: HashMap<TileId, Instant>,
    /// Recency stamp per painted tile, ordering which offscreen textures to evict first.
    used: HashMap<TileId, u64>,
    retained_previous_tiles: HashSet<TileId>,
    previous_zoom: Option<u8>,
    serial: usize,
    touched: u64,
    uploads: usize,
    pub(super) worker_count: usize,
    pub(super) pool: Option<Arc<rayon::ThreadPool>>,
    tx: Sender<Reply>,
    rx: Receiver<Reply>,
}

impl OpacityTiles {
    pub(super) fn new(ctx: Context, layer: u8) -> Self {
        let processors = std::thread::available_parallelism().map_or(2, |n| n.get());
        let workers = (processors.saturating_sub(1) / 3).clamp(1, MAX_WORKERS_PER_LAYER);
        Self::with_worker_count(ctx, layer, workers)
    }

    pub(super) fn with_worker_count(ctx: Context, layer: u8, workers: usize) -> Self {
        let workers = workers.clamp(1, MAX_WORKERS_PER_LAYER);
        let (tx, rx) = channel();
        let repaint = ctx.clone();
        Self {
            wake: Arc::new(move || repaint.request_repaint()),
            ctx,
            layer,
            cache: HashMap::new(),
            multiply: HashMap::new(),
            content: HashMap::new(),
            content_bytes: 0,
            content_generation: 0,
            generation_version: Arc::new(AtomicUsize::new(0)),
            active: HashMap::new(),
            dirty: HashSet::new(),
            visible: HashSet::new(),
            prefetch: HashSet::new(),
            fading: HashMap::new(),
            used: HashMap::new(),
            retained_previous_tiles: HashSet::new(),
            previous_zoom: None,
            serial: 0,
            touched: 0,
            uploads: 0,
            worker_count: workers,
            pool: rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .thread_name(move |i| format!("map-overlay-{layer}-{i}"))
                .build()
                .ok()
                .map(Arc::new),
            tx,
            rx,
        }
    }

    /// Drops painted textures and bumps the paint generation so in-flight recolours are
    /// discarded. Retained content is kept.
    pub(super) fn invalidate_paint(&mut self) {
        self.cache.clear();
        self.multiply.clear();
        self.fading.clear();
        self.used.clear();
        self.retained_previous_tiles.clear();
        self.previous_zoom = None;
        self.generation_version.fetch_add(1, Ordering::Relaxed);
        self.ctx.request_repaint();
    }

    /// Discards everything derived from source data and cancels running jobs (via their
    /// cancel counters); implies `invalidate_paint`.
    pub(super) fn invalidate_content(&mut self) {
        self.dirty.clear();
        self.content_generation = self.content_generation.wrapping_add(1);
        self.content.clear();
        self.content_bytes = 0;
        self.retained_previous_tiles.clear();
        self.previous_zoom = None;
        for active in self.active.values() {
            active.cancel.fetch_add(1, Ordering::Relaxed);
        }
        self.invalidate_paint();
    }

    /// Refresh progressively arriving source data without clearing the displayed map or
    /// cancelling compatible jobs. Multiple arrivals coalesce in `dirty`; a job already
    /// running may paint once, then rebuild from the newest sources on its next request.
    /// Offscreen sampled content is discarded too, so pan-back cannot reuse old sources.
    pub(super) fn refresh_content(&mut self) {
        self.content.clear();
        self.content_bytes = 0;
        self.dirty.extend(self.cache.keys().copied());
        self.dirty.extend(self.active.keys().copied());
        self.ctx.request_repaint();
    }

    /// Keep the last painted tile while new source data is rendered. An active
    /// compatible job finishes first, then the next request builds fresh content.
    pub(super) fn invalidate_tile_content(&mut self, id: TileId) {
        if let Some(content) = self.content.remove(&id) {
            self.content_bytes = self
                .content_bytes
                .saturating_sub(image_bytes(&content.image));
        }
        if !self.is_wanted(&id) && !self.retained_previous_tiles.contains(&id) {
            // Nothing is showing it, so drop the stale texture rather than flash it when
            // the tile is next panned into view.
            self.cache.remove(&id);
            self.multiply.remove(&id);
            self.fading.remove(&id);
            self.used.remove(&id);
        }
        self.dirty.insert(id);
        self.ctx.request_repaint();
    }

    /// Called every frame with the tiles on screen. Resets the per-frame upload budget.
    ///
    /// On a zoom change the previous zoom's tiles are kept (if any were ready) so the map
    /// shows them until the new level covers the view. Offscreen textures are kept in a
    /// small LRU (see [`OFFSCREEN_TEXTURES`]); running jobs for tiles nobody wants are
    /// cancelled, but recent sampled content stays within the 16 MiB budget.
    pub(super) fn set_visible(&mut self, visible: HashSet<TileId>) {
        self.uploads = 0;
        if self.visible == visible {
            // Lets a finished fade release the previous-zoom fallback.
            self.prune_retained_if_covered();
            return;
        }

        let old_zoom = self.visible.iter().next().map(|t| t.zoom);
        let new_zoom = visible.iter().next().map(|t| t.zoom);

        if let (Some(old_z), Some(new_z)) = (old_zoom, new_zoom) {
            if old_z != new_z {
                // Prefetched tiles belong to the old zoom; the caller supplies new ones.
                self.prefetch.clear();
                let has_cached = self.visible.iter().any(|id| self.cache.contains_key(id));
                if has_cached {
                    let old_fully_cached =
                        self.visible.iter().all(|id| self.cache.contains_key(id));
                    let prev_too_far = self
                        .previous_zoom
                        .is_some_and(|prev| prev.abs_diff(new_z) > 3);
                    if self.retained_previous_tiles.is_empty() || old_fully_cached || prev_too_far {
                        self.previous_zoom = Some(old_z);
                        self.retained_previous_tiles = std::mem::take(&mut self.visible);
                    }
                }
            }
        } else if visible.is_empty() {
            self.retained_previous_tiles.clear();
            self.previous_zoom = None;
        }

        if visible.is_empty() {
            self.content.clear();
            self.content_bytes = 0;
            self.prefetch.clear();
        }

        self.visible = visible;
        self.prefetch.retain(|id| !self.visible.contains(id));
        self.prune_retained_if_covered();
        self.evict_cache();
        // A previous-zoom texture can become visible again before its replacement is
        // ready. Keep its refresh pending while it is retained as a fallback.
        let (visible, prefetch, retained) =
            (&self.visible, &self.prefetch, &self.retained_previous_tiles);
        self.dirty
            .retain(|id| visible.contains(id) || prefetch.contains(id) || retained.contains(id));
        self.cancel_unwanted();
    }

    /// Declares the ring of tiles just outside the view that [`Self::prefetch`] may build.
    /// Call after [`Self::set_visible`] each frame; tiles already visible are ignored.
    pub(super) fn set_prefetch(&mut self, mut prefetch: HashSet<TileId>) {
        prefetch.retain(|id| !self.visible.contains(id));
        if self.visible.is_empty() {
            prefetch.clear();
        }
        if self.prefetch == prefetch {
            return;
        }
        self.prefetch = prefetch;
        self.evict_cache();
        self.cancel_unwanted();
    }

    fn is_wanted(&self, id: &TileId) -> bool {
        self.visible.contains(id) || self.prefetch.contains(id)
    }

    fn cancel_unwanted(&self) {
        for (id, active) in &self.active {
            if !self.is_wanted(id) && !self.retained_previous_tiles.contains(id) {
                active.cancel.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Bounds the painted textures: visible, prefetched, and previous-zoom fallback tiles
    /// always stay; of the rest, stale (dirty) ones are dropped, because they would be shown
    /// wrong on return, and the least recently used beyond [`OFFSCREEN_TEXTURES`] go too.
    fn evict_cache(&mut self) {
        if self.visible.is_empty() {
            self.cache.clear();
        } else {
            let mut offscreen: Vec<(u64, TileId)> = Vec::new();
            let mut stale = Vec::new();
            for id in self.cache.keys() {
                if self.is_wanted(id) || self.retained_previous_tiles.contains(id) {
                    continue;
                }
                if self.dirty.contains(id) {
                    stale.push(*id);
                } else {
                    offscreen.push((self.used.get(id).copied().unwrap_or(0), *id));
                }
            }
            for id in stale {
                self.cache.remove(&id);
            }
            if offscreen.len() > OFFSCREEN_TEXTURES {
                offscreen.sort_unstable_by_key(|(used, _)| *used);
                let excess = offscreen.len() - OFFSCREEN_TEXTURES;
                for (_, id) in offscreen.into_iter().take(excess) {
                    self.cache.remove(&id);
                }
            }
        }
        let cache = &self.cache;
        self.multiply.retain(|id, _| cache.contains_key(id));
        self.fading.retain(|id, _| cache.contains_key(id));
        self.used.retain(|id, _| cache.contains_key(id));
    }

    /// Releases the previous-zoom fallback once every visible tile is painted and has
    /// finished fading in, so the fallback can cross-fade out beneath its replacement.
    pub(super) fn prune_retained_if_covered(&mut self) {
        self.fading.retain(|_, started| started.elapsed() < FADE_IN);
        if self.visible.is_empty() || self.retained_previous_tiles.is_empty() {
            return;
        }
        let settled = self
            .visible
            .iter()
            .all(|id| self.cache.contains_key(id) && !self.fading.contains_key(id));
        if settled {
            self.retained_previous_tiles.clear();
            self.previous_zoom = None;
        }
    }

    /// How opaque `id` should be drawn: 0 when it was just built, rising to 1 over
    /// [`FADE_IN`], and 1 for any tile that did not need building (recoloured, refreshed or
    /// prefetched). Requests repaints while a fade is running.
    pub(super) fn fade(&self, id: &TileId) -> f32 {
        let Some(started) = self.fading.get(id) else {
            return 1.0;
        };
        let elapsed = started.elapsed();
        if elapsed >= FADE_IN {
            return 1.0;
        }
        self.ctx.request_repaint();
        // A trailing frame lets `set_visible` notice the fade has ended.
        self.ctx
            .request_repaint_after(FADE_IN - elapsed + Duration::from_millis(16));
        let t = elapsed.as_secs_f32() / FADE_IN.as_secs_f32();
        t * t * (3.0 - 2.0 * t)
    }

    /// Stores `image` under the 16 MiB budget, evicting least-recently-used tiles. An image
    /// larger than the whole budget is not retained.
    fn retain_content(&mut self, id: TileId, image: Arc<ColorImage>) {
        let bytes = image_bytes(&image);
        if bytes > CONTENT_BYTES {
            return;
        }
        if let Some(old) = self.content.remove(&id) {
            self.content_bytes -= image_bytes(&old.image);
        }
        while self.content_bytes + bytes > CONTENT_BYTES {
            let Some(oldest) = self
                .content
                .iter()
                .min_by_key(|(id, c)| (self.is_wanted(id), c.touched))
                .map(|(id, _)| *id)
            else {
                break;
            };
            if let Some(old) = self.content.remove(&oldest) {
                self.content_bytes -= image_bytes(&old.image);
            }
        }
        self.touched = self.touched.wrapping_add(1);
        self.content_bytes += bytes;
        self.content.insert(
            id,
            Content {
                image,
                touched: self.touched,
            },
        );
    }

    /// Drains finished jobs, at most four texture uploads per frame (reset in `set_visible`)
    /// so a burst of completions cannot stall the UI thread. Stale replies are dropped.
    fn poll(&mut self) {
        while self.uploads < UPLOADS_PER_FRAME {
            let Ok(reply) = self.rx.try_recv() else { break };
            if self
                .active
                .get(&reply.id)
                .is_none_or(|a| a.serial != reply.serial)
            {
                continue;
            }
            let active = self.active.remove(&reply.id).expect("matched active job");
            let on_screen = self.visible.contains(&reply.id);
            if active.cancel.load(Ordering::Relaxed) != 0
                || reply.content_generation != self.content_generation
                || !(on_screen || self.prefetch.contains(&reply.id))
            {
                continue;
            }
            if !self.dirty.contains(&reply.id)
                && let Some(content) = reply.content
            {
                self.retain_content(reply.id, content);
            }
            // A prefetched tile only takes an upload slot the visible tiles can spare. Its
            // content is already retained, so showing it later costs just a recolour.
            let upload_allowed = on_screen || self.uploads + 1 < UPLOADS_PER_FRAME;
            if upload_allowed
                && reply.paint_generation == self.generation_version.load(Ordering::Relaxed)
                && let Some((image, multiply)) = reply.painted
            {
                self.multiply.insert(reply.id, (reply.serial, multiply));
                let texture = self.ctx.load_texture(
                    format!(
                        "overlay_{}_{}_{}_{}",
                        self.layer, reply.id.x, reply.id.y, reply.id.zoom
                    ),
                    image,
                    Default::default(),
                );
                let replaced = self.cache.insert(reply.id, Tile::Raster(texture)).is_some();
                self.touched = self.touched.wrapping_add(1);
                self.used.insert(reply.id, self.touched);
                if active.fresh && on_screen && !replaced {
                    self.fading.insert(reply.id, Instant::now());
                }
                self.uploads += 1;
                self.prune_retained_if_covered();
            }
            // Includes canceled/stale paint jobs: another frame must admit
            // the current recolor after the content-only reply is retained.
            self.ctx.request_repaint();
        }
    }

    pub(super) fn get_tile(&self, id: &TileId) -> Option<&Tile> {
        self.cache.get(id)
    }

    pub(super) fn painted_rgba(&self, id: TileId) -> Option<Arc<[u8]>> {
        self.multiply.get(&id).map(|(_, pixels)| pixels.clone())
    }

    pub(super) fn has_content(&self, id: &TileId) -> bool {
        self.content.contains_key(id)
    }

    pub(super) fn previous_zoom(&self) -> Option<u8> {
        self.previous_zoom
    }

    /// Paint retained content while new source work is pending. This may admit
    /// recoloring, but never invokes a sampler or starts a content rebuild.
    pub(super) fn at_cached(&mut self, id: TileId, alpha: u8) -> Option<TilePiece> {
        self.poll();
        if self.content.contains_key(&id) && !self.dirty.contains(&id) {
            self.at(id, alpha, |_, _| None)
        } else {
            self.cache.get(&id).map(|tile| {
                TilePiece::new(
                    tile.clone(),
                    egui::Rect::from_min_max(egui::pos2(0., 0.), egui::pos2(1., 1.)),
                )
            })
        }
    }

    /// Returns the ready tile for `id` (possibly stale while a refresh runs) and, if it
    /// is visible and a worker slot is free, starts building or recolouring it.
    ///
    /// `build(version, expected)` samples and shades the tile at full opacity on a worker;
    /// it is skipped when retained content exists. `alpha` is the opacity byte applied by
    /// `recolor`. UI thread only; never blocks.
    pub(super) fn at(
        &mut self,
        id: TileId,
        alpha: u8,
        build: impl FnOnce(Arc<AtomicUsize>, usize) -> Option<ColorImage> + Send + 'static,
    ) -> Option<TilePiece> {
        self.poll();
        let cached = self.cache.get(&id).map(|tile| {
            TilePiece::new(
                tile.clone(),
                egui::Rect::from_min_max(egui::pos2(0., 0.), egui::pos2(1., 1.)),
            )
        });
        self.touched = self.touched.wrapping_add(1);
        if let Some(content) = self.content.get_mut(&id) {
            content.touched = self.touched;
        }
        if cached.is_some() {
            self.used.insert(id, self.touched);
        }
        if cached.is_some() && !self.dirty.contains(&id) {
            return cached;
        }
        if !self.visible.contains(&id)
            || self.active.contains_key(&id)
            || self.active.len() >= self.worker_count
        {
            return cached;
        }
        self.start_job(id, alpha, build);
        cached
    }

    /// Whether [`Self::prefetch`] would build `id` right now. Lets callers skip assembling
    /// the build closure for the many ring tiles that need nothing.
    pub(super) fn wants_prefetch(&self, id: &TileId) -> bool {
        self.prefetch.contains(id)
            && !self.active.contains_key(id)
            && !(self.cache.contains_key(id) && !self.dirty.contains(id))
            && self.active.len() < self.prefetch_slots()
    }

    /// Builds a ring tile ahead of need. Visible tiles keep priority: prefetching leaves one
    /// worker free (or runs only when idle on a single-worker pool).
    pub(super) fn prefetch(
        &mut self,
        id: TileId,
        alpha: u8,
        build: impl FnOnce(Arc<AtomicUsize>, usize) -> Option<ColorImage> + Send + 'static,
    ) {
        self.poll();
        if self.wants_prefetch(&id) {
            self.start_job(id, alpha, build);
        }
    }

    fn prefetch_slots(&self) -> usize {
        self.worker_count.saturating_sub(1).max(1)
    }

    fn start_job(
        &mut self,
        id: TileId,
        alpha: u8,
        build: impl FnOnce(Arc<AtomicUsize>, usize) -> Option<ColorImage> + Send + 'static,
    ) {
        self.dirty.remove(&id);
        self.serial = NEXT_SERIAL.fetch_add(1, Ordering::Relaxed);
        let serial = self.serial;
        self.touched = self.touched.wrapping_add(1);
        let retained = self.content.get_mut(&id).map(|content| {
            content.touched = self.touched;
            content.image.clone()
        });
        let content_generation = self.content_generation;
        let paint_version = self.generation_version.clone();
        let paint_generation = paint_version.load(Ordering::Relaxed);
        let cancel = Arc::new(AtomicUsize::new(0));
        self.active.insert(
            id,
            Active {
                serial,
                cancel: cancel.clone(),
                fresh: retained.is_none(),
            },
        );
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        let render = move || {
            let content = if let Some(content) = retained {
                drop(build);
                Some(content)
            } else if cancel.load(Ordering::Relaxed) == 0 {
                build(cancel.clone(), 0).map(Arc::new)
            } else {
                drop(build);
                None
            };
            let painted = content
                .as_ref()
                .and_then(|image| recolor(image, alpha, &cancel, &paint_version, paint_generation));
            // Build captures and temporary sources are gone before completion
            // can be acknowledged or its repaint callback can block.
            let _ = tx.send(Reply {
                id,
                serial,
                content_generation,
                paint_generation,
                content,
                painted,
            });
            wake();
        };
        if let Some(pool) = &self.pool {
            pool.spawn(render);
        } else {
            rayon::spawn(render);
        }
    }

    pub(super) fn multiply_callback(
        &self,
        id: TileId,
        rect: egui::Rect,
        opacity: f32,
    ) -> Option<egui::PaintCallback> {
        self.multiply_callback_uv(
            id,
            rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            opacity,
        )
    }

    /// `opacity` scales the tile's alpha, the Multiply-blend counterpart of a tint.
    pub(super) fn multiply_callback_uv(
        &self,
        id: TileId,
        rect: egui::Rect,
        uv: egui::Rect,
        opacity: f32,
    ) -> Option<egui::PaintCallback> {
        let (revision, bytes) = self.multiply.get(&id)?;
        Some(super::blend::callback_with_uv(
            self.layer,
            id,
            *revision,
            bytes.clone(),
            rect,
            uv,
            opacity,
        ))
    }
}

impl Drop for OpacityTiles {
    fn drop(&mut self) {
        for active in self.active.values() {
            active.cancel.fetch_add(1, Ordering::Relaxed);
        }
        self.generation_version.fetch_add(1, Ordering::Relaxed);
    }
}

/// Memory held by an image, by allocated capacity (what the 16 MiB budget counts).
fn image_bytes(image: &ColorImage) -> usize {
    image.pixels.capacity() * std::mem::size_of::<Color32>()
}

/// Content stores straight RGB, with validity or shoreline coverage in alpha;
/// recoloring applies user opacity and premultiplication together.
///
/// Returns the egui image plus straight-RGBA bytes for the multiply blend, or `None` if
/// `cancel` was raised or `paint_version` moved off `expected` (checked every 8192 pixels).
/// Partial alpha (shoreline coverage) is scaled by the opacity with rounding.
pub(super) fn recolor(
    content: &ColorImage,
    alpha: u8,
    cancel: &AtomicUsize,
    paint_version: &AtomicUsize,
    expected: usize,
) -> Option<(ColorImage, Arc<[u8]>)> {
    let mut pixels = Vec::with_capacity(content.pixels.len());
    let mut multiply = Vec::with_capacity(content.pixels.len() * 4);
    for chunk in content.pixels.chunks(8192) {
        if cancel.load(Ordering::Relaxed) != 0 || paint_version.load(Ordering::Relaxed) != expected
        {
            return None;
        }
        for pixel in chunk {
            let color = if pixel.a() == 0 {
                Color32::TRANSPARENT
            } else if pixel.a() == 255 {
                Color32::from_rgba_unmultiplied(pixel.r(), pixel.g(), pixel.b(), alpha)
            } else {
                let scaled_a = ((alpha as u16 * pixel.a() as u16 + 127) / 255) as u8;
                if scaled_a == 0 {
                    Color32::TRANSPARENT
                } else {
                    Color32::from_rgba_unmultiplied(pixel.r(), pixel.g(), pixel.b(), scaled_a)
                }
            };
            multiply.extend_from_slice(&color.to_srgba_unmultiplied());
            pixels.push(color);
        }
    }
    Some((
        ColorImage {
            size: content.size,
            source_size: content.source_size,
            pixels,
        },
        multiply.into(),
    ))
}

#[cfg(test)]
impl OpacityTiles {
    pub(super) fn queue_test_image(&mut self, id: TileId, image: ColorImage) {
        self.visible.insert(id);
        self.serial = NEXT_SERIAL.fetch_add(1, Ordering::Relaxed);
        self.active.insert(
            id,
            Active {
                serial: self.serial,
                cancel: Arc::new(AtomicUsize::new(0)),
                fresh: true,
            },
        );
        self.tx
            .send(Reply {
                id,
                serial: self.serial,
                content_generation: self.content_generation,
                paint_generation: self.generation_version.load(Ordering::Relaxed),
                content: Some(Arc::new(image.clone())),
                painted: Some((image.clone(), super::blend::unmultiplied_rgba(&image))),
            })
            .unwrap();
    }
    pub(super) fn poll_test_tile(&mut self, id: TileId) -> bool {
        self.poll();
        self.cache.contains_key(&id)
    }
    pub(super) fn test_pixels(&self, id: TileId) -> Option<Arc<[u8]>> {
        self.multiply.get(&id).map(|(_, p)| p.clone())
    }
}
#[cfg(test)]
#[path = "opacity_tiles/tests.rs"]
mod tests;
