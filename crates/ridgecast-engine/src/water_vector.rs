//! Regional OSM water polygons, acquired and decoded away from the UI thread.
//!
//! A valid empty source tile is authoritative land. Missing or insufficiently
//! detailed data returns `None`, preserving the renderer's existing fallback.

mod decode;
mod geometry;
mod source;
pub(crate) mod task;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_utils;
#[cfg(test)]
mod tests;

use crate::engine::disk_cache::{self, CacheCategory};
use crate::engine::download_tracker::{self, DownloadControlState, DownloadTrigger};
use crate::engine::terrain::RasterBounds;
use crate::slippy::TileId;
use geometry::VectorTile;
use sha2::{Digest, Sha256};
use source::Source;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Budget for decoded geometry held in memory, in `VectorTile::bytes` units.
const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
/// Cap on decoded tiles in memory, on planning-area tile counts, and on recorded failures.
const ENTRY_LIMIT: usize = 4096;
/// Cap on tiles waiting for a worker; the queue is rebuilt in priority order on each fill.
const QUEUE_LIMIT: usize = 64;
/// Lowest display zoom that uses vector water; coarser views use the bundled global mask.
const OVERVIEW_ZOOM: u8 = 6;

/// A decoded tile is identified by its source `namespace` (one published data revision) as well
/// as its position, so tiles from a superseded revision never pass as current.
#[derive(Clone, Hash, PartialEq, Eq)]
struct Key {
    namespace: String,
    tile: TileId,
}

struct MemoryEntry {
    tile: Arc<VectorTile>,
    touched: u64,
}

struct Failure {
    attempts: u32,
    retry: Instant,
}

#[derive(Clone, Copy)]
enum CancellationReason {
    Stopped,
    CancelAll,
    CacheCleared,
    SourceChanged,
    NoLongerDesired,
    StateUnavailable,
}

#[derive(Default)]
struct CancellationDiagnostics {
    counts: [u64; 6],
    last_report: Option<Instant>,
}

impl CancellationDiagnostics {
    fn record(&mut self, reason: CancellationReason, now: Instant) -> Option<String> {
        self.counts[reason as usize] = self.counts[reason as usize].saturating_add(1);
        // Viewport churn is routine: include it in other reports, but never let
        // it trigger a report or consume the reporting interval itself.
        if matches!(reason, CancellationReason::NoLongerDesired) {
            return None;
        }
        if self
            .last_report
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(30))
        {
            return None;
        }
        self.last_report = Some(now);
        let [
            stopped,
            cancel_all,
            cache_cleared,
            source_changed,
            no_longer_desired,
            state_unavailable,
        ] = std::mem::take(&mut self.counts);
        Some(format!(
            "Vector water acquisition cancellations (expected control flow; counts since previous report): stopped={stopped}, cancel_all={cancel_all}, cache_cleared={cache_cleared}, source_changed={source_changed}, no_longer_desired={no_longer_desired}, state_unavailable={state_unavailable}"
        ))
    }
}

/// Shared mutable state behind `Runtime::state`. The UI thread only `try_lock`s it; workers hold
/// the lock briefly and never across network or disk I/O.
struct State {
    /// Current source revision, and the one it replaced (used only as a display fallback).
    source: Option<Arc<Source>>,
    previous: Option<Arc<Source>>,
    memory: HashMap<Key, MemoryEntry>,
    /// Keys already loaded this session, so evicted-but-visible tiles are not refetched in a loop.
    materialized: HashSet<Key>,
    /// Sum of `bytes` over `memory`, kept in step by `insert` and cache clears.
    bytes: usize,
    /// Monotonic LRU counter stamped into `MemoryEntry::touched`.
    clock: u64,
    /// Display tiles on screen, and the planning area's source tiles (`area_bounds` -> `area`).
    visible: HashSet<TileId>,
    area: Vec<TileId>,
    area_bounds: Option<RasterBounds>,
    /// Source tiles worth holding: those covering `visible` plus `area`.
    desired: HashSet<TileId>,
    queue: VecDeque<TileId>,
    /// Tiles a worker is currently acquiring.
    active: HashSet<TileId>,
    failures: HashMap<Key, Failure>,
    /// Download-tracker cancel generation and control state last seen by `sync_control`.
    generation: u64,
    control: DownloadControlState,
    /// Set when downloads were cancelled; fetching resumes after the viewport or control changes.
    blocked: bool,
    metadata_retry: Instant,
    metadata_attempts: u32,
    metadata_active: bool,
    loaded: bool,
    cancellations: CancellationDiagnostics,
}

struct Runtime {
    root: PathBuf,
    state: Mutex<State>,
    changed: Condvar,
    revision: AtomicU64,
    stopped: AtomicBool,
    cache_generation: AtomicU64,
    wake: crate::jobs::Wake,
}

struct Owner(Arc<Runtime>);

impl Drop for Owner {
    fn drop(&mut self) {
        self.0.stopped.store(true, Ordering::Relaxed);
        self.0.changed.notify_all();
    }
}

/// Cloneable service handle. Construction performs no HTTP or disk access.
#[derive(Clone)]
pub struct WaterVectorService {
    owner: Arc<Owner>,
}

