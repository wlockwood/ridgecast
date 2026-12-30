//! Shared on-disk basemap cache and bounded, independent imagery workers.

use super::camera::SceneFrame;
use super::render::SceneTexture;
use super::terrain::{MAX_IMAGERY_SUBDIVISION, TerrainCache, TerrainTile, TileKey};
use crate::basemap::{
    BaseMap,
    cache::TileCache,
    interactive::{Load, RasterLoader},
};
use crate::engine::{
    disk_cache::{CacheCategory, clear_revision},
    download_tracker::{self, DownloadControlState},
};
use lru::LruCache;
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const MAX_IN_FLIGHT: usize = 8;
const MAX_NETWORK_IN_FLIGHT: usize = 2;
const IMAGE_MEMORY_TILES: NonZeroUsize = NonZeroUsize::new(192).unwrap();
const MAX_DONOR_LEVELS: u8 = 4;
const CACHE_MISS_RETRY: Duration = Duration::from_secs(10);
const MAX_PATCHES: usize = 128;
// Negative entries are tiny. Keep a full view's detail and ancestor misses
// so the last disk lookup cannot evict the first and restart the whole scan.
const MISS_CAPACITY: NonZeroUsize =
    NonZeroUsize::new(MAX_PATCHES * (MAX_DONOR_LEVELS as usize + 1)).unwrap();
const TARGET_TILE_PIXELS: f32 = 288.0;

#[derive(Clone)]
pub(crate) struct ImageryTile {
    pub texture: Arc<SceneTexture>,
    pub uv_transform: [f32; 4],
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ImageryStatus {
    pub ready: usize,
    pub missing: usize,
    pub pending: usize,
    pub fallback: usize,
}

pub(crate) struct ImageryPatch {
    pub terrain: usize,
    pub key: TileKey,
    screen: egui::Rect,
}

struct PatchPlan {
    base: BaseMap,
    frame: SceneFrame,
    terrain_generation: u64,
    patches: Arc<[ImageryPatch]>,
}

pub(super) fn plan_patches(
    base: BaseMap,
    terrain: &[Arc<TerrainTile>],
    frame: &SceneFrame,
) -> Vec<ImageryPatch> {
    let patch = |terrain_index: usize, key| ImageryPatch {
        terrain: terrain_index,
        key,
        screen: if base == BaseMap::None {
            egui::Rect::NOTHING
        } else {
            terrain[terrain_index].patch_screen_bounds(key, frame)
        },
    };
    let mut patches: Vec<_> = terrain
        .iter()
        .enumerate()
        .filter(|(_, tile)| tile.in_view(frame))
        .map(|(i, tile)| patch(i, tile.key))
        .collect();
    if base == BaseMap::None {
        return patches;
    }
    let span = |patch: &ImageryPatch| patch.screen.size().max_elem() * frame.pixels_per_point();
    while patches.len() + 3 <= MAX_PATCHES {
        let Some(i) = patches
            .iter()
            .enumerate()
            .filter(|(_, patch)| {
                patch.screen.is_positive()
                    && patch.key.zoom < base.max_zoom()
                    && patch.key.zoom - terrain[patch.terrain].key.zoom < MAX_IMAGERY_SUBDIVISION
                    && span(patch) > TARGET_TILE_PIXELS
            })
            .max_by(|(_, a), (_, b)| span(a).total_cmp(&span(b)))
            .map(|(i, _)| i)
        else {
            break;
        };
        let parent = patches.swap_remove(i);
        patches.extend(parent.key.children().map(|key| patch(parent.terrain, key)));
    }
    let distance = |patch: &ImageryPatch| {
        if patch.screen.is_positive() {
            let focus = frame.rect.center();
            focus.distance_sq(focus.clamp(patch.screen.min, patch.screen.max))
        } else {
            f32::INFINITY
        }
    };
    patches.sort_by(|a, b| {
        distance(a)
            .total_cmp(&distance(b))
            .then_with(|| a.key.cmp(&b.key))
    });
    patches
}

#[derive(PartialEq, Eq)]
struct ImagerySource {
    base: BaseMap,
    path: PathBuf,
    cache_revision: u64,
}

struct ImageryRequest {
    source: Arc<ImagerySource>,
    key: TileKey,
    generation: usize,
    download_generation: u64,
    allow_network: bool,
}

impl ImageryRequest {
    fn current(&self, generation: &AtomicUsize) -> bool {
        generation.load(Ordering::Acquire) == self.generation
            && clear_revision(CacheCategory::MapTiles) == self.source.cache_revision
    }