/// Fixed source metadata and decoded geometry for one render or planning run.
/// Cloning shares geometry; this object never fetches or reads the disk cache.
#[derive(Clone, Default)]
pub struct WaterVectorSnapshot {
    source: Option<Arc<Source>>,
    previous: Option<Arc<Source>>,
    tiles: HashMap<Key, Arc<VectorTile>>,
    revision: u64,
    identity: Arc<std::sync::OnceLock<String>>,
}

/// Source namespace plus the content digest of the tile covering a display tile; changes exactly
/// when the water drawn for that tile would change.
pub type WaterRenderIdentity = (String, [u8; 32]);

impl WaterVectorService {
    /// Spawns two background workers (`vector-water-N`) that load cached metadata, then fetch and
    /// decode tiles on demand. `wake` is used to request a repaint when new data lands.
    pub fn new(cache_root: PathBuf, wake: crate::jobs::Wake) -> Self {
        let runtime = Arc::new(Runtime {
            root: cache_root.join("water_vector"),
            state: Mutex::new(State {
                source: None,
                previous: None,
                memory: HashMap::new(),
                materialized: HashSet::new(),
                bytes: 0,
                clock: 0,
                visible: HashSet::new(),
                area: Vec::new(),
                area_bounds: None,
                desired: HashSet::new(),
                queue: VecDeque::new(),
                active: HashSet::new(),
                failures: HashMap::new(),
                generation: download_tracker::cancel_all_generation(),
                control: download_tracker::control_state(),
                blocked: false,
                metadata_retry: Instant::now(),
                metadata_attempts: 0,
                metadata_active: false,
                loaded: false,
                cancellations: CancellationDiagnostics::default(),
            }),
            changed: Condvar::new(),
            revision: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            cache_generation: AtomicU64::new(disk_cache::clear_revision(CacheCategory::MapTiles)),
            wake,
        });
        let _workers = spawn_workers(&runtime, worker);
        Self {
            owner: Arc::new(Owner(runtime)),
        }
    }

    /// Safe on the UI thread: bounded bookkeeping, no waiting for worker locks.
    /// Repeated calls coalesce display tiles sharing a maximum-zoom parent.
    pub fn set_visible_tiles(&self, tiles: &HashSet<TileId>) {
        let runtime = &self.owner.0;
        let Ok(mut state) = runtime.state.try_lock() else {
            return;
        };
        let control_changed = state.generation != download_tracker::cancel_all_generation()
            || state.control != download_tracker::control_state();
        state.sync_control();
        let visibility_changed = state.visible != *tiles;
        if visibility_changed {
            state.visible = tiles.clone();
            state.blocked = false;
            state.retain_materialized();
            state.rebuild_desired();
        }
        if visibility_changed || control_changed {
            runtime.changed.notify_all();
        }
    }

    /// Bounded area prefetch for a Site Finder scan. Unknown areas
    /// remain eligible in Site Finder until a subsequent snapshot has data.
    pub fn request_bounds(&self, bounds: RasterBounds) {
        let runtime = &self.owner.0;
        let Ok(mut state) = runtime.state.try_lock() else {
            return;
        };
        state.sync_control();
        if state.area_bounds != Some(bounds) {
            state.area_bounds = Some(bounds);
            state.blocked = false;
            state.retain_materialized();
            state.rebuild_desired();
        }
        state.fill_queue();
        runtime.changed.notify_all();
    }

    /// Counter bumped whenever decoded data or source metadata changes.
    pub fn revision(&self) -> u64 {
        self.owner.0.revision.load(Ordering::Acquire)
    }

    /// Maximum zoom the source publishes, or `None` while metadata is unloaded or the worker
    /// holds the lock.
    pub fn source_detail_zoom(&self) -> Option<u8> {
        self.owner
            .0
            .state
            .try_lock()
            .ok()?
            .source
            .as_ref()
            .map(|source| source.max_zoom)
    }

    /// Outer `None` means the worker briefly owns the lock; callers retain
    /// their prior identity. `Some(None)` means no detailed tile is cached.
    pub fn render_identity(&self, tile: TileId) -> Option<Option<WaterRenderIdentity>> {
        let state = self.owner.0.state.try_lock().ok()?;
        for source in [state.source.as_ref(), state.previous.as_ref()]
            .into_iter()
            .flatten()
        {
            let Some(parent) = source_tile(tile, source) else {
                continue;
            };
            if let Some(entry) = state.memory.get(&Key {
                namespace: source.namespace.clone(),
                tile: parent,
            }) {
                return Some(Some((source.namespace.clone(), entry.tile.digest)));
            }
        }
        Some(None)
    }

    /// Freezes the currently decoded tiles. Never blocks; returns an empty snapshot if a worker
    /// holds the lock, which callers must treat as "no data yet" rather than "all land".
    pub fn snapshot(&self) -> WaterVectorSnapshot {
        let runtime = &self.owner.0;
        let Ok(state) = runtime.state.try_lock() else {
            return WaterVectorSnapshot::default();
        };
        WaterVectorSnapshot {
            source: state.source.clone(),
            previous: state.previous.clone(),
            tiles: state
                .memory
                .iter()
                .map(|(key, entry)| (key.clone(), entry.tile.clone()))
                .collect(),
            revision: runtime.revision.load(Ordering::Acquire),
            identity: Default::default(),
        }
    }

    /// Called on a planning worker before a run is frozen. Materialize valid
    /// persistent tiles without HTTP, including when Work Offline is enabled.
    /// Disk misses remain unknown and never prevent the scan from starting.
    pub fn snapshot_for_bounds(
        &self,
        bounds: RasterBounds,
        cancel: &AtomicUsize,
        expected: usize,
    ) -> WaterVectorSnapshot {
        let canceled = || {
            cancel.load(Ordering::Relaxed) != expected || !download_tracker::current_task_active()
        };
        self.snapshot_for_bounds_cancellable(bounds, canceled)
    }

    /// As `snapshot_for_bounds`, with a caller-supplied cancellation check. Does blocking disk
    /// reads, so it is for worker threads only. Returns an empty snapshot if cancelled up front.
    pub fn snapshot_for_bounds_cancellable(
        &self,
        bounds: RasterBounds,
        canceled: impl Fn() -> bool,
    ) -> WaterVectorSnapshot {
        self.snapshot()
            .read_cached_bounds(&self.owner.0.root, bounds, canceled)
    }
}

impl WaterVectorSnapshot {
    /// Freeze detailed water from a cache without constructing download workers.
    pub(crate) fn from_cached_bounds(
        cache_root: &std::path::Path,
        bounds: RasterBounds,
        canceled: impl Fn() -> bool,
    ) -> Self {
        Self::default().read_cached_bounds(&cache_root.join("water_vector"), bounds, canceled)
    }

    fn read_cached_bounds(
        mut self,
        root: &std::path::Path,
        bounds: RasterBounds,
        canceled: impl Fn() -> bool,
    ) -> Self {
        if canceled() {
            return WaterVectorSnapshot::default();
        }
        // Startup loading is asynchronous. The preparation worker can resolve
        // metadata itself rather than freezing an empty source due to a race.
        if self.source.is_none() {
            self.source = source::load_metadata(&root.join("metadata.json"))
                .ok()
                .or_else(|| source::load_metadata(&root.join("previous.json")).ok())
                .map(Arc::new);
        }
        let Some(source) = self.source.clone() else {
            return self;
        };
        let Some(parts) = bounds_rectangles(bounds, source.max_zoom, ENTRY_LIMIT) else {
            return self;
        };
        let desired: HashSet<_> = parts.iter().map(|(tile, _)| *tile).collect();
        self.tiles
            .retain(|key, _| key.namespace == source.namespace && desired.contains(&key.tile));
        self.previous = None;
        let mut bytes: usize = self.tiles.values().map(|tile| tile.bytes).sum();
        for (tile, _) in parts {
            if canceled() {
                break;
            }
            let key = Key {
                namespace: source.namespace.clone(),
                tile,
            };
            if self.tiles.contains_key(&key) {
                continue;
            }
            let path = tile_cache_path(root, &source, tile);
            let geometry = source::read_tile(&path, &canceled)
                .and_then(|raw| source::decompress(&raw, &canceled))
                .and_then(|bytes| decode::decode(&bytes, &canceled));
            if let Ok(geometry) = geometry {
                if bytes.saturating_add(geometry.bytes) > MEMORY_LIMIT {
                    continue;
                }
                bytes += geometry.bytes;
                self.tiles.insert(key, Arc::new(geometry));
            }
        }
        self
    }
}

#[cfg(test)]
#[test]
fn headless_cache_snapshot_classifies_water_without_download_workers() {
    let cache = tempfile::tempdir().unwrap();
    let root = cache.path().join("water_vector");
    let _fixture = test_utils::test_runtime(root.clone(), 6);
    let tile = TileId {
        x: 31,
        y: 30,
        zoom: 6,
    };
    let tile_extent = tile_bounds(tile);
    let bounds = RasterBounds {
        west: tile_extent.west + 0.1,
        east: tile_extent.east - 0.1,
        south: tile_extent.south + 0.1,
        north: tile_extent.north - 0.1,
    };
    assert!(!WaterVectorSnapshot::from_cached_bounds(cache.path(), bounds, || false).has_data());
    let source = source::load_metadata(&root.join("metadata.json")).unwrap();
    source::write_tile(
        &tile_cache_path(&root, &source, tile),
        &test_utils::rectangle_water(0, 0, 4096, 4096),
        &|| false,
    )
    .unwrap();
    assert!(
        WaterVectorSnapshot::from_cached_bounds(cache.path(), bounds, || false)
            .fully_water_bounds(bounds)
    );
    assert!(!WaterVectorSnapshot::from_cached_bounds(cache.path(), bounds, || true).has_data());
}

impl WaterVectorService {
    /// Water coverage for a display tile from an already decoded source tile, drawing on the
    /// previous revision when the current one lacks it. `None` means no detailed data is held
    /// (or the run was cancelled), so the caller falls back to the bundled mask. Takes a
    /// blocking lock: call from terrain rendering workers, not the UI thread.
    pub fn rasterize(
        &self,
        tile: TileId,
        width: usize,
        height: usize,
        cancel: &AtomicUsize,
        expected: usize,
    ) -> Option<Vec<f32>> {
        let runtime = &self.owner.0;
        let (geometry, rect) = {
            let mut state = runtime.state.lock().ok()?;
            let mut found = None;
            for source in [state.source.clone(), state.previous.clone()]
                .into_iter()
                .flatten()
            {
                let Some(source_tile) = source_tile(tile, &source) else {
                    continue;
                };
                let key = Key {
                    namespace: source.namespace.clone(),
                    tile: source_tile,
                };
                state.clock = state.clock.wrapping_add(1);
                let touched = state.clock;
                if let Some(entry) = state.memory.get_mut(&key) {
                    entry.touched = touched;
                    found = Some((entry.tile.clone(), display_rect(tile, source_tile)));
                    break;
                }
            }
            found?
        };
        geometry.rasterize(rect, width, height, cancel, expected)
    }