    fn network_allowed(&self, generation: &AtomicUsize) -> bool {
        self.allow_network
            && self.current(generation)
            && download_tracker::control_state() == DownloadControlState::Running
            && download_tracker::is_cancel_generation_current(self.download_generation)
    }
}

enum ImageryReply {
    Ready(Arc<SceneTexture>),
    Missing(Duration),
    Canceled,
}

/// Pack a few filtered levels on the loader thread. The basemap cache
/// supplies 256px square tiles. RF masks never pass through this filter.
pub(super) fn imagery_texture(image: image::RgbaImage) -> SceneTexture {
    let size = [image.width(), image.height()];
    let mut rgba = image.into_raw();
    let mut levels = 1;
    if size == [256, 256] && rgba.len() == 256 * 256 * 4 {
        rgba.reserve_exact(rgba.len() / 3);
        let mut start = 0;
        for width in [256, 128, 64] {
            let end = rgba.len();
            for y in (0..width).step_by(2) {
                for x in (0..width).step_by(2) {
                    let a = start + (y * width + x) * 4;
                    let b = a + width * 4;
                    let pixels = [a, a + 4, b, b + 4];
                    // Weight straight RGB by opacity so transparent borders
                    // cannot darken the distant coastline.
                    let alpha: u32 = pixels.iter().map(|i| u32::from(rgba[i + 3])).sum();
                    for channel in 0..3 {
                        let sum: u32 = pixels
                            .iter()
                            .map(|i| u32::from(rgba[i + channel]) * u32::from(rgba[i + 3]))
                            .sum();
                        rgba.push(((sum + alpha / 2) / alpha.max(1)) as u8);
                    }
                    rgba.push(((alpha + 2) / 4) as u8);
                }
            }
            start = end;
            levels += 1;
        }
    }
    SceneTexture {
        size,
        rgba: rgba.into(),
        levels,
    }
}

struct ImageryWorker {
    disk_requests: mpsc::SyncSender<ImageryRequest>,
    network_requests: mpsc::SyncSender<ImageryRequest>,
    replies: mpsc::Receiver<(ImageryRequest, ImageryReply)>,
}

impl ImageryWorker {
    fn start(generation: Arc<AtomicUsize>, ctx: egui::Context) -> Self {
        let (disk_requests, disk_work) = mpsc::sync_channel::<ImageryRequest>(MAX_IN_FLIGHT);
        let (network_requests, network_work) =
            mpsc::sync_channel::<ImageryRequest>(MAX_NETWORK_IN_FLIGHT);
        let (results, replies) = mpsc::channel();
        for work in [disk_work, network_work] {
            Self::run(work, results.clone(), Arc::clone(&generation), ctx.clone());
        }
        Self {
            disk_requests,
            network_requests,
            replies,
        }
    }