    pub fn fully_water_bounds(&self, bounds: RasterBounds) -> bool {
        self.snapshot().fully_water_bounds(bounds)
    }
}

impl WaterVectorSnapshot {
    pub fn cached_identity(&self) -> Option<&str> {
        self.identity.get().map(String::as_str)
    }

    /// Stable cache-key string covering the source revision and the digest of every held tile,
    /// so results computed from different water data never share a key. Computed once per snapshot.
    pub fn identity(&self) -> String {
        self.identity
            .get_or_init(|| {
                let Some(source) = self.source.as_ref() else {
                    return "vector-water:unknown".into();
                };
                let mut manifest: Vec<_> = self.tiles.iter().collect();
                manifest.sort_unstable_by(|(a, _), (b, _)| {
                    (&a.namespace, a.tile.zoom, a.tile.x, a.tile.y).cmp(&(
                        &b.namespace,
                        b.tile.zoom,
                        b.tile.x,
                        b.tile.y,
                    ))
                });
                let mut digest = Sha256::new();
                for (key, tile) in manifest {
                    digest.update(key.namespace.as_bytes());
                    digest.update([key.tile.zoom]);
                    digest.update(key.tile.x.to_le_bytes());
                    digest.update(key.tile.y.to_le_bytes());
                    digest.update(tile.digest);
                }
                format!(
                    "openfreemap:{}:z{}:r{}:{:x}",
                    source.namespace,
                    source.max_zoom,
                    self.revision,
                    digest.finalize()
                )
            })
            .clone()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn has_data(&self) -> bool {
        !self.tiles.is_empty()
    }

    /// Like `WaterVectorService::rasterize`, but reads only this snapshot's tiles.
    pub fn rasterize(
        &self,
        tile: TileId,
        width: usize,
        height: usize,
        cancel: &AtomicUsize,
        expected: usize,
    ) -> Option<Vec<f32>> {
        for source in [self.source.as_ref(), self.previous.as_ref()]
            .into_iter()
            .flatten()
        {
            let Some(parent) = source_tile(tile, source) else {
                continue;
            };
            let key = Key {
                namespace: source.namespace.clone(),
                tile: parent,
            };
            if let Some(geometry) = self.tiles.get(&key) {
                return geometry.rasterize(
                    display_rect(tile, parent),
                    width,
                    height,
                    cancel,
                    expected,
                );
            }
        }
        None
    }

    /// Certify a whole geographic footprint at the published detail limit.
    /// No coarse overview tile, unknown patch, or sampled pixel excludes land.
    pub fn fully_water_bounds(&self, bounds: RasterBounds) -> bool {
        self.classify_bounds(bounds) == Some(true)
    }

    /// `Some(false)` includes conservatively retained mixed footprints. Only
    /// incomplete source coverage yields `None`, enabling a fallback source.
    pub fn classify_bounds(&self, bounds: RasterBounds) -> Option<bool> {
        self.classify_bounds_with_cancel(bounds, &|| !download_tracker::current_task_active())
    }

    /// As `classify_bounds`; `None` is also returned if `canceled` fires mid-scan.
    pub fn classify_bounds_with_cancel(
        &self,
        bounds: RasterBounds,
        canceled: &impl Fn() -> bool,
    ) -> Option<bool> {
        let source = self.source.as_ref()?;
        let parts = bounds_rectangles(bounds, source.max_zoom, ENTRY_LIMIT)?;
        if parts.is_empty() {
            return None;
        }
        let mut unknown = false;
        for (tile, rect) in parts {
            if canceled() {
                return None;
            }
            let key = Key {
                namespace: source.namespace.clone(),
                tile,
            };
            let Some(geometry) = self.tiles.get(&key) else {
                unknown = true;
                continue;
            };
            if !geometry
                .polygons
                .iter()
                .any(|polygon| polygon.covers_rectangle(rect, canceled))
            {
                if canceled() {
                    return None;
                }
                return Some(false);
            }
        }
        if unknown { None } else { Some(true) }
    }
}

impl State {
    fn sync_control(&mut self) {
        let generation = download_tracker::cancel_all_generation();
        let control = download_tracker::control_state();
        if generation != self.generation {
            self.generation = generation;
            self.blocked = true;
            self.queue.clear();
        }
        if control != self.control {
            self.control = control;
            self.blocked = false;
            self.metadata_retry = Instant::now();
            self.failures.clear();
        }
    }

    fn rebuild_desired(&mut self) {
        self.desired.clear();
        self.area.clear();
        if let Some(source) = &self.source {
            if let Some(bounds) = self.area_bounds
                && let Some(rectangles) = bounds_rectangles(bounds, source.max_zoom, ENTRY_LIMIT)
            {
                self.area
                    .extend(rectangles.into_iter().map(|(tile, _)| tile));
            }
            self.desired.extend(
                self.visible
                    .iter()
                    .filter_map(|tile| source_tile(*tile, source)),
            );
            self.desired.extend(self.area.iter().copied());
        }
        self.queue.retain(|tile| self.desired.contains(tile));
        self.materialized
            .retain(|key| self.desired.contains(&key.tile));
    }

    fn retain_materialized(&mut self) {
        self.materialized
            .retain(|key| self.memory.contains_key(key));
    }

    fn fill_queue(&mut self) {
        let Some(source) = &self.source else {
            return;
        };
        if self.blocked {
            return;
        }
        let now = Instant::now();
        let visible_sources: HashSet<_> = self
            .visible
            .iter()
            .filter_map(|tile| source_tile(*tile, source))
            .collect();
        let mut candidates: Vec<_> = self.desired.iter().copied().collect();
        candidates.sort_unstable_by_key(|tile| {
            (
                !visible_sources.contains(tile),
                std::cmp::Reverse(tile.zoom),
                tile.x,
                tile.y,
            )
        });
        // Rebuild the bounded pending queue so a changed viewport immediately
        // takes precedence over an older requested planning area.
        self.queue.clear();
        for tile in candidates {
            if self.queue.len() >= QUEUE_LIMIT {
                break;
            }
            let key = Key {
                namespace: source.namespace.clone(),
                tile,
            };
            if self.active.contains(&tile)
                || self.queue.contains(&tile)
                || self.memory.contains_key(&key)
                || self.materialized.contains(&key)
                || self
                    .failures
                    .get(&key)
                    .is_some_and(|failure| failure.retry > now)
            {
                continue;
            }
            self.queue.push_back(tile);
        }
    }

    fn insert(&mut self, key: Key, geometry: Arc<VectorTile>) {
        self.clock = self.clock.wrapping_add(1);
        if let Some(old) = self.memory.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.tile.bytes);
        }
        self.bytes += geometry.bytes;
        self.materialized.insert(key.clone());
        self.memory.insert(
            key,
            MemoryEntry {
                tile: geometry,
                touched: self.clock,
            },
        );
        let visible_keys: HashSet<_> = [self.source.as_ref(), self.previous.as_ref()]
            .into_iter()
            .flatten()
            .flat_map(|source| {
                self.visible
                    .iter()
                    .filter_map(|tile| source_tile(*tile, source))
                    .map(|tile| Key {
                        namespace: source.namespace.clone(),
                        tile,
                    })
            })
            .collect();
        while self.bytes > MEMORY_LIMIT || self.memory.len() > ENTRY_LIMIT {
            let oldest = self
                .memory
                .iter()
                .min_by_key(|(key, entry)| (visible_keys.contains(*key), entry.touched))
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else {
                break;
            };
            // If only visible geometry exceeds the budget, stop evicting so the
            // viewport does not cycle and thrash visible tiles.
            if visible_keys.contains(&oldest) {
                break;
            }
            if let Some(entry) = self.memory.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(entry.tile.bytes);
            }
        }
    }
}

fn spawn_workers(
    runtime: &Arc<Runtime>,
    work: impl Fn(Arc<Runtime>, usize) + Clone + Send + 'static,
) -> Vec<std::thread::JoinHandle<()>> {
    let mut workers = Vec::with_capacity(2);
    for index in 0..2 {
        let worker_runtime = runtime.clone();
        let work = work.clone();
        match std::thread::Builder::new()
            .name(format!("vector-water-{index}"))
            .spawn(move || work(worker_runtime, index))
        {
            Ok(worker) => workers.push(worker),
            Err(error) => eprintln!("Could not start vector water worker: {error}"),
        }
    }
    workers
}

fn worker(runtime: Arc<Runtime>, index: usize) {
    let client = match source::client() {
        Ok(client) => client,
        Err(error) => {
            eprintln!("Could not create vector water client: {error}");
            return;
        }
    };
    worker_with_client(runtime, index, client);
}