    fn run(
        work: mpsc::Receiver<ImageryRequest>,
        results: mpsc::Sender<(ImageryRequest, ImageryReply)>,
        generation: Arc<AtomicUsize>,
        ctx: egui::Context,
    ) {
        std::thread::spawn(move || {
            let mut source = None;
            let mut cache = None;
            let mut online = None;
            for request in work {
                let reply = if request.current(&generation) {
                    if source.as_ref() != Some(&request.source) {
                        cache = TileCache::new(&request.source.path, request.source.base);
                        online = None;
                        source = Some(Arc::clone(&request.source));
                    }
                    let current = || request.network_allowed(&generation);
                    let id = request.key.into();
                    let mut image = None;
                    let mut retry = CACHE_MISS_RETRY;
                    if current() {
                        if online.is_none() {
                            online = RasterLoader::new(&request.source.path, request.source.base);
                        }
                        if let Some(loader) = &online {
                            match loader.fetch(id, current) {
                                Load::Image(rgba) => image = Some(rgba),
                                Load::Retry(delay) => retry = delay,
                                Load::Canceled => {}
                            }
                        }
                    }
                    image =
                        image.or_else(|| cache.as_ref()?.image(crate::map::tiles::tile_key(id)));
                    if !request.current(&generation) {
                        ImageryReply::Canceled
                    } else if let Some(image) = image {
                        ImageryReply::Ready(Arc::new(imagery_texture(image)))
                    } else {
                        ImageryReply::Missing(retry)
                    }
                } else {
                    ImageryReply::Canceled
                };
                if results.send((request, reply)).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
    }
}

#[derive(Clone, Copy)]
struct Miss {
    retry: Instant,
    checked_online: bool,
}

pub(crate) struct ImageryCache {
    source: Option<Arc<ImagerySource>>,
    worker: Option<ImageryWorker>,
    generation: Arc<AtomicUsize>,
    download_generation: u64,
    control: Option<DownloadControlState>,
    canceled_view: bool,
    desired: Vec<TileKey>,
    ready: LruCache<TileKey, Arc<SceneTexture>>,
    misses: LruCache<TileKey, Miss>,
    next_retry: Option<TileKey>,
    pending: HashMap<TileKey, bool>,
    status: ImageryStatus,
    patch_plan: Option<PatchPlan>,
}

impl Default for ImageryCache {
    fn default() -> Self {
        Self {
            source: None,
            worker: None,
            generation: Arc::new(AtomicUsize::new(0)),
            download_generation: download_tracker::cancel_all_generation(),
            control: None,
            canceled_view: false,
            desired: Vec::new(),
            ready: LruCache::new(IMAGE_MEMORY_TILES),
            misses: LruCache::new(MISS_CAPACITY),
            next_retry: None,
            pending: HashMap::new(),
            status: ImageryStatus::default(),
            patch_plan: None,
        }
    }
}

impl ImageryCache {
    pub(crate) fn reset(&mut self) {
        self.cancel_pending();
        self.source = None;
        self.desired.clear();
        self.ready.clear();
        self.misses.clear();
        self.status = ImageryStatus::default();
        self.patch_plan = None;
        self.canceled_view = false;
    }

    fn cancel_pending(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.pending.clear();
        self.next_retry = None;
    }

    pub(crate) fn update(
        &mut self,
        base: BaseMap,
        cache_root: &Path,
        offline: bool,
        terrain: &TerrainCache,
        frame: &SceneFrame,
        ctx: &egui::Context,
    ) -> Arc<[ImageryPatch]> {
        let terrain_generation = terrain.generation();
        let patches = if let Some(plan) = &self.patch_plan
            && plan.base == base
            && plan.terrain_generation == terrain_generation
            && plan.frame == *frame
        {
            Arc::clone(&plan.patches)
        } else {
            let patches: Arc<[_]> = plan_patches(base, terrain.tiles(), frame).into();
            self.patch_plan = Some(PatchPlan {
                base,
                frame: frame.clone(),
                terrain_generation,
                patches: Arc::clone(&patches),
            });
            patches
        };
        self.update_keys(
            base,
            cache_root,
            offline,
            patches
                .iter()
                .filter(|patch| patch.screen.is_positive())
                .map(|patch| patch.key)
                .collect(),
            ctx,
        );
        patches
    }

    fn update_keys(
        &mut self,
        base: BaseMap,
        cache_root: &Path,
        offline: bool,
        requested: Vec<TileKey>,
        ctx: &egui::Context,
    ) {
        let cache_revision = clear_revision(CacheCategory::MapTiles);
        if self.source.as_ref().is_none_or(|source| {
            source.base != base
                || source.path != cache_root
                || source.cache_revision != cache_revision
        }) {
            self.reset();
            self.source = Some(Arc::new(ImagerySource {
                base,
                path: cache_root.to_owned(),
                cache_revision,
            }));
        }
        if base == BaseMap::None {
            return;
        }

        let control = if offline {
            DownloadControlState::Offline
        } else {
            download_tracker::control_state()
        };
        let download_generation = download_tracker::cancel_all_generation();
        if self.control != Some(control) {
            self.cancel_pending();
            self.control = Some(control);
            self.canceled_view = false;
            self.misses.clear();
        }
        if self.download_generation != download_generation {
            self.cancel_pending();
            self.download_generation = download_generation;
            self.canceled_view = true;
        }
        let same_coverage = self.desired == requested;
        if !same_coverage {
            self.desired = requested;
            self.canceled_view = false;
        }

        let generation = self.generation.load(Ordering::Acquire);
        let worker = self
            .worker
            .get_or_insert_with(|| ImageryWorker::start(Arc::clone(&self.generation), ctx.clone()));
        let mut received_reply = false;
        for (request, reply) in worker.replies.try_iter() {
            if request.generation != generation {
                continue;
            }
            received_reply = true;
            self.pending.remove(&request.key);
            match reply {
                ImageryReply::Ready(image) => {
                    self.ready.put(request.key, image);
                    self.misses.pop(&request.key);
                }
                ImageryReply::Missing(delay) => {
                    self.misses.put(
                        request.key,
                        Miss {
                            retry: Instant::now() + delay,
                            checked_online: request.allow_network,
                        },
                    );
                }
                ImageryReply::Canceled => {}
            }
        }

        let now = Instant::now();
        if same_coverage && !received_reply {
            if self.pending.len() == MAX_IN_FLIGHT
                || (self.pending.is_empty()
                    && self.status.ready == self.desired.len()
                    && self.status.fallback == 0)
            {
                return;
            }
            if let Some(miss) = self.next_retry.and_then(|key| self.misses.peek(&key))
                && miss.retry > now
            {
                ctx.request_repaint_after(miss.retry - now);
                return;
            }
        }

        let online = control == DownloadControlState::Running && !self.canceled_view;
        let mut candidates = BTreeMap::<TileKey, (usize, usize)>::new();
        for (index, &key) in self.desired.iter().enumerate() {
            for (level, candidate) in donors(key, base).enumerate() {
                let priority = (level, index);
                candidates
                    .entry(candidate)
                    .and_modify(|rank| *rank = (*rank).min(priority))
                    .or_insert(priority);
                if self.ready.get(&candidate).is_some() {
                    break;
                }
            }
        }
        let mut candidates: Vec<_> = candidates.into_iter().collect();
        candidates.sort_unstable_by_key(|(key, priority)| (*priority, *key));
        let Some(source) = &self.source else { return };
        let mut earliest = None;
        let mut network_pending = self.pending.values().filter(|online| **online).count();
        for (key, (level, _)) in candidates {
            let allow_network = online && level == 0;
            if self.ready.contains(&key) || self.pending.contains_key(&key) {
                continue;
            }
            if let Some(miss) = self.misses.get(&key)
                && (miss.checked_online || !allow_network)
                && miss.retry > now
            {
                if earliest.is_none_or(|(deadline, _)| miss.retry < deadline) {
                    earliest = Some((miss.retry, key));
                }
                continue;
            }
            if self.pending.len() >= MAX_IN_FLIGHT {
                break;
            }
            let requests = if allow_network {
                if network_pending >= MAX_NETWORK_IN_FLIGHT {
                    continue;
                }
                &worker.network_requests
            } else {
                &worker.disk_requests
            };
            if requests
                .try_send(ImageryRequest {
                    source: Arc::clone(source),
                    key,
                    generation,
                    download_generation,
                    allow_network,
                })
                .is_ok()
            {
                self.pending.insert(key, allow_network);
                network_pending += usize::from(allow_network);
            }
        }

        self.next_retry = earliest.map(|(deadline, key)| {
            ctx.request_repaint_after(deadline - now);
            key
        });
        let mut ready = 0;
        let mut fallback = 0;
        for &key in &self.desired {
            if let Some(found) = self.donor(key) {
                ready += 1;
                fallback += usize::from(found.zoom < key.zoom.min(base.max_zoom()));
            }
        }
        let unresolved = self.desired.len().saturating_sub(ready);
        self.status = ImageryStatus {
            ready,
            missing: if self.pending.is_empty() {
                unresolved
            } else {
                0
            },
            pending: if self.pending.is_empty() {
                0
            } else {
                unresolved
            },
            fallback,
        };
    }

    fn donor(&self, patch: TileKey) -> Option<TileKey> {
        donors(patch, self.source.as_ref()?.base).find(|key| self.ready.contains(key))
    }

    pub(crate) fn lookup(&self, terrain: TileKey, patch: TileKey) -> Option<ImageryTile> {
        // A donor may be finer or coarser than the mesh. Coverage still uses the original mesh UVs.
        let donor = self.donor(patch).or_else(|| self.donor(terrain))?;
        let texture = Arc::clone(self.ready.peek(&donor)?);
        let scale = 2_f64.powi(i32::from(donor.zoom) - i32::from(terrain.zoom));
        let x = f64::from(terrain.x) * scale - f64::from(donor.x);
        let y = f64::from(terrain.y) * scale - f64::from(donor.y);
        Some(ImageryTile {
            texture,
            uv_transform: [scale as f32, scale as f32, x as f32, y as f32],
        })
    }

    pub(crate) fn status(&self) -> ImageryStatus {
        self.status
    }
}

fn donors(key: TileKey, base: BaseMap) -> impl Iterator<Item = TileKey> {
    let zoom = key.zoom.min(base.max_zoom());
    (zoom.saturating_sub(MAX_DONOR_LEVELS)..=zoom)
        .rev()
        .map(move |zoom| {
            let shift = key.zoom - zoom;
            TileKey {
                zoom,
                x: key.x >> shift,
                y: key.y >> shift,
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xyz_donors_keep_the_correct_quadrant_and_provider_zoom() {
        let key = TileKey {
            zoom: 18,
            x: 2221,
            y: 1520,
        };
        let mut cache = ImageryCache {
            source: Some(Arc::new(ImagerySource {
                base: BaseMap::Topographic,
                path: PathBuf::new(),
                cache_revision: 0,
            })),
            ..ImageryCache::default()
        };
        let parent = donors(key, BaseMap::Topographic).next().unwrap();
        assert_eq!(
            parent,
            TileKey {
                zoom: 17,
                x: 1110,
                y: 760
            }
        );
        let texture = Arc::new(SceneTexture {
            levels: 1,
            size: [1, 1],
            rgba: Arc::from([255; 4]),
        });
        cache.ready.put(parent, Arc::clone(&texture));
        let found = cache.lookup(key, key).unwrap();
        assert!(
            (found
                .uv_transform
                .into_iter()
                .zip([0.5, 0.5, 0.5, 0.0])
                .all(|(a, b)| a == b))
        );
        assert!(Arc::ptr_eq(&found.texture, &texture));
    }

    #[test]
    fn offline_view_exhausts_all_ancestor_lookups_once() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut cache = ImageryCache::default();
        let keys: Vec<_> = (1..=16)
            .flat_map(|x| (1..=8).map(move |y| TileKey { zoom: 10, x, y }))
            .collect();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cache.update_keys(BaseMap::Road, dir.path(), true, keys.clone(), &ctx);
            if cache.status().missing == keys.len() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "repeated lookups for missing imagery never settled"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(cache.pending.is_empty());
    }

    #[test]
    fn filtered_levels_do_not_bleed_transparent_pixels_into_color() {
        let image = image::RgbaImage::from_fn(256, 256, |x, y| {
            image::Rgba(if (x + y) % 2 == 0 {
                [250, 120, 70, 255]
            } else {
                [0, 0, 0, 0]
            })
        });
        let texture = imagery_texture(image);
        assert_eq!(
            &texture.rgba[texture.rgba.len() - 4..],
            &[250, 120, 70, 128]
        );
    }

    #[test]
    fn offline_mesh_replaces_an_overview_with_a_cached_detail_tile() {
        use http_cache::{CACacheManager, CacheManager, HttpResponse, HttpVersion};

        let dir = tempfile::tempdir().unwrap();
        let source = BaseMap::Topographic;
        let child = TileKey {
            zoom: 9,
            x: 71,
            y: 132,
        };
        let parent = TileKey {
            zoom: 8,
            x: 35,
            y: 66,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let store = CACacheManager::new(dir.path().join(source.cache_name().unwrap()), false);
        let put = |key: TileKey, color| {
            let mut png = std::io::Cursor::new(Vec::new());
            image::RgbaImage::from_pixel(256, 256, image::Rgba(color))
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            let url = source.tile_url(key.zoom.into(), key.x.into(), key.y.into());
            let headers = http::HeaderMap::from_iter([(
                http::header::CACHE_CONTROL,
                http::HeaderValue::from_static("public, max-age=600"),
            )]);
            let response = HttpResponse {
                body: png.into_inner(),
                headers: (&headers).into(),
                status: 200,
                url: url.parse().unwrap(),
                version: HttpVersion::Http11,
                metadata: None,
            };
            let request = http::Request::get(&url).body(()).unwrap();
            let policy =
                http_cache_semantics::CachePolicy::new(&request, &response.parts().unwrap());
            runtime
                .block_on(store.put(format!("GET:{url}"), response, policy))
                .unwrap();
        };
        put(parent, [18, 53, 129, 255]);

        let mut cache = ImageryCache::default();
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            cache.update_keys(source, dir.path(), true, vec![child], &ctx);
            if let Some(image) = cache.lookup(parent, child) {
                assert_eq!(image.texture.size, [256, 256]);
                assert_eq!(&image.texture.rgba[..4], &[18, 53, 129, 255]);
                assert_eq!(image.uv_transform, [1.0, 1.0, 0.0, 0.0]);
                assert_eq!(cache.status().fallback, 1);
                assert!(cache.pending.values().all(|online| !online));
                break;
            }
            assert!(Instant::now() < deadline, "cold offline tile never arrived");
            std::thread::sleep(Duration::from_millis(10));
        }
        put(child, [228, 41, 86, 255]);
        cache.misses.get_mut(&child).unwrap().retry = Instant::now();
        loop {
            cache.update_keys(source, dir.path(), true, vec![child], &ctx);
            if cache.status().fallback == 0 {
                let image = cache.lookup(parent, child).unwrap();
                assert_eq!(&image.texture.rgba[..4], &[228, 41, 86, 255]);
                assert_eq!(
                    image.texture.rgba.get(256 * 256 * 4..256 * 256 * 4 + 4),
                    Some([228, 41, 86, 255].as_slice()),
                    "distant terrain needs a filtered overview"
                );
                assert_eq!(image.uv_transform, [2.0, 2.0, -1.0, 0.0]);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "cached detail did not replace the overview"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