/// Worker loop. Worker 0 first loads cached metadata (so `loaded` flips once), then every worker
/// repeatedly takes one job: a daily metadata refresh or the next queued tile. Locks recover from
/// poisoning because the state stays consistent between mutations.
fn worker_with_client(runtime: Arc<Runtime>, index: usize, client: reqwest::blocking::Client) {
    if index == 0 {
        let mut current = source::load_metadata(&runtime.root.join("metadata.json"))
            .ok()
            .map(Arc::new);
        let mut previous = source::load_metadata(&runtime.root.join("previous.json"))
            .ok()
            .map(Arc::new);
        if current.is_none() {
            current = previous.take();
        }
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.source = current;
        state.previous = previous;
        state.loaded = true;
        state.rebuild_desired();
        publish_revision(&runtime);
        drop(state);
    }
    while !runtime.stopped.load(Ordering::Relaxed) {
        observe_cache_clear(&runtime);
        enum Work {
            Metadata(u64, u64),
            Tile(Arc<Source>, Option<Arc<Source>>, TileId, u64, u64),
        }
        let work = {
            let mut state = runtime
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.sync_control();
            let metadata_stale = state
                .source
                .as_ref()
                .is_none_or(|source| source::epoch().saturating_sub(source.fetched) >= 86400);
            let work = if state.loaded
                && (state.visible.iter().any(|tile| tile.zoom >= OVERVIEW_ZOOM)
                    || state.area_bounds.is_some())
                && !state.blocked
                && !state.metadata_active
                && state.control == DownloadControlState::Running
                && metadata_stale
                && state.metadata_retry <= Instant::now()
            {
                state.metadata_active = true;
                Some(Work::Metadata(
                    state.generation,
                    runtime.cache_generation.load(Ordering::Acquire),
                ))
            } else {
                state.fill_queue();
                state.queue.pop_front().and_then(|tile| {
                    let source = state.source.clone()?;
                    state.active.insert(tile);
                    Some(Work::Tile(
                        source,
                        state.previous.clone(),
                        tile,
                        state.generation,
                        runtime.cache_generation.load(Ordering::Acquire),
                    ))
                })
            };
            work.map(|work| {
                // The viewport has priority when both workflows need the same tile.
                let map_requested = match &work {
                    Work::Metadata(..) => {
                        state.visible.iter().any(|tile| tile.zoom >= OVERVIEW_ZOOM)
                    }
                    Work::Tile(source, _, tile, ..) => state
                        .visible
                        .iter()
                        .any(|display| source_tile(*display, source) == Some(*tile)),
                };
                let trigger = if map_requested {
                    DownloadTrigger::MapWater
                } else {
                    DownloadTrigger::SiteFinderWater
                };
                (work, trigger)
            })
        };
        let Some((work, trigger)) = work else {
            let state = runtime
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            // Timed wait: retry deadlines and download-control changes are not signalled.
            let _ = runtime
                .changed
                .wait_timeout(state, Duration::from_millis(250));
            continue;
        };
        let _trigger = download_tracker::set_download_trigger(trigger);
        match work {
            Work::Metadata(generation, cache_generation) => {
                refresh_metadata(&runtime, &client, generation, cache_generation)
            }
            Work::Tile(source, previous, tile, generation, cache_generation) => acquire_tile(
                &runtime,
                &client,
                source,
                previous,
                tile,
                generation,
                cache_generation,
            ),
        }
    }
}

/// Drops all in-memory state when the user clears the map-tile cache, then reloads whatever
/// metadata survived on disk. Tiles in flight notice via `cache_current` and discard their result.
fn observe_cache_clear(runtime: &Runtime) {
    let generation = disk_cache::clear_revision(CacheCategory::MapTiles);
    if runtime.cache_generation.load(Ordering::Acquire) == generation {
        return;
    }
    let mut state = runtime
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if runtime.cache_generation.load(Ordering::Acquire) == generation {
        return;
    }
    runtime
        .cache_generation
        .store(generation, Ordering::Release);
    state.memory.clear();
    state.materialized.clear();
    state.failures.clear();
    state.bytes = 0;
    state.source = None;
    state.previous = None;
    state.queue.clear();
    state.active.clear();
    state.metadata_active = false;
    state.metadata_retry = Instant::now();
    state.metadata_attempts = 0;
    state.loaded = false;
    state.rebuild_desired();
    publish_revision(runtime);
    drop(state);
    // A clear may keep recently used or leased cache files. Revalidate any
    // surviving metadata off the UI thread so offline reuse still works.
    let mut source = source::load_metadata(&runtime.root.join("metadata.json"))
        .ok()
        .map(Arc::new);
    let mut previous = source::load_metadata(&runtime.root.join("previous.json"))
        .ok()
        .map(Arc::new);
    if source.is_none() {
        source = previous.take();
    }
    let mut state = runtime
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if !cache_current(runtime, generation) {
        return;
    }
    state.source = source;
    state.previous = previous;
    state.loaded = true;
    state.rebuild_desired();
    publish_revision(runtime);
}

fn cache_current(runtime: &Runtime, generation: u64) -> bool {
    runtime.cache_generation.load(Ordering::Acquire) == generation
        && disk_cache::clear_revision(CacheCategory::MapTiles) == generation
}

fn cache_cancellation_reason(
    runtime: &Runtime,
    generation: u64,
    cache_generation: u64,
) -> Option<CancellationReason> {
    if runtime.stopped.load(Ordering::Relaxed) {
        Some(CancellationReason::Stopped)
    } else if !download_tracker::is_cancel_generation_current(generation) {
        Some(CancellationReason::CancelAll)
    } else if !cache_current(runtime, cache_generation) {
        Some(CancellationReason::CacheCleared)
    } else {
        None
    }
}

fn tile_cancellation_reason(
    runtime: &Runtime,
    source: &Source,
    tile: TileId,
    generation: u64,
    cache_generation: u64,
) -> Option<CancellationReason> {
    if let Some(reason) = cache_cancellation_reason(runtime, generation, cache_generation) {
        return Some(reason);
    }
    let Ok(state) = runtime.state.lock() else {
        return Some(CancellationReason::StateUnavailable);
    };
    if state
        .source
        .as_ref()
        .is_none_or(|current| current.namespace != source.namespace)
    {
        Some(CancellationReason::SourceChanged)
    } else if !state.desired.contains(&tile) {
        Some(CancellationReason::NoLongerDesired)
    } else {
        None
    }
}

/// Only call after successful decoding. A viewport/source change prevents drawing but the
/// validated bytes remain reusable under their original immutable source namespace.
fn cache_validated_tile(
    runtime: &Runtime,
    source: &Source,
    tile: TileId,
    generation: u64,
    cache_generation: u64,
    raw: &[u8],
) -> Result<(), source::CacheWriteError> {
    source::write_tile(&tile_path(runtime, source, tile), raw, &|| {
        cache_cancellation_reason(runtime, generation, cache_generation).is_some()
    })
}

fn refresh_metadata(
    runtime: &Runtime,
    client: &reqwest::blocking::Client,
    generation: u64,
    cache_generation: u64,
) {
    let canceled = || {
        runtime.stopped.load(Ordering::Relaxed)
            || !download_tracker::is_cancel_generation_current(generation)
            || !cache_current(runtime, cache_generation)
    };
    let result = source::fetch_metadata(client, generation, &canceled);
    if let Ok(source) = &result
        && !canceled()
    {
        let previous = runtime
            .state
            .lock()
            .ok()
            .and_then(|state| state.source.clone());
        if let Some(previous) = &previous
            && previous.namespace != source.namespace
            && let Err(error) = source::save_metadata(&runtime.root.join("previous.json"), previous)
        {
            eprintln!("Could not cache previous water metadata: {error}");
        }
        if let Err(error) = source::save_metadata(&runtime.root.join("metadata.json"), source) {
            eprintln!("Could not cache water metadata: {error}");
        }
    }
    let mut state = runtime
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if !cache_current(runtime, cache_generation) {
        return;
    }
    state.metadata_active = false;
    match result {
        Ok(source) if !canceled() => {
            if state
                .source
                .as_ref()
                .is_some_and(|old| old.namespace != source.namespace)
            {
                state.previous = state.source.take();
                state.failures.clear();
                state.materialized.clear();
            }
            state.source = Some(Arc::new(source));
            state.metadata_attempts = 0;
            state.metadata_retry = Instant::now() + Duration::from_secs(86400);
            state.rebuild_desired();
            publish_revision(runtime);
            drop(state);
        }
        _ if canceled() => {}
        Err(source::FetchError::Deferred(delay)) => {
            state.metadata_retry = Instant::now() + delay;
        }
        _ => {
            state.metadata_attempts = state.metadata_attempts.saturating_add(1);
            state.metadata_retry = Instant::now() + backoff(state.metadata_attempts);
        }
    }
}

fn acquire_tile(
    runtime: &Runtime,
    client: &reqwest::blocking::Client,
    source: Arc<Source>,
    previous: Option<Arc<Source>>,
    tile: TileId,
    generation: u64,
    cache_generation: u64,
) {
    let key = Key {
        namespace: source.namespace.clone(),
        tile,
    };
    let canceled =
        || tile_cancellation_reason(runtime, &source, tile, generation, cache_generation).is_some();
    let path = tile_path(runtime, &source, tile);
    let decode_raw = |raw: &[u8]| {
        let decompressed = source::decompress(raw, &canceled)?;
        decode::decode(&decompressed, &canceled).map(Arc::new)
    };
    let cached = source::read_tile(&path, &canceled)
        .ok()
        .and_then(|raw| decode_raw(&raw).ok());
    let result = if let Some(geometry) = cached {
        Ok(geometry)
    } else {
        // The prior namespace supplies display fallback, but never certifies
        // Site Finder against geometry from a different source revision.
        if let Some(previous) = previous
            && let Some(parent) = source_tile(tile, &previous)
        {
            let old_key = Key {
                namespace: previous.namespace.clone(),
                tile: parent,
            };
            let missing = runtime
                .state
                .lock()
                .map(|state| !state.memory.contains_key(&old_key))
                .unwrap_or(false);
            if missing
                && let Ok(raw) =
                    source::read_tile(&tile_path(runtime, &previous, parent), &canceled)
                && let Ok(geometry) = decode_raw(&raw)
                && !canceled()
            {
                let mut state = runtime
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                state.insert(old_key, geometry);
                publish_revision(runtime);
                drop(state);
            }
        }
        source::fetch_tile(client, &source, tile, generation, &canceled).map(|(raw, geometry)| {
            if let Err(error) = cache_validated_tile(runtime, &source, tile, generation, cache_generation, &raw)
                && !matches!(error, source::CacheWriteError::Canceled)
            {
                eprintln!(
                    "Could not cache vector water tile z={} x={} y={} source={}: {error}; decoded geometry remains available while current",
                    tile.zoom, tile.x, tile.y, source.namespace
                );
            }
            Arc::new(geometry)
        })
    };
    let cancellation =
        tile_cancellation_reason(runtime, &source, tile, generation, cache_generation);
    let canceled_now = cancellation.is_some();
    let mut state = runtime
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(reason) = cancellation
        && let Some(report) = state.cancellations.record(reason, Instant::now())
    {
        eprintln!(
            "{report}; latest_tile={}/{}/{} source={}",
            tile.zoom, tile.x, tile.y, source.namespace
        );
    }
    if !cache_current(runtime, cache_generation) {
        return;
    }
    state.active.remove(&tile);
    match result {
        Ok(geometry) if !canceled_now => {
            state.failures.remove(&key);
            state.insert(key, geometry);
            publish_revision(runtime);
            drop(state);
        }
        _ if canceled_now => {}
        Err(error) => {
            let prior = state
                .failures
                .get(&key)
                .map_or(0, |failure| failure.attempts);
            let (attempts, delay) = match error {
                source::FetchError::Deferred(delay) => (prior, delay),
                source::FetchError::Failed(_) => {
                    let attempts = prior.saturating_add(1);
                    (attempts, backoff(attempts))
                }
            };
            state.failures.insert(
                key,
                Failure {
                    attempts,
                    retry: Instant::now() + delay,
                },
            );
            // Prevent unbounded failure records as the viewport moves.
            if state.failures.len() > ENTRY_LIMIT {
                let desired = state.desired.clone();
                state.failures.retain(|key, _| desired.contains(&key.tile));
            }
        }
        Ok(_) => {}
    }
}

/// Retry delay after `attempts` consecutive failures: 30 s doubling each time, capped at 300 s.
fn backoff(attempts: u32) -> Duration {
    Duration::from_secs((30u64.saturating_mul(1u64 << attempts.saturating_sub(1).min(4))).min(300))
}

fn tile_path(runtime: &Runtime, source: &Source, tile: TileId) -> PathBuf {
    tile_cache_path(&runtime.root, source, tile)
}

fn tile_cache_path(root: &std::path::Path, source: &Source, tile: TileId) -> PathBuf {
    root.join(&source.namespace)
        .join(tile.zoom.to_string())
        .join(tile.x.to_string())
        .join(format!("{}.mvt", tile.y))
}

fn publish_revision(runtime: &Runtime) {
    runtime.revision.fetch_add(1, Ordering::Release);
    runtime.changed.notify_all();
    runtime.wake.notify();
}

/// The source tile that holds a display tile's water: the tile itself, or its ancestor at the
/// source's `max_zoom`. `None` for zooms the source (or `OVERVIEW_ZOOM`) does not serve.
fn source_tile(tile: TileId, source: &Source) -> Option<TileId> {
    if tile.zoom < OVERVIEW_ZOOM.max(source.min_zoom) || tile.zoom > 30 {
        return None;
    }
    let count = 1u32.checked_shl(u32::from(tile.zoom))?;
    if tile.x >= count || tile.y >= count {
        return None;
    }
    let zoom = tile.zoom.min(source.max_zoom);
    let shift = tile.zoom - zoom;
    Some(TileId {
        x: tile.x >> shift,
        y: tile.y >> shift,
        zoom,
    })
}

/// The part of `source` covered by `display` as `[left, top, right, bottom]` fractions of the
/// source tile (0..1, y down). `source` must be an ancestor of, or equal to, `display`.
fn display_rect(display: TileId, source: TileId) -> [f64; 4] {
    let scale = 2.0f64.powi(i32::from(display.zoom) - i32::from(source.zoom));
    let left = f64::from(display.x) / scale - f64::from(source.x);
    let top = f64::from(display.y) / scale - f64::from(source.y);
    [left, top, left + 1.0 / scale, top + 1.0 / scale]
}

fn tile_bounds(tile: TileId) -> RasterBounds {
    crate::slippy::tile_bounds(tile)
}

/// Tiles at `zoom` overlapping `bounds`, each with the overlapped sub-rectangle as
/// `[left, top, right, bottom]` tile fractions. `east < west` means the box wraps the
/// antimeridian. Returns `None` for invalid bounds or if more than `limit` tiles would be needed.
fn bounds_rectangles(
    bounds: RasterBounds,
    zoom: u8,
    limit: usize,
) -> Option<Vec<(TileId, [f64; 4])>> {
    // 85.05112878 is the Web Mercator latitude limit.
    if zoom > 22
        || ![bounds.west, bounds.east, bounds.north, bounds.south]
            .iter()
            .all(|value| value.is_finite())
        || bounds.north <= bounds.south
        || bounds.north > 85.05112878
        || bounds.south < -85.05112878
        || bounds.west < -180.0
        || bounds.west > 180.0
        || bounds.east < -180.0
        || bounds.east > 180.0
        || bounds.west == bounds.east
    {
        return None;
    }
    let scale = 2.0f64.powi(i32::from(zoom));
    let project_y = |latitude: f64| {
        ((1.0 - latitude.to_radians().tan().asinh() / std::f64::consts::PI) * 0.5 * scale)
            .clamp(0.0, scale)
    };
    let top = project_y(bounds.north);
    let bottom = project_y(bounds.south);
    let longitude_ranges = if bounds.east > bounds.west {
        vec![(bounds.west, bounds.east)]
    } else {
        vec![(bounds.west, 180.0), (-180.0, bounds.east)]
    };
    let mut result = Vec::new();
    for (west, east) in longitude_ranges {
        let left = (west + 180.0) / 360.0 * scale;
        let right = (east + 180.0) / 360.0 * scale;
        if right <= left {
            continue;
        }
        let start_x = left.floor() as u32;
        let end_x = right.ceil().min(scale) as u32;
        let start_y = top.floor() as u32;
        let end_y = bottom.ceil().min(scale) as u32;
        let count =
            u64::from(end_x.saturating_sub(start_x)) * u64::from(end_y.saturating_sub(start_y));
        if count > limit.saturating_sub(result.len()) as u64 {
            return None;
        }
        for y in start_y..end_y {
            for x in start_x..end_x {
                result.push((
                    TileId { x, y, zoom },
                    [
                        left.max(f64::from(x)) - f64::from(x),
                        top.max(f64::from(y)) - f64::from(y),
                        right.min(f64::from(x) + 1.0) - f64::from(x),
                        bottom.min(f64::from(y) + 1.0) - f64::from(y),
                    ],
                ));
            }
        }
    }
    Some(result)
}
