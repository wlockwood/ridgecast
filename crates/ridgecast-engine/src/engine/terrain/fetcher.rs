//! Shared tile fetch/cache machinery used by every terrain provider.
//!
//! Responsibilities:
//! - In-memory tile cache with an LRU byte budget (`TileStore`).
//! - Negative caching that distinguishes "confirmed no data" from transient
//!   failures, with automatic expiry so transient failures self-heal.
//! - Panic-safe in-flight deduplication: concurrent requests for the same tile
//!   trigger one fetch, and a worker that dies never wedges the tile.
//! - Bounded-concurrency downloads with retry/backoff and shared source health.
//! - Download-tracker integration for requests admitted to the network.

use super::RasterBounds;
use crate::engine::source_health::{self, Outcome, Source};
use reqwest::blocking::Client;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::hash::Hash;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};

type SceneWake = dyn Fn() + Send + Sync;
static SCENE_WAKES: Mutex<Vec<Weak<SceneWake>>> = Mutex::new(Vec::new());
static SCENE_DECODER: Mutex<()> = Mutex::new(());

pub(super) fn subscribe_scene(wake: &Arc<SceneWake>) {
    let wake = Arc::downgrade(wake);
    let mut subscriptions = SCENE_WAKES.lock().unwrap();
    subscriptions.retain(|entry| entry.strong_count() != 0);
    if !subscriptions.iter().any(|entry| entry.ptr_eq(&wake)) {
        subscriptions.push(wake);
    }
}

pub(super) fn wake_scenes() {
    let wakes: Vec<_> = SCENE_WAKES
        .lock()
        .unwrap()
        .iter()
        .filter_map(Weak::upgrade)
        .collect();
    for wake in wakes {
        wake();
    }
}
use std::time::{Duration, Instant};

const MAX_EXPORT_METADATA_BYTES: u64 = 1024 * 1024;
const MAX_TILE_DOWNLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024;

static DOWNLOAD_ATTEMPT_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Changes even when acquisition fails and an already-loaded provider answers
/// instead. Timing consumers must not mistake that network wait for CPU work.
pub(crate) fn download_attempt_generation() -> u64 {
    DOWNLOAD_ATTEMPT_GENERATION.load(Ordering::Relaxed)
}

/// Unix seconds now; 0 if the clock is before the epoch.
pub fn current_time_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(super) fn retry_time(wait: Duration) -> u64 {
    let rounded_seconds = wait
        .as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() > 0));
    current_time_secs().saturating_add(rounded_seconds)
}

/// Construction-time limits shared by the providers.
#[derive(Debug, Clone, Copy)]
pub struct FetchLimits {
    pub max_concurrent_downloads: usize,
    pub cache_budget_bytes: usize,
    pub automatic_cache: bool,
}

impl Default for FetchLimits {
    fn default() -> Self {
        Self {
            max_concurrent_downloads: 4,
            cache_budget_bytes: 1024 * 1024 * 1024,
            automatic_cache: false,
        }
    }
}

/// Coordinate plus immutable acquisition identity within a managed provider cache.
pub(super) type SourceTileKey = ((i32, i32), [u8; 32]);

#[derive(Clone)]
pub(super) struct MirrorSnapshot {
    pub endpoints: Vec<crate::engine::geodata_sources::MirrorEndpoint>,
    pub identity: [u8; 32],
}

impl MirrorSnapshot {
    pub fn new(endpoints: Vec<crate::engine::geodata_sources::MirrorEndpoint>) -> Self {
        let identity = crate::engine::coverage_cache::stable_digest(&endpoints);
        Self {
            endpoints,
            identity,
        }
    }
}

static NEXT_STORE_ID: AtomicU64 = AtomicU64::new(1);
static DISK_DECODES: AtomicU64 = AtomicU64::new(0);
static DISK_DECODE_MS: AtomicU64 = AtomicU64::new(0);
static DISK_DECODE_SUBTILE_US: AtomicU64 = AtomicU64::new(0);

/// Counts a terrain tile decoded from the disk cache, for the performance log.
pub(super) fn note_disk_decode(elapsed: Duration) {
    DISK_DECODES.fetch_add(1, Ordering::Relaxed);
    DISK_DECODE_MS.fetch_add(elapsed.as_millis() as u64, Ordering::Relaxed);
}

/// Accumulates sub-tile decode time (microseconds) so sub-millisecond on-demand
/// sub-tile decodes still contribute accurately to `disk_decode_totals()`.
pub(super) fn note_subtile_decode(elapsed: Duration) {
    DISK_DECODE_SUBTILE_US.fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
}

/// Tiles decoded from the disk cache so far, and the milliseconds that took.
pub(super) fn disk_decode_totals() -> (u64, u64) {
    (
        DISK_DECODES.load(Ordering::Relaxed),
        DISK_DECODE_MS.load(Ordering::Relaxed)
            + DISK_DECODE_SUBTILE_US.load(Ordering::Relaxed) / 1000,
    )
}

/// A cached file's size and modification time. A decoded tile still describes
/// its file while the file keeps the stamp it had when it was decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileStamp {
    len: u64,
    modified: std::time::SystemTime,
}

impl FileStamp {
    /// Stamps `path`; `None` if it cannot be read or the platform has no mtime.
    pub(super) fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }
}

/// Terminal state of a fetch for one tile.
pub enum TileSlot<T> {
    Ready(Arc<T>),
    /// Definitively absent upstream (HTTP 404, or a valid raster that is all
    /// NoData). Cached for the whole session.
    NoData,
    /// Transient failure. Eligible for automatic re-attempt once
    /// `retry_after` (unix seconds) passes.
    Failed {
        retry_after: u64,
    },
}

impl<T> Clone for TileSlot<T> {
    fn clone(&self) -> Self {
        match self {
            TileSlot::Ready(t) => TileSlot::Ready(t.clone()),
            TileSlot::NoData => TileSlot::NoData,
            TileSlot::Failed { retry_after } => TileSlot::Failed {
                retry_after: *retry_after,
            },
        }
    }
}

/// Result of a cache probe.
pub enum TileLookup<T> {
    Ready(Arc<T>),
    NoData,
    /// A recent failure whose retry window has not yet elapsed.
    FailedPending,
    /// Another thread is currently fetching this tile.
    InFlight,
    /// Not cached (or a failure that has expired): the caller should fetch.
    Miss,
}

/// Per-tile status snapshot for UI overlays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileStatusKind {
    Ready,
    Downloading,
    NoData,
    Failed { retry_in_secs: u64 },
}

/// A tile touched this recently counts as part of the active working set and
/// is never evicted, even when keeping it exceeds the cache budget.
///
/// Without this the budget can be smaller than what the caller is actively
/// sampling — a 50 km coverage disc spans four 1° bulk tiles (~467 MB each)
/// against a 1 GB default budget — and every insert evicts a tile that is
/// needed again moments later. The resulting re-decode loop never terminates
/// and its half-gigabyte allocations starve the UI thread. Exceeding the
/// budget is the lesser evil: it is bounded by the working set, whereas the
/// thrash is unbounded in time.
const EVICTION_GRACE_SECS: u64 = 30;

/// How long `TileStore::file_on_disk` trusts a "file is missing" answer.
///
/// Cache-only map sampling asks once per pixel, so without this a terrain
/// tile over not-yet-downloaded ground stats the same missing file tens of
/// thousands of times (~0.5 s per tile on Windows). Downloads land through
/// `insert_slot`, which forgets the answer at once; this window only delays
/// noticing files placed in the cache directory by something else.
const ABSENT_FILE_RECHECK: Duration = Duration::from_secs(2);

struct SlotEntry<T> {
    slot: TileSlot<T>,
    bytes: Arc<Mutex<usize>>,
    last_access: AtomicU64,
    /// Wall-clock stamp of the last access, for the eviction grace period.
    /// `last_access` is a bare counter, which says nothing about elapsed time.
    last_access_secs: AtomicU64,
}

struct AdoptedTile<K, T> {
    key: K,
    tile: Arc<T>,
    bytes: usize,
    path: PathBuf,
    stamp: FileStamp,
    last_access: u64,
    last_access_secs: u64,
}

struct StoreReclaimer<K, T> {
    slots: Weak<RwLock<HashMap<K, SlotEntry<T>>>>,
    total_bytes: Weak<AtomicUsize>,
    budget_bytes: Weak<AtomicUsize>,
    automatic_cache: Weak<AtomicBool>,
    memory: Weak<crate::engine::decoded_memory::Budget>,
    eviction_grace_secs: Weak<AtomicU64>,
    over_budget_logged: Weak<AtomicBool>,
    active_raster_ptr: usize,
}

impl<K: Copy + Eq + Hash, T: Send + Sync + 'static> StoreReclaimer<K, T> {
    fn reclaim(&self) {
        let (
            Some(slots),
            Some(total_bytes),
            Some(budget_bytes),
            Some(automatic_cache),
            Some(memory),
            Some(eviction_grace_secs),
            Some(over_budget_logged),
        ) = (
            self.slots.upgrade(),
            self.total_bytes.upgrade(),
            self.budget_bytes.upgrade(),
            self.automatic_cache.upgrade(),
            self.memory.upgrade(),
            self.eviction_grace_secs.upgrade(),
            self.over_budget_logged.upgrade(),
        )
        else {
            return;
        };
        let cached = total_bytes.load(Ordering::Relaxed);
        let budget = if automatic_cache.load(Ordering::Relaxed) {
            memory.allowance(cached as u64).min(usize::MAX as u64) as usize
        } else {
            budget_bytes.load(Ordering::Relaxed)
        };
        if cached <= budget {
            return;
        }
        let now = current_time_secs();
        let grace = eviction_grace_secs.load(Ordering::Relaxed);
        let mut candidates = if let Ok(guard) = slots.try_read() {
            guard
                .iter()
                .filter(|(_, e)| {
                    let TileSlot::Ready(tile) = &e.slot else {
                        return false;
                    };
                    let is_active = (tile.as_ref() as &dyn std::any::Any)
                        .downcast_ref::<super::TerrainTile>()
                        .and_then(|t| t.tiled_raster_ptr())
                        == Some(self.active_raster_ptr);
                    !is_active
                        && now.saturating_sub(e.last_access_secs.load(Ordering::Relaxed)) >= grace
                })
                .map(|(k, e)| (*k, e.last_access.load(Ordering::Relaxed)))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        if !candidates.is_empty() {
            candidates.sort_unstable_by_key(|(_, stamp)| *stamp);
            let mut retired = Vec::new();
            if let Ok(mut guard) = slots.try_write() {
                for (key, stamp) in candidates {
                    if total_bytes.load(Ordering::Relaxed) <= budget {
                        break;
                    }
                    if guard
                        .get(&key)
                        .is_some_and(|e| e.last_access.load(Ordering::Relaxed) == stamp)
                        && let Some(entry) = guard.remove(&key)
                    {
                        let removed = std::mem::replace(&mut *entry.bytes.lock().unwrap(), 0);
                        total_bytes.fetch_sub(removed, Ordering::Relaxed);
                        retired.push(entry);
                    }
                }
            }
            drop(retired);
        }
        if total_bytes.load(Ordering::Relaxed) <= budget {
            over_budget_logged.store(false, Ordering::Relaxed);
            return;
        }
        let headroom = (budget / 64).min(32 * 1024 * 1024);
        let target = budget.saturating_sub(headroom);
        let mut rasters = if let Ok(guard) = slots.try_read() {
            guard
                .values()
                .filter_map(|entry| {
                    let TileSlot::Ready(tile) = &entry.slot else {
                        return None;
                    };
                    let terrain = (tile.as_ref() as &dyn std::any::Any)
                        .downcast_ref::<super::TerrainTile>()?;
                    let super::TerrainStorage::Tiled(raster) = &terrain.storage else {
                        return None;
                    };
                    if Arc::as_ptr(raster) as usize == self.active_raster_ptr {
                        return None;
                    }
                    Some((
                        entry.last_access.load(Ordering::Relaxed),
                        Arc::clone(raster),
                    ))
                })
                .collect::<Vec<_>>()
        } else {
            return;
        };
        rasters.sort_unstable_by_key(|(stamp, _)| *stamp);
        for (_, raster) in rasters {
            let current = total_bytes.load(Ordering::Relaxed);
            if current <= target {
                break;
            }
            raster.trim_excess_bytes(current - target);
        }
        if total_bytes.load(Ordering::Relaxed) <= budget {
            over_budget_logged.store(false, Ordering::Relaxed);
        }
    }
}

/// Byte-budgeted, LRU-evicting cache of decoded tiles with in-flight fetch claims.
///
/// All methods take `&self` and are safe from any thread. `slots` is the only lock
/// held across eviction; `in_flight` is always taken before `slots`.
pub struct TileStore<K, T> {
    identity: u64,
    /// Log prefix, e.g. "Terrain 3DEP-10m".
    label: &'static str,
    slots: Arc<RwLock<HashMap<K, SlotEntry<T>>>>,
    in_flight: Arc<Mutex<HashSet<K>>>,
    in_flight_cvar: Arc<Condvar>,
    access_counter: AtomicU64,
    total_bytes: Arc<AtomicUsize>,
    budget_bytes: Arc<AtomicUsize>,
    automatic_cache: Arc<AtomicBool>,
    memory: Arc<crate::engine::decoded_memory::Budget>,
    /// Bumped whenever a Ready tile is inserted, so consumers that cache
    /// derived results (overlays, link evaluations) can notice new data.
    ready_generation: Arc<AtomicU64>,
    /// Set while the working set is held over budget, so the explanation is
    /// logged on each transition rather than on every insert.
    over_budget_logged: Arc<AtomicBool>,
    /// Normally `EVICTION_GRACE_SECS`; a field so tests can exercise both
    /// sides of the grace period without sleeping.
    eviction_grace_secs: Arc<AtomicU64>,
    /// Keys whose cached file was missing, with when to check the disk again.
    absent_on_disk: RwLock<HashMap<K, Instant>>,
    /// The file each disk-decoded tile came from, stamped before decoding.
    decoded_from: RwLock<HashMap<K, (PathBuf, FileStamp)>>,
    /// A link worker can share validated payloads with its originating cache.
    /// Weak ownership prevents a finished worker from retaining a whole desktop cache.
    validated_parent: Option<Weak<Self>>,
}

impl<K: Copy + Eq + Hash + Send + Sync + 'static, T: Send + Sync + 'static> TileStore<K, T> {
    pub fn new(label: &'static str, budget_bytes: usize) -> Self {
        Self {
            identity: NEXT_STORE_ID.fetch_add(1, Ordering::Relaxed),
            label,
            slots: Arc::new(RwLock::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            in_flight_cvar: Arc::new(Condvar::new()),
            access_counter: AtomicU64::new(0),
            total_bytes: Arc::new(AtomicUsize::new(0)),
            budget_bytes: Arc::new(AtomicUsize::new(budget_bytes)),
            automatic_cache: Arc::new(AtomicBool::new(false)),
            memory: crate::engine::decoded_memory::budget(),
            ready_generation: Arc::new(AtomicU64::new(0)),
            over_budget_logged: Arc::new(AtomicBool::new(false)),
            eviction_grace_secs: Arc::new(AtomicU64::new(EVICTION_GRACE_SECS)),
            absent_on_disk: RwLock::new(HashMap::new()),
            decoded_from: RwLock::new(HashMap::new()),
            validated_parent: None,
        }
    }

    /// Notes that `key` was decoded from `path`, which had `before` when the
    /// decode started. A file that changed meanwhile is not recorded.
    pub(super) fn record_decoded_from(&self, key: K, path: &Path, before: FileStamp) {
        let mut decoded_from = self.decoded_from.write().unwrap();
        if FileStamp::of(path) == Some(before) {
            decoded_from.insert(key, (path.to_path_buf(), before));
        } else {
            decoded_from.remove(&key);
        }
    }

    /// Ready tiles whose file still carries the stamp it was decoded from.
    fn current_disk_tiles(&self) -> Vec<AdoptedTile<K, T>> {
        let decoded_from = self.decoded_from.read().unwrap().clone();
        let slots = self.slots.read().unwrap();
        let mut tiles = decoded_from
            .into_iter()
            .filter_map(|(key, (path, stamp))| {
                let entry = slots.get(&key)?;
                let TileSlot::Ready(tile) = &entry.slot else {
                    return None;
                };
                let bytes = *entry.bytes.lock().unwrap();
                Some(AdoptedTile {
                    key,
                    tile: Arc::clone(tile),
                    bytes,
                    path,
                    stamp,
                    last_access: entry.last_access.load(Ordering::Relaxed),
                    last_access_secs: entry.last_access_secs.load(Ordering::Relaxed),
                })
            })
            .collect::<Vec<_>>();
        drop(slots);
        tiles.retain(|t| FileStamp::of(&t.path) == Some(t.stamp));
        tiles.sort_unstable_by_key(|t| t.last_access);
        tiles
    }

    /// One current payload, with filesystem validation outside cache locks.
    /// This must only run on the worker path, never a UI `lookup`.
    fn current_disk_tile(&self, key: K) -> Option<AdoptedTile<K, T>> {
        let (path, stamp) = self.decoded_from.read().unwrap().get(&key)?.clone();
        let (tile, bytes, last_access, last_access_secs) = {
            let slots = self.slots.read().unwrap();
            let entry = slots.get(&key)?;
            let TileSlot::Ready(tile) = &entry.slot else {
                return None;
            };
            (
                tile.clone(),
                *entry.bytes.lock().unwrap(),
                entry.last_access.load(Ordering::Relaxed),
                entry.last_access_secs.load(Ordering::Relaxed),
            )
        };
        (FileStamp::of(&path) == Some(stamp)).then_some(AdoptedTile {
            key,
            tile,
            bytes,
            path,
            stamp,
            last_access,
            last_access_secs,
        })
    }

    fn borrow_parent_tile(&self, key: K) -> Option<(TileSlot<T>, usize)> {
        let parent = self.validated_parent.as_ref()?.upgrade()?;
        let adopted = parent.current_disk_tile(key)?;
        // Count real reuse as access in the desktop LRU as well as this worker.
        let _ = parent.lookup(&key);
        self.record_decoded_from(key, &adopted.path, adopted.stamp);
        Some((TileSlot::Ready(adopted.tile), adopted.bytes))
    }

    fn return_tile_to_parent(&self, key: K) {
        if let Some(parent) = self.validated_parent.as_ref().and_then(Weak::upgrade)
            && let Some(tile) = self.current_disk_tile(key)
        {
            // Same Arc, not another raster allocation. This happens before the
            // worker can evict the tile, rather than waiting hours for job exit.
            parent.adopt(vec![tile], false);
        }
    }

    /// Inserts `tiles` as Ready entries. Without `replace`, keys this store already
    /// holds (in any state) are left alone.
    fn adopt(&self, tiles: Vec<AdoptedTile<K, T>>, replace: bool) {
        for adopted in tiles {
            if !replace && self.slots.read().unwrap().contains_key(&adopted.key) {
                continue;
            }
            self.decoded_from
                .write()
                .unwrap()
                .insert(adopted.key, (adopted.path, adopted.stamp));
            self.insert_slot_with_access(
                adopted.key,
                TileSlot::Ready(adopted.tile),
                adopted.bytes,
                Some((adopted.last_access, adopted.last_access_secs)),
            );
        }
    }

    /// `fork_empty`, starting from this store's disk-decoded tiles whose file
    /// is unchanged. A persistent link result must describe the files on disk,
    /// and those tiles are exactly what decoding the files again would give;
    /// a replaced or evicted file is decoded afresh.
    pub(super) fn fork_with_current_disk_tiles(self: &Arc<Self>, budget_bytes: usize) -> Self {
        let mut fresh = self.fork_empty(budget_bytes);
        fresh.validated_parent = Some(Arc::downgrade(self));
        fresh.adopt(self.current_disk_tiles(), true);
        fresh
    }

    /// Keeps tiles a worker store decoded from unchanged files, so the next
    /// worker forked from this store starts with them.
    pub(super) fn adopt_current_disk_tiles(&self, worker: &Self) {
        self.adopt(worker.current_disk_tiles(), false);
    }

    /// Whether `key`'s cached file exists, as reported by `exists`. A missing
    /// file is remembered for `ABSENT_FILE_RECHECK` so per-pixel cache-only
    /// lookups do not repeat the filesystem check; present files are never
    /// remembered, since their tile is decoded into this store next.
    pub fn file_on_disk(&self, key: &K, exists: impl FnOnce() -> bool) -> bool {
        let now = Instant::now();
        if self
            .absent_on_disk
            .read()
            .unwrap()
            .get(key)
            .is_some_and(|recheck_at| now < *recheck_at)
        {
            return false;
        }
        let present = exists();
        let mut absent = self.absent_on_disk.write().unwrap();
        if present {
            absent.remove(key);
        } else {
            absent.retain(|_, recheck_at| now < *recheck_at);
            absent.insert(*key, now + ABSENT_FILE_RECHECK);
        }
        present
    }

    /// Independent decoded generation with the same acquisition claims and waiters.
    pub(super) fn fork_empty(&self, budget_bytes: usize) -> Self {
        let mut fresh = Self::new(self.label, budget_bytes);
        fresh.memory = self.memory.clone();
        fresh.automatic_cache.store(
            self.automatic_cache.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        fresh.access_counter.store(
            self.access_counter.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        fresh.over_budget_logged.store(
            self.over_budget_logged.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        fresh.in_flight = self.in_flight.clone();
        fresh.in_flight_cvar = self.in_flight_cvar.clone();
        fresh
    }

    #[cfg(test)]
    fn set_eviction_grace_secs(&self, secs: u64) {
        self.eviction_grace_secs.store(secs, Ordering::Relaxed);
    }

    pub(super) fn identity(&self) -> u64 {
        self.identity
    }

    /// Count of Ready inserts so far; a change means derived caches may be stale.
    pub fn ready_generation(&self) -> u64 {
        self.ready_generation.load(Ordering::Acquire)
    }

    pub fn set_budget_bytes(&self, budget: usize) {
        self.budget_bytes.store(budget, Ordering::Relaxed);
    }

    pub fn set_automatic_cache(&self, automatic: bool) {
        self.automatic_cache.store(automatic, Ordering::Relaxed);
    }

    /// Register a weak participant, so background trimming cannot keep a worker alive.
    pub(super) fn managed(self) -> Arc<Self>
    where
        K: Send + Sync + 'static,
    {
        let store = Arc::new(self);
        crate::engine::decoded_memory::register_cache(&store, Self::trim_idle);
        store
    }

    pub(super) fn with_limits(label: &'static str, limits: FetchLimits) -> Arc<Self>
    where
        K: Send + Sync + 'static,
    {
        let store = Self::new(label, limits.cache_budget_bytes);
        store.set_automatic_cache(limits.automatic_cache);
        store.managed()
    }

    fn effective_budget(&self) -> usize {
        if self.automatic_cache.load(Ordering::Relaxed) {
            self.memory
                .allowance(self.cached_bytes() as u64)
                .min(usize::MAX as u64) as usize
        } else {
            self.budget_bytes.load(Ordering::Relaxed)
        }
    }

    pub(super) fn trim_idle(&self) {
        // Trimming and dropping large buffers belongs on this background thread.
        // Avoid delaying a provider which is currently publishing a tile.
        let budget = self.effective_budget();
        let tiled = if let Ok(slots) = self.slots.try_read() {
            slots
                .values()
                .filter_map(|entry| {
                    let TileSlot::Ready(tile) = &entry.slot else {
                        return None;
                    };
                    let terrain = (tile.as_ref() as &dyn std::any::Any)
                        .downcast_ref::<super::TerrainTile>()?;
                    let super::TerrainStorage::Tiled(raster) = &terrain.storage else {
                        return None;
                    };
                    Some(Arc::clone(raster))
                })
                .collect::<Vec<_>>()
        } else {
            return;
        };
        let automatic = self.automatic_cache.load(Ordering::Relaxed);
        let limit = if automatic {
            self.memory.target_bytes().min(usize::MAX as u64) as usize
        } else {
            self.budget_bytes.load(Ordering::Relaxed)
        };
        for raster in tiled {
            raster.set_automatic_cache(automatic);
            raster.set_cache_limit(limit);
        }
        if self.cached_bytes() <= budget {
            self.over_budget_logged.store(false, Ordering::Relaxed);
            return;
        }
        let mut candidates = if let Ok(slots) = self.slots.try_read() {
            self.eviction_candidates(&slots, None)
        } else {
            return;
        };
        candidates.sort_unstable_by_key(|(_, stamp)| *stamp);
        let more = candidates.len() > 16;
        candidates.truncate(16);
        let retired = if let Ok(mut slots) = self.slots.try_write() {
            self.evict_candidates(&mut slots, budget, candidates)
        } else {
            return;
        };
        drop(retired);
        if self.cached_bytes() > budget && !more {
            self.trim_tiled_blocks_lru(budget, None);
        }
        self.finish_trim_logging(budget, more);
    }

    fn trim_tiled_blocks_lru(&self, target_bytes: usize, protected_raster_ptr: Option<usize>) {
        if self.cached_bytes() <= target_bytes {
            return;
        }
        let mut rasters = if let Ok(slots) = self.slots.try_read() {
            slots
                .values()
                .filter_map(|entry| {
                    let TileSlot::Ready(tile) = &entry.slot else {
                        return None;
                    };
                    let terrain = (tile.as_ref() as &dyn std::any::Any)
                        .downcast_ref::<super::TerrainTile>()?;
                    let super::TerrainStorage::Tiled(raster) = &terrain.storage else {
                        return None;
                    };
                    let is_protected = protected_raster_ptr == Some(Arc::as_ptr(raster) as usize);
                    let stamp = entry.last_access.load(Ordering::Relaxed);
                    Some(((is_protected, stamp), Arc::clone(raster)))
                })
                .collect::<Vec<_>>()
        } else {
            return;
        };
        rasters.sort_unstable_by_key(|(order, _)| *order);
        for (_, raster) in rasters {
            let cached = self.cached_bytes();
            if cached <= target_bytes {
                break;
            }
            raster.trim_excess_bytes(cached - target_bytes);
        }
    }

    /// Decoded tile bytes currently held. May exceed the budget when the
    /// active working set does — see `EVICTION_GRACE_SECS`.
    pub fn cached_bytes(&self) -> usize {
        self.total_bytes.load(Ordering::Relaxed)
    }

    /// Probes the cache and refreshes the tile's LRU/grace stamps. Never blocks on a
    /// fetch and never starts one; an expired failure is dropped and reported as a miss.
    pub fn lookup(&self, key: &K) -> TileLookup<T> {
        let mut expired = false;
        {
            let slots = self.slots.read().unwrap();
            if let Some(entry) = slots.get(key) {
                entry.last_access.store(
                    self.access_counter.fetch_add(1, Ordering::Relaxed) + 1,
                    Ordering::Relaxed,
                );
                match &entry.slot {
                    TileSlot::Ready(t) => {
                        // Only Ready tiles are eviction candidates, so only
                        // they need the wall-clock stamp.
                        entry
                            .last_access_secs
                            .store(current_time_secs(), Ordering::Relaxed);
                        return TileLookup::Ready(t.clone());
                    }
                    TileSlot::NoData => return TileLookup::NoData,
                    TileSlot::Failed { retry_after } => {
                        if current_time_secs() < *retry_after {
                            return TileLookup::FailedPending;
                        }
                        expired = true;
                    }
                }
            }
        }

        if expired {
            // The failure's retry window has elapsed: drop the stale entry so
            // a fresh attempt can begin.
            let mut slots = self.slots.write().unwrap();
            let still_expired = matches!(
                slots.get(key),
                Some(SlotEntry { slot: TileSlot::Failed { retry_after }, .. })
                    if current_time_secs() >= *retry_after
            );
            if still_expired && let Some(e) = slots.remove(key) {
                let removed = std::mem::replace(&mut *e.bytes.lock().unwrap(), 0);
                self.total_bytes.fetch_sub(removed, Ordering::Relaxed);
            }
        }

        if self.in_flight.lock().unwrap().contains(key) {
            TileLookup::InFlight
        } else {
            TileLookup::Miss
        }
    }

    /// Claim the fetch for `key`. Returns `None` if another thread already
    /// holds the claim or has completed the fetch in the meantime.
    pub fn try_begin_fetch(self: &Arc<Self>, key: K) -> Option<FetchGuard<K, T>> {
        let mut in_flight = self.in_flight.lock().unwrap();
        if in_flight.contains(&key) {
            return None;
        }
        if self.slots.read().unwrap().contains_key(&key) {
            return None;
        }
        in_flight.insert(key);
        Some(FetchGuard {
            store: self.clone(),
            key,
        })
    }

    /// Block until the shared fetch finishes, or this caller is canceled.
    /// Canceling a waiter leaves the owner's download intact.
    pub fn wait_while_in_flight(&self, key: &K) -> bool {
        let mut in_flight = self.in_flight.lock().unwrap();
        while in_flight.contains(key) {
            if !crate::engine::download_tracker::current_task_active() {
                return false;
            }
            let (guard, _) = self
                .in_flight_cvar
                .wait_timeout(in_flight, Duration::from_millis(200))
                .unwrap();
            in_flight = guard;
        }
        true
    }

    /// Stores `slot` for `key` (`bytes` is its decoded size) and evicts to the budget.
    /// The just-inserted key is never the eviction victim.
    fn insert_slot(&self, key: K, slot: TileSlot<T>, bytes: usize) {
        self.insert_slot_with_access(key, slot, bytes, None);
    }

    fn insert_slot_with_access(
        &self,
        key: K,
        slot: TileSlot<T>,
        bytes: usize,
        access: Option<(u64, u64)>,
    ) {
        let entry_bytes = Arc::new(Mutex::new(bytes));
        if let TileSlot::Ready(tile) = &slot {
            if let Some(terrain) =
                (tile.as_ref() as &dyn std::any::Any).downcast_ref::<super::TerrainTile>()
                && let super::TerrainStorage::Tiled(raster) = &terrain.storage
            {
                raster.set_automatic_cache(self.automatic_cache.load(Ordering::Relaxed));
                raster.set_cache_limit(if self.automatic_cache.load(Ordering::Relaxed) {
                    self.memory.target_bytes().min(usize::MAX as u64) as usize
                } else {
                    self.budget_bytes.load(Ordering::Relaxed)
                });
                raster.attach_content_generation(Arc::downgrade(&self.ready_generation));
                self.memory.track_allocation(
                    tile,
                    (1, Arc::as_ptr(raster) as usize),
                    raster.metadata_bytes() as u64,
                );
            } else {
                self.memory.track(tile, bytes as u64);
            }
        }
        let content_changed = matches!(slot, TileSlot::Ready(_) | TileSlot::NoData);
        if matches!(slot, TileSlot::Ready(_)) {
            self.absent_on_disk.write().unwrap().remove(&key);
        }
        // Ledger scanning happens before acquiring a lock used by map readers.
        let resident = self.memory.resident_bytes();
        let target = self.memory.target_bytes();
        let mut slots = self.slots.write().unwrap();
        let (stamp, now) = match access {
            Some((stamp, secs)) => {
                self.access_counter.fetch_max(stamp, Ordering::Relaxed);
                (stamp, secs)
            }
            None => (
                self.access_counter.fetch_add(1, Ordering::Relaxed) + 1,
                current_time_secs(),
            ),
        };
        let ready_tile = match &slot {
            TileSlot::Ready(tile) => Some(Arc::clone(tile)),
            _ => None,
        };
        let old = slots.insert(
            key,
            SlotEntry {
                slot,
                bytes: Arc::clone(&entry_bytes),
                last_access: AtomicU64::new(stamp),
                last_access_secs: AtomicU64::new(now),
            },
        );
        if let Some(old) = &old {
            let removed = std::mem::replace(&mut *old.bytes.lock().unwrap(), 0);
            self.total_bytes.fetch_sub(removed, Ordering::Relaxed);
        }
        self.total_bytes.fetch_add(bytes, Ordering::Relaxed);
        let mut active_raster_ptr = None;
        if let Some(tile) = &ready_tile
            && let Some(terrain_tile) =
                (tile.as_ref() as &dyn std::any::Any).downcast_ref::<super::TerrainTile>()
        {
            active_raster_ptr = terrain_tile.tiled_raster_ptr();
            let reclaim = active_raster_ptr.map(|ptr| {
                let reclaimer = StoreReclaimer {
                    slots: Arc::downgrade(&self.slots),
                    total_bytes: Arc::downgrade(&self.total_bytes),
                    budget_bytes: Arc::downgrade(&self.budget_bytes),
                    automatic_cache: Arc::downgrade(&self.automatic_cache),
                    memory: Arc::downgrade(&self.memory),
                    eviction_grace_secs: Arc::downgrade(&self.eviction_grace_secs),
                    over_budget_logged: Arc::downgrade(&self.over_budget_logged),
                    active_raster_ptr: ptr,
                };
                Arc::new(move || reclaimer.reclaim()) as Arc<dyn Fn() + Send + Sync>
            });
            terrain_tile.attach_store_accounting(
                Arc::downgrade(&entry_bytes),
                Arc::downgrade(&self.total_bytes),
                Arc::downgrade(&self.memory),
                Arc::as_ptr(tile) as usize,
                reclaim,
            );
        }

        let budget = if self.automatic_cache.load(Ordering::Relaxed) {
            target
                .saturating_sub(resident.saturating_sub(self.cached_bytes() as u64))
                .min(usize::MAX as u64) as usize
        } else {
            self.budget_bytes.load(Ordering::Relaxed)
        };
        let mut candidates = if self.cached_bytes() > budget {
            self.eviction_candidates(&slots, Some(key))
        } else {
            Vec::new()
        };
        candidates.sort_unstable_by_key(|(_, stamp)| *stamp);
        let retired = self.evict_candidates(&mut slots, budget, candidates);
        if content_changed {
            self.ready_generation.fetch_add(1, Ordering::Release);
        }
        drop(slots);
        if content_changed {
            wake_scenes();
        }
        // Free large decoded buffers only after readers can acquire the store.
        drop(old);
        drop(retired);
        if self.cached_bytes() > budget {
            self.trim_tiled_blocks_lru(budget, active_raster_ptr);
        }
        self.finish_trim_logging(budget, false);
    }

    fn eviction_candidates(
        &self,
        slots: &HashMap<K, SlotEntry<T>>,
        inserted: Option<K>,
    ) -> Vec<(K, u64)> {
        // Evict least-recently-used Ready tiles until within budget, skipping
        // any tile still inside its grace period. Marker entries
        // (NoData/Failed) are tiny and never evicted.
        let now = current_time_secs();
        let grace = self.eviction_grace_secs.load(Ordering::Relaxed);
        slots
            .iter()
            .filter(|(k, e)| Some(**k) != inserted && matches!(e.slot, TileSlot::Ready(_)))
            .filter(|(_, e)| {
                now.saturating_sub(e.last_access_secs.load(Ordering::Relaxed)) >= grace
            })
            .map(|(k, e)| (*k, e.last_access.load(Ordering::Relaxed)))
            .collect()
    }

    fn evict_candidates(
        &self,
        slots: &mut HashMap<K, SlotEntry<T>>,
        budget: usize,
        candidates: Vec<(K, u64)>,
    ) -> Vec<SlotEntry<T>> {
        let mut retired = Vec::new();
        for (key, stamp) in candidates {
            if self.cached_bytes() <= budget {
                break;
            }
            // Readers can refresh access between the background snapshot and
            // this write lock. Never evict a tile touched since the snapshot.
            if slots
                .get(&key)
                .is_some_and(|entry| entry.last_access.load(Ordering::Relaxed) == stamp)
                && let Some(entry) = slots.remove(&key)
            {
                let removed = std::mem::replace(&mut *entry.bytes.lock().unwrap(), 0);
                self.total_bytes.fetch_sub(removed, Ordering::Relaxed);
                retired.push(entry);
            }
        }
        retired
    }

    fn finish_trim_logging(&self, budget: usize, more: bool) {
        if self.cached_bytes() <= budget {
            self.over_budget_logged.store(false, Ordering::Relaxed);
        } else if !more && !self.over_budget_logged.swap(true, Ordering::Relaxed) {
            eprintln!(
                "[{}] Active tiles ({} MB) exceed the {} MB {} cache allowance; keeping them resident. \
                 Evicting them would only force an immediate re-decode. Reduce the coverage \
                 range or raise the tile cache budget to avoid this.",
                self.label,
                self.total_bytes.load(Ordering::Relaxed) / (1024 * 1024),
                budget / (1024 * 1024),
                if self.automatic_cache.load(Ordering::Relaxed) {
                    "automatic"
                } else {
                    "manual"
                }
            );
        }
    }

    #[cfg(test)]
    fn trim_candidates(
        &self,
        slots: &mut HashMap<K, SlotEntry<T>>,
        budget: usize,
        candidates: Vec<(K, u64)>,
        more: bool,
    ) -> Vec<SlotEntry<T>> {
        let retired = self.evict_candidates(slots, budget, candidates);
        self.finish_trim_logging(budget, more);
        retired
    }

    /// Releases the active-working-set grace period for `key` while preserving
    /// its LRU ordering and keeping it resident unless the store needs space.
    pub fn release_grace(&self, key: &K) {
        if let Some(entry) = self.slots.read().unwrap().get(key) {
            entry.last_access_secs.store(0, Ordering::Relaxed);
        }
    }

    /// Forgets `key` in every state (tile, marker, disk-presence and decode records).
    pub fn clear(&self, key: &K) {
        self.absent_on_disk.write().unwrap().remove(key);
        self.decoded_from.write().unwrap().remove(key);
        let mut slots = self.slots.write().unwrap();
        if let Some(e) = slots.remove(key) {
            let removed = std::mem::replace(&mut *e.bytes.lock().unwrap(), 0);
            self.total_bytes.fetch_sub(removed, Ordering::Relaxed);
        }
        self.ready_generation.fetch_add(1, Ordering::Release);
        drop(slots);
        wake_scenes();
    }

    /// Snapshot of every known tile, with in-flight keys reported as `Downloading`.
    pub fn statuses(&self) -> Vec<(K, TileStatusKind)> {
        let now = current_time_secs();
        let mut out = Vec::new();
        {
            let slots = self.slots.read().unwrap();
            for (k, e) in slots.iter() {
                let kind = match &e.slot {
                    TileSlot::Ready(_) => TileStatusKind::Ready,
                    TileSlot::NoData => TileStatusKind::NoData,
                    TileSlot::Failed { retry_after } => TileStatusKind::Failed {
                        retry_in_secs: retry_after.saturating_sub(now),
                    },
                };
                out.push((*k, kind));
            }
        }
        for k in self.in_flight.lock().unwrap().iter() {
            out.push((*k, TileStatusKind::Downloading));
        }
        out
    }
}

/// What a provider load ultimately produced for the caller.
pub enum TileFetchResult<T> {
    Ready(Arc<T>),
    /// Confirmed absent upstream — callers may substitute a default (e.g.
    /// ocean for GLO-30) with confidence.
    NoData,
    /// A fetch is in flight (or the caller declined to block for it). The
    /// tile may well arrive shortly.
    Pending,
    /// The last fetch failed and the retry window hasn't elapsed. Callers
    /// with a fallback source should use it.
    Failed,
}

pub(super) fn load_scene_tiff_dependency<K>(
    store: &TileStore<K, super::TerrainTile>,
    key: K,
    path: &std::path::Path,
    bounds: super::RasterBounds,
    spacing_m: f64,
) -> TileFetchResult<super::TerrainTile>
where
    K: Copy + Eq + Hash + Send + Sync + 'static,
{
    let resident = match store.lookup(&key) {
        TileLookup::Ready(tile) => Some(tile),
        TileLookup::NoData => return TileFetchResult::NoData,
        TileLookup::InFlight => return TileFetchResult::Pending,
        _ => None,
    };
    if !path.is_file() {
        return resident.map_or(TileFetchResult::Failed, TileFetchResult::Ready);
    }
    let Ok(_decoder) = SCENE_DECODER.try_lock() else {
        return TileFetchResult::Pending;
    };
    super::geotiff::load_scene_tile(path, bounds, spacing_m)
        .map(Arc::new)
        .or(resident)
        .map_or(TileFetchResult::Failed, TileFetchResult::Ready)
}

/// Inspect a cache dependency and, if a local file exists, decode it on this
/// worker. A competing acquisition returns Pending without spawning or waiting.
pub(super) fn load_scene_dependency<K, T>(
    store: &Arc<TileStore<K, T>>,
    key: K,
    exists: impl FnOnce() -> bool,
    decode: impl FnOnce() -> Option<(TileSlot<T>, usize)>,
) -> TileFetchResult<T>
where
    K: Copy + Eq + Hash + Send + Sync + 'static,
    T: Send + Sync + 'static,
{
    match store.lookup(&key) {
        TileLookup::Ready(tile) => return TileFetchResult::Ready(tile),
        TileLookup::NoData => return TileFetchResult::NoData,
        TileLookup::FailedPending => return TileFetchResult::Failed,
        TileLookup::InFlight => return TileFetchResult::Pending,
        TileLookup::Miss => {}
    }
    if !store.file_on_disk(&key, exists) {
        return TileFetchResult::Failed;
    }
    let Ok(_decoder) = SCENE_DECODER.try_lock() else {
        return TileFetchResult::Pending;
    };
    let Some(guard) = store.try_begin_fetch(key) else {
        return TileFetchResult::Pending;
    };
    let Some((slot, bytes)) = decode() else {
        return TileFetchResult::Failed;
    };
    let result = match &slot {
        TileSlot::Ready(tile) => TileFetchResult::Ready(Arc::clone(tile)),
        TileSlot::NoData => TileFetchResult::NoData,
        TileSlot::Failed { .. } => TileFetchResult::Failed,
    };
    guard.complete(slot, bytes);
    result
}

/// Cache-then-fetch state machine shared by all providers.
///
/// Exactly one thread fetches a given key; blocking callers wait for it,
/// non-blocking callers get `Pending` immediately. When the key is
/// unclaimed, a blocking caller fetches inline while a non-blocking caller
/// spawns a background worker.
pub fn load_or_fetch<K, T, F>(
    store: &Arc<TileStore<K, T>>,
    key: K,
    allow_blocking: bool,
    fetch: F,
) -> TileFetchResult<T>
where
    K: Copy + Eq + Hash + Send + Sync + 'static,
    T: Send + Sync + 'static,
    F: FnOnce() -> (TileSlot<T>, usize) + Send + 'static,
{
    let mut fetch = Some(fetch);
    loop {
        match store.lookup(&key) {
            TileLookup::Ready(t) => return TileFetchResult::Ready(t),
            TileLookup::NoData => return TileFetchResult::NoData,
            TileLookup::FailedPending => return TileFetchResult::Failed,
            TileLookup::InFlight => {
                if allow_blocking {
                    if !store.wait_while_in_flight(&key) {
                        return TileFetchResult::Failed;
                    }
                    continue;
                }
                return TileFetchResult::Pending;
            }
            TileLookup::Miss => {
                let Some(guard) = store.try_begin_fetch(key) else {
                    // Lost the race; re-probe.
                    continue;
                };
                let fetch = fetch.take().expect("fetch closure consumed twice");
                let sharing_store = store.clone();
                // Keep stamp checks with the actual I/O, including on the
                // spawned branch. Nonblocking/UI cache probes remain I/O-free.
                let fetch = move || sharing_store.borrow_parent_tile(key).unwrap_or_else(fetch);
                if allow_blocking {
                    let (slot, bytes) = fetch();
                    let result = match &slot {
                        TileSlot::Ready(t) => TileFetchResult::Ready(t.clone()),
                        TileSlot::NoData => TileFetchResult::NoData,
                        TileSlot::Failed { .. } => TileFetchResult::Failed,
                    };
                    guard.complete(slot, bytes);
                    return result;
                } else {
                    std::thread::spawn(move || {
                        let (slot, bytes) = fetch();
                        guard.complete(slot, bytes);
                    });
                    return TileFetchResult::Pending;
                }
            }
        }
    }
}

/// RAII claim on an in-flight fetch. Dropping it (including on panic) releases
/// the claim and wakes waiters; call `complete` to publish the result first.
pub struct FetchGuard<K: Copy + Eq + Hash, T> {
    store: Arc<TileStore<K, T>>,
    key: K,
}

impl<K: Copy + Eq + Hash + Send + Sync + 'static, T: Send + Sync + 'static> FetchGuard<K, T> {
    /// Publishes the result; the claim is released as `self` drops.
    pub fn complete(self, slot: TileSlot<T>, bytes: usize) {
        self.store.insert_slot(self.key, slot, bytes);
        self.store.return_tile_to_parent(self.key);
        // Drop clears the in-flight claim and notifies waiters.
    }
}

impl<K: Copy + Eq + Hash, T> Drop for FetchGuard<K, T> {
    fn drop(&mut self) {
        let mut in_flight = self.store.in_flight.lock().unwrap();
        in_flight.remove(&self.key);
        self.store.in_flight_cvar.notify_all();
    }
}

/// Counting semaphore capping concurrent HTTP downloads; always at least one permit.
struct Semaphore {
    permits: Mutex<usize>,
    cvar: Condvar,
}

struct SemaphorePermit<'a> {
    sem: &'a Semaphore,
}

impl Semaphore {
    fn new(permits: usize) -> Self {
        Self {
            permits: Mutex::new(permits.max(1)),
            cvar: Condvar::new(),
        }
    }

    fn acquire(&self) -> SemaphorePermit<'_> {
        let mut permits = self.permits.lock().unwrap();
        while *permits == 0 {
            permits = self.cvar.wait(permits).unwrap();
        }
        *permits -= 1;
        SemaphorePermit { sem: self }
    }
}

impl Drop for SemaphorePermit<'_> {
    fn drop(&mut self) {
        *self.sem.permits.lock().unwrap() += 1;
        self.sem.cvar.notify_one();
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DownloadPolicy {
    pub max_attempts: u32,
    pub backoff_base: Duration,
    /// How long a tile stays negative-cached after all attempts fail.
    pub failure_ttl_secs: u64,
}

impl Default for DownloadPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            backoff_base: Duration::from_secs(1),
            failure_ttl_secs: 300,
        }
    }
}

pub enum FetchOutcome<V> {
    /// Body downloaded, validated, and committed to the destination path.
    Committed(V),
    /// Upstream definitively has no data for this tile.
    NoData,
    /// Transient failure; retry after the returned unix time.
    Transient { retry_after: u64 },
}

enum AttemptResult<V> {
    Committed(V),
    NoData,
    Failed(Outcome),
    Deferred(Duration),
}

enum ResolveResult {
    Href(String),
    NoData,
    Failed(Outcome),
}

pub struct Downloader {
    /// Log prefix, e.g. "Terrain 3DEP".
    label: &'static str,
    /// Download-tracker type string, e.g. "3DEP".
    tracker_type: &'static str,
    // A broken TLS or proxy configuration must not prevent offline startup.
    client: Option<Client>,
    semaphore: Semaphore,
    policy: DownloadPolicy,
    /// Total HTTP attempts made (exposed for the deduplication tests).
    pub download_attempts: AtomicUsize,
}

impl Downloader {
    pub fn new(
        label: &'static str,
        tracker_type: &'static str,
        client: impl Into<Option<Client>>,
        max_concurrent: usize,
    ) -> Self {
        Self {
            label,
            tracker_type,
            client: client.into(),
            semaphore: Semaphore::new(max_concurrent),
            policy: DownloadPolicy::default(),
            download_attempts: AtomicUsize::new(0),
        }
    }

    /// Download `url` to `dest`, with retries, bounded concurrency, progress
    /// tracking, and validation before commit.
    ///
    /// Blocks the calling thread (including backoff sleeps), so it must run on a
    /// worker. Cancellation and offline mode come back as an immediately-expired
    /// `Transient`.
    ///
    /// `validate` inspects the downloaded temp file and returns the decoded
    /// value, or `None` to reject the body as garbage. It may rewrite the temp
    /// file in place (e.g. to decompress it) — whatever it leaves there is
    /// what gets committed to `dest`.
    pub fn fetch<V>(
        &self,
        url: &str,
        dest: &Path,
        bounds: RasterBounds,
        resolution: &str,
        expected_bytes: Option<usize>,
        validate: &dyn Fn(&Path) -> Option<V>,
    ) -> FetchOutcome<V> {
        let urls = [url.to_string()];
        self.fetch_inner(
            &urls,
            dest,
            bounds,
            resolution,
            expected_bytes,
            validate,
            false,
        )
    }

    /// Like `fetch`, but tries equivalent mirrors in an order informed by source health.
    /// Try each eligible mirror before waiting to retry a transient failure.
    /// `urls` must all deliver the same tile in a format understood by `validate`.
    pub fn fetch_mirrors<V>(
        &self,
        urls: &[String],
        dest: &Path,
        bounds: RasterBounds,
        resolution: &str,
        expected_bytes: Option<usize>,
        validate: &dyn Fn(&Path) -> Option<V>,
    ) -> FetchOutcome<V> {
        self.fetch_inner(
            urls,
            dest,
            bounds,
            resolution,
            expected_bytes,
            validate,
            false,
        )
    }

    /// Like `fetch`, but for an ArcGIS `exportImage?...&f=json` URL: the server
    /// generates the raster and returns a JSON `{ "href": <url> }` pointing at
    /// the finished file, which we then download. This two-step path avoids the
    /// inline-`f=image` response-size limit and gateway timeout that reject
    /// larger tiles, letting us fetch tiles up to the generation ceiling.
    pub fn fetch_arcgis_json_export<V>(
        &self,
        json_url: &str,
        dest: &Path,
        bounds: RasterBounds,
        resolution: &str,
        expected_bytes: Option<usize>,
        validate: &dyn Fn(&Path) -> Option<V>,
    ) -> FetchOutcome<V> {
        let urls = [json_url.to_string()];
        self.fetch_inner(
            &urls,
            dest,
            bounds,
            resolution,
            expected_bytes,
            validate,
            true,
        )
    }

    // Shared body of the three public fetch entry points; `resolve_json` selects the
    // two-step ArcGIS export. Keeping fetch policy explicit here makes retry and mirror behavior
    // auditable at the two internal call sites.
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep request validation and the temporary and final destinations explicit across retries"
    )]
    fn fetch_inner<V>(
        &self,
        urls: &[String],
        dest: &Path,
        bounds: RasterBounds,
        resolution: &str,
        expected_bytes: Option<usize>,
        validate: &dyn Fn(&Path) -> Option<V>,
        resolve_json: bool,
    ) -> FetchOutcome<V> {
        use crate::engine::download_tracker as tracker;

        // Stable tracker id regardless of which mirror serves the tile.
        let Some(tracker_id) = urls
            .first()
            .filter(|_| self.client.is_some())
            .map(String::as_str)
        else {
            // No request was attempted. In particular this is not evidence
            // of a missing tile and must never enter the negative cache.
            return FetchOutcome::Transient {
                retry_after: retry_time(Duration::from_secs(self.policy.failure_ttl_secs)),
            };
        };
        let Some(ticket) = tracker::begin_download() else {
            // Offline mode rejects future downloads without creating a failed
            // tracker entry. The immediately-expired result lets a later
            // calculation retry as soon as the user goes back online.
            return FetchOutcome::Transient {
                retry_after: current_time_secs(),
            };
        };
        if !tracker::checkpoint(ticket) {
            return FetchOutcome::Transient {
                retry_after: current_time_secs(),
            };
        }

        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).unwrap_or_default();
        }
        let tmp = dest.with_extension("tmp");

        let sources: Vec<_> = urls
            .iter()
            .map(|url| Source::new(self.tracker_type, url).with_bounds(bounds))
            .collect();
        let ordered = source_health::weighted_order(tracker_id, &sources);
        let mut queue: VecDeque<_> = ordered.into_iter().map(|index| (index, 0)).collect();
        let mut misses: Vec<usize> = Vec::new();
        let mut unsuccessful = vec![false; urls.len()];
        let mut started = 0;
        let mut retries = 0;
        let mut earliest_retry: Option<u64> = None;
        let mut record_retry_time = |wait| {
            let deadline = retry_time(wait);
            earliest_retry = Some(earliest_retry.map_or(deadline, |old| old.min(deadline)));
        };
        while let Some((index, retry)) = queue.pop_front() {
            let url = &urls[index];
            let source = &sources[index];
            if retry > 0 && source.remaining().is_zero() {
                std::thread::sleep(self.policy.backoff_base * retry);
            }
            let result = self.attempt_once(
                ticket,
                source,
                tracker_id,
                url,
                &tmp,
                dest,
                validate,
                resolve_json,
                || {
                    started += 1;
                    tracker::register_download(
                        tracker_id.to_string(),
                        self.tracker_type.to_string(),
                        bounds,
                        resolution.to_string(),
                        expected_bytes,
                        Some(url.clone()),
                    );
                },
            );
            match result {
                AttemptResult::Committed(v) => {
                    for index in misses {
                        sources[index].confirm_expected_miss();
                    }
                    if unsuccessful
                        .iter()
                        .enumerate()
                        .any(|(earlier, &failed)| earlier != index && failed)
                    {
                        source.note("Alternate mirror supplied the data");
                    }
                    tracker::unregister_download(tracker_id);
                    return FetchOutcome::Committed(v);
                }
                AttemptResult::NoData => misses.push(index),
                AttemptResult::Failed(Outcome::Canceled) => {
                    if started > 0 {
                        tracker::unregister_download(tracker_id);
                    }
                    let _ = std::fs::remove_file(&tmp);
                    return FetchOutcome::Transient {
                        retry_after: current_time_secs(),
                    };
                }
                AttemptResult::Deferred(wait) => {
                    record_retry_time(wait);
                }
                AttemptResult::Failed(Outcome::LocalError) => break,
                AttemptResult::Failed(outcome) => {
                    let wait = source.remaining();
                    if !wait.is_zero() {
                        record_retry_time(wait);
                    } else if matches!(outcome, Outcome::Transport | Outcome::Http(500..=599))
                        && retries + 1 < self.policy.max_attempts
                    {
                        retries += 1;
                        queue.push_back((index, retries));
                    }
                }
            }
            unsuccessful[index] = true;
        }

        if misses.len() == urls.len() {
            tracker::unregister_download(tracker_id);
            return FetchOutcome::NoData;
        }
        if started > 0 {
            tracker::mark_download_failed_with_detail(
                tracker_id,
                format!("Tile unavailable after {started} request attempts."),
            );
        }
        // A provider outage is not a missing tile. Give deferred endpoints a chance
        // to recover as soon as their cooldown expires.
        FetchOutcome::Transient {
            retry_after: earliest_retry
                .unwrap_or_else(|| retry_time(Duration::from_secs(self.policy.failure_ttl_secs))),
        }
    }

    /// Resolve an ArcGIS `f=json` export URL to the href of the generated file,
    /// checked against [`href_is_same_origin`].
    fn resolve_export_href(&self, client: &Client, json_url: &str) -> ResolveResult {
        let resp = match client.get(json_url).send() {
            Ok(r) => r,
            Err(_) => return ResolveResult::Failed(Outcome::Transport),
        };
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return ResolveResult::NoData;
        }
        if !status.is_success() {
            // 504s here are the server exceeding its generation timeout.
            eprintln!(
                "[{}] Export request returned status: {}",
                self.label, status
            );
            return ResolveResult::Failed(source_health::http_outcome(status, resp.headers()));
        }
        let mut body = String::new();
        let body = match resp
            .take(MAX_EXPORT_METADATA_BYTES + 1)
            .read_to_string(&mut body)
        {
            Ok(_) if body.len() <= MAX_EXPORT_METADATA_BYTES as usize => body,
            Err(_) => return ResolveResult::Failed(Outcome::Transport),
            _ => {
                return ResolveResult::Failed(Outcome::InvalidData);
            }
        };
        match serde_json::from_str::<serde_json::Value>(&body) {
            Ok(v) => {
                if let Some(href) = v.get("href").and_then(|h| h.as_str()) {
                    if !href_is_same_origin(json_url, href) {
                        eprintln!(
                            "[{}] Export href {} does not belong to the host that was asked; refusing it",
                            self.label, href
                        );
                        return ResolveResult::Failed(Outcome::InvalidData);
                    }
                    ResolveResult::Href(href.to_string())
                } else {
                    // An ArcGIS error object, or unexpected JSON.
                    let msg = v
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(|m| m.as_str())
                        .unwrap_or("no href in export response");
                    eprintln!("[{}] Export did not yield a file: {}", self.label, msg);
                    let code = v
                        .get("error")
                        .and_then(|e| e.get("code"))
                        .and_then(|code| code.as_u64());
                    let outcome = match code {
                        Some(429) => Outcome::RateLimited(None),
                        Some(code @ 500..=599) => Outcome::Http(code as u16),
                        _ => Outcome::InvalidData,
                    };
                    ResolveResult::Failed(outcome)
                }
            }
            Err(_) => ResolveResult::Failed(Outcome::InvalidData),
        }
    }

    /// One download attempt, holding a concurrency permit for its duration. Writes to
    /// `tmp` and renames onto `dest` only after `validate` accepts the body.
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep request validation and the temporary and final destinations explicit across retries"
    )]
    fn attempt_once<V>(
        &self,
        ticket: crate::engine::download_tracker::DownloadTicket,
        source: &Source,
        tracker_id: &str,
        url: &str,
        tmp: &Path,
        dest: &Path,
        validate: &dyn Fn(&Path) -> Option<V>,
        resolve_json: bool,
        register: impl FnOnce(),
    ) -> AttemptResult<V> {
        use crate::engine::download_tracker as tracker;

        if tracker::control_state() == tracker::DownloadControlState::Running
            && let Err(wait) = source.check_deferral()
        {
            return AttemptResult::Deferred(wait);
        }
        let _permit = self.semaphore.acquire();
        if !tracker::checkpoint(ticket) {
            return AttemptResult::Failed(Outcome::Canceled);
        }
        // An earlier request can open the circuit while this worker waits for a permit.
        let attempt = match source.admit() {
            Ok(attempt) => attempt,
            Err(wait) => return AttemptResult::Deferred(wait),
        };
        register();
        let result = self.request_tile(ticket, tracker_id, url, tmp, dest, validate, resolve_json);
        if result.is_err()
            && (!tracker::is_cancel_generation_current(ticket.generation())
                || !tracker::current_task_active()
                || tracker::control_state() == tracker::DownloadControlState::Offline)
        {
            return AttemptResult::Failed(Outcome::Canceled);
        }
        match result {
            Ok(Some(value)) => {
                attempt.finish(Outcome::Success);
                AttemptResult::Committed(value)
            }
            Ok(None) => {
                attempt.finish(Outcome::Missing);
                AttemptResult::NoData
            }
            Err(outcome) => {
                attempt.finish(outcome);
                AttemptResult::Failed(outcome)
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Keep request validation and the temporary and final destinations explicit across retries"
    )]
    fn request_tile<V>(
        &self,
        ticket: crate::engine::download_tracker::DownloadTicket,
        tracker_id: &str,
        url: &str,
        tmp: &Path,
        dest: &Path,
        validate: &dyn Fn(&Path) -> Option<V>,
        resolve_json: bool,
    ) -> Result<Option<V>, Outcome> {
        use crate::engine::download_tracker as tracker;

        let client = self.client.as_ref().ok_or(Outcome::Transport)?;
        self.download_attempts.fetch_add(1, Ordering::Relaxed);
        DOWNLOAD_ATTEMPT_GENERATION.fetch_add(1, Ordering::Relaxed);
        let start_time = std::time::Instant::now();
        eprintln!("[{}] Downloading tile from {}...", self.label, url);

        // Two-step ArcGIS export: resolve the generated file's href first.
        let download_url = if resolve_json {
            match self.resolve_export_href(client, url) {
                ResolveResult::Href(h) => {
                    if !h.starts_with("https://") && !h.starts_with("http://") {
                        eprintln!(
                            "[{}] Refusing non-HTTP href from export JSON: {}",
                            self.label, h
                        );
                        return Err(Outcome::InvalidData);
                    }
                    h
                }
                ResolveResult::NoData => return Ok(None),
                ResolveResult::Failed(outcome) => return Err(outcome),
            }
        } else {
            url.to_string()
        };

        let mut response = match client.get(&download_url).send() {
            Ok(r) => r,
            Err(e) => {
                eprintln!(
                    "[{}] Download request failed: {:?} ({} ms)",
                    self.label,
                    e,
                    start_time.elapsed().as_millis()
                );
                return Err(Outcome::Transport);
            }
        };

        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            eprintln!(
                "[{}] Server returned 404: no data for this tile",
                self.label
            );
            return Ok(None);
        }
        if !status.is_success() {
            eprintln!(
                "[{}] Server returned status: {} ({} ms)",
                self.label,
                status,
                start_time.elapsed().as_millis()
            );
            return Err(source_health::http_outcome(status, response.headers()));
        }

        if response
            .content_length()
            .is_some_and(|total| total > MAX_TILE_DOWNLOAD_BYTES)
        {
            eprintln!(
                "[{}] Refusing oversized tile download from {}",
                self.label, download_url
            );
            return Err(Outcome::InvalidData);
        }

        if let Some(total) = response.content_length() {
            tracker::update_download_total_bytes(tracker_id, total as usize);
        }

        let mut file = match File::create(tmp) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("[{}] Failed to create temporary file: {:?}", self.label, e);
                return Err(Outcome::LocalError);
            }
        };

        // 64 KB rather than 16 KB: a ~400 MB bulk tile is millions of syscalls
        // either way, but four of these loops running at once is enough to
        // matter.
        let mut buffer = vec![0u8; 64 * 1024];
        let mut downloaded = 0usize;
        // Rate-limits the pause/cancel check and the progress publish; doing
        // either per chunk starves the UI thread on the tracker locks.
        let mut reporter = tracker::ProgressReporter::new(ticket, tracker_id);
        loop {
            match response.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if downloaded.saturating_add(n) as u64 > MAX_TILE_DOWNLOAD_BYTES {
                        drop(file);
                        let _ = std::fs::remove_file(tmp);
                        eprintln!("[{}] Tile download exceeded the size limit", self.label);
                        return Err(Outcome::InvalidData);
                    }
                    if file.write_all(&buffer[..n]).is_err() {
                        eprintln!("[{}] Failed to write to temp file", self.label);
                        let _ = std::fs::remove_file(tmp);
                        return Err(Outcome::LocalError);
                    }
                    downloaded += n;
                    if !reporter.tick(downloaded) {
                        drop(file);
                        let _ = std::fs::remove_file(tmp);
                        return Err(Outcome::Canceled);
                    }
                }
                Err(e) => {
                    eprintln!("[{}] Error reading response: {:?}", self.label, e);
                    let _ = std::fs::remove_file(tmp);
                    return Err(Outcome::Transport);
                }
            }
        }
        drop(file);
        reporter.finish(downloaded);

        match validate(tmp) {
            Some(v) => {
                // Compress on the way in. Elevation rasters arrive
                // uncompressed and fall to roughly a third of their delivered
                // size; doing it here means it happens once per tile, on a
                // download thread, rather than on every read.
                let stored = super::blob::compact(tmp)
                    .map(|saved| downloaded.saturating_sub(saved as usize))
                    .unwrap_or(downloaded);
                let _mutation = crate::engine::disk_cache::mutation_guard(dest);
                if publish_validated_download(tmp, dest).is_ok() {
                    eprintln!(
                        "[{}] Cached tile to disk: {:?}. Size: {} bytes (took {} ms).",
                        self.label,
                        dest.file_name().unwrap_or_default(),
                        downloaded,
                        start_time.elapsed().as_millis()
                    );
                    // Lets the disk budget schedule a background sweep once
                    // enough new data has landed. One atomic add per tile, and
                    // the stored size rather than the transferred one, so the
                    // sweep is paced by what is actually on disk.
                    crate::engine::disk_cache::note_file_written(dest, stored as u64);
                    Ok(Some(v))
                } else {
                    let _ = std::fs::remove_file(tmp);
                    eprintln!(
                        "[{}] Failed to rename temporary file to {:?}",
                        self.label, dest
                    );
                    Err(Outcome::LocalError)
                }
            }
            None => {
                eprintln!(
                    "[{}] Downloaded body failed validation ({} bytes), discarding",
                    self.label, downloaded
                );
                let _ = std::fs::remove_file(tmp);
                Err(Outcome::InvalidData)
            }
        }
    }
}

/// Whether an ArcGIS export response may redirect the download to `href`.
///
/// The two-step export path fetches whatever URL the server names, which makes
/// the response body a redirect the app follows without a redirect's usual
/// scrutiny. A tile server that is compromised -- or simply a mirror the user
/// pasted in -- could otherwise aim the fetch at an arbitrary host, including
/// one only reachable from inside the user's network. Requiring the same scheme
/// and host keeps the answer inside the origin the request was already going to
/// talk to, which is all the two-step handshake legitimately needs.
pub(crate) fn href_is_same_origin(request_url: &str, href: &str) -> bool {
    let (Ok(request), Ok(target)) = (reqwest::Url::parse(request_url), reqwest::Url::parse(href))
    else {
        return false;
    };
    target.scheme() == "https"
        && request.scheme() == target.scheme()
        && request.host_str().is_some()
        && request.host_str() == target.host_str()
}

/// Replace only after validation; a failed publication must preserve the old file.
fn publish_validated_download(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    std::fs::rename(tmp, dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mirror(
        status: &str,
        body: &'static str,
        retry_after: Option<u64>,
    ) -> (String, Arc<AtomicUsize>) {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let retry_header =
            retry_after.map_or_else(String::new, |seconds| format!("Retry-After: {seconds}\r\n"));
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{retry_header}\r\n{body}",
            body.len()
        );
        let requests = Arc::new(AtomicUsize::new(0));
        let received = Arc::clone(&requests);
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(1)))
                            .unwrap();
                        let mut reader = BufReader::new(&mut stream);
                        let mut line = String::new();
                        while let Ok(1..) = reader.read_line(&mut line) {
                            if line == "\r\n" {
                                received.fetch_add(1, Ordering::Relaxed);
                                let _ = stream.write_all(response.as_bytes());
                                break;
                            }
                            line.clear();
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("test mirror stopped: {error}"),
                }
            }
        });
        (format!("http://{address}/tile"), requests)
    }

    #[test]
    fn missing_http_client_never_marks_a_tile_absent_or_starts_io() {
        let downloader = Downloader::new("No HTTP", "No HTTP", None, 1);
        let scratch = tempfile::tempdir().unwrap();
        let dest = scratch.path().join("missing.tif");
        let result = downloader.fetch(
            "https://example.invalid/tile",
            &dest,
            RasterBounds {
                west: 0.,
                east: 1.,
                south: 0.,
                north: 1.,
            },
            "10m",
            None,
            &|_| Some(()),
        );
        assert!(matches!(result, FetchOutcome::Transient { .. }));
        assert_eq!(downloader.download_attempts.load(Ordering::Relaxed), 0);
        assert!(!dest.exists());
    }
    #[test]
    fn terrain_mirror_absence_requires_all_equivalent_mirrors_to_answer() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let downloader = Downloader::new(
            "Terrain mirror test",
            "Terrain mirror test",
            Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap(),
            1,
        );
        let scratch = tempfile::tempdir().unwrap();
        let bounds = RasterBounds {
            west: 0.0,
            east: 1.0,
            south: 0.0,
            north: 1.0,
        };
        let get = |urls: &[String], name: &str| {
            downloader.fetch_mirrors(
                urls,
                &scratch.path().join(name),
                bounds,
                "30m",
                None,
                &|p| {
                    std::fs::read(p)
                        .ok()
                        .filter(|bytes| bytes == b"valid terrain")
                },
            )
        };
        let (missing, missing_requests) = mirror("404 Not Found", "", None);
        let (working, _) = mirror("200 OK", "valid terrain", None);
        let (limited, limited_requests) = mirror("429 Too Many Requests", "", Some(60));
        let (also_missing, _) = mirror("404 Not Found", "", None);

        assert!(matches!(
            get(&[missing.clone(), working][..], "valid"),
            FetchOutcome::Committed(_)
        ));
        assert_eq!(
            std::fs::read(scratch.path().join("valid")).unwrap(),
            b"valid terrain"
        );
        assert!(matches!(
            get(&[missing.clone(), limited.clone()][..], "unknown"),
            FetchOutcome::Transient { .. }
        ));
        let missing_before = missing_requests.load(Ordering::Relaxed);
        let limited_before = limited_requests.load(Ordering::Relaxed);
        assert_eq!(limited_before, 1);
        assert!(matches!(
            get(
                &[
                    missing.replace("/tile", "/neighbor"),
                    limited.replace("/tile", "/neighbor"),
                ][..],
                "deferred"
            ),
            FetchOutcome::Transient { .. }
        ));
        assert!(missing_requests.load(Ordering::Relaxed) > missing_before);
        assert_eq!(
            limited_requests.load(Ordering::Relaxed),
            limited_before,
            "the neighboring tile should skip the rate-limited mirror"
        );
        assert!(matches!(
            get(&[missing, also_missing][..], "absent"),
            FetchOutcome::NoData
        ));
    }

    #[test]
    fn failed_download_publication_preserves_previous_source_file() {
        let directory = tempfile::tempdir().unwrap();
        let old = directory.path().join("source.tif");
        let missing = directory.path().join("missing.tmp");
        std::fs::write(&old, b"previous valid source").unwrap();
        assert!(publish_validated_download(&missing, &old).is_err());
        assert_eq!(std::fs::read(&old).unwrap(), b"previous valid source");
    }

    #[test]
    fn attached_tiled_raster_uses_source_cache_allowance() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("budget.tif");
        let pixels: Vec<f32> = (0..256 * 256).map(|i| 100.0 + i as f32).collect();
        let bytes = super::super::geotiff::tests::encode_predictor3_tiled_lzw_f32(
            256, 256, 32, 32, &pixels,
        );
        std::fs::write(&path, bytes).unwrap();
        let bounds = super::super::RasterBounds {
            west: 0.0,
            east: 1.0,
            south: 0.0,
            north: 1.0,
        };
        let tile = Arc::new(
            super::super::geotiff::load_geotiff_tile(&path, bounds, "budget-test").unwrap(),
        );
        let super::super::TerrainStorage::Tiled(raster) = &tile.storage else {
            panic!("expected tiled storage")
        };
        raster.set_cache_limit(4096);
        let store: TileStore<i32, super::super::TerrainTile> =
            TileStore::new("budget-test", 512 * 1024);
        store.insert_slot(1, TileSlot::Ready(tile.clone()), tile.mem_bytes());
        assert_eq!(raster.materialize_pixels().unwrap(), pixels);
        assert_eq!(raster.cached_block_count(), 64);
    }

    #[test]
    fn forked_decoded_stores_share_acquisition_claims_and_waiters() {
        let original: Arc<TileStore<i32, ()>> = Arc::new(TileStore::new("test", 1024));
        let fork = Arc::new(original.fork_empty(512));
        let claim = original.try_begin_fetch(1).unwrap();
        assert!(matches!(fork.lookup(&1), TileLookup::InFlight));
        assert!(fork.try_begin_fetch(1).is_none());
        let waiter = fork.clone();
        let thread = std::thread::spawn(move || waiter.wait_while_in_flight(&1));
        claim.complete(TileSlot::Ready(Arc::new(())), 1);
        assert!(thread.join().unwrap());
        assert!(matches!(original.lookup(&1), TileLookup::Ready(_)));
        assert!(matches!(fork.lookup(&1), TileLookup::Miss));
        assert!(fork.try_begin_fetch(1).is_some());
    }

    #[test]
    fn link_worker_reuses_tiles_published_after_the_fork() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("late.tif");
        std::fs::write(&path, b"late tile").unwrap();
        let main = Arc::new(TileStore::<i32, u8>::new("main", 64));
        let worker = Arc::new(main.fork_with_current_disk_tiles(1));
        let original = Arc::new(42);
        main.record_decoded_from(1, &path, FileStamp::of(&path).unwrap());
        main.insert_slot(1, TileSlot::Ready(original.clone()), 1);
        let decodes = Arc::new(AtomicUsize::new(0));
        let calls = decodes.clone();
        let result = load_or_fetch(&worker, 1, true, move || {
            calls.fetch_add(1, Ordering::Relaxed);
            (TileSlot::Ready(Arc::new(42)), 1)
        });
        assert_eq!(
            decodes.load(Ordering::Relaxed),
            0,
            "a late resident tile must not be decoded again"
        );
        assert!(matches!(result, TileFetchResult::Ready(tile) if Arc::ptr_eq(&tile, &original)));
    }

    #[test]
    fn simultaneous_main_and_link_worker_requests_share_one_decode_in_either_direction() {
        for worker_owns_decode in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("shared.tif");
            std::fs::write(&path, b"shared tile").unwrap();
            let main = Arc::new(TileStore::<i32, u8>::new("main", 64));
            let worker = Arc::new(main.fork_with_current_disk_tiles(64));
            let (owner, waiter) = if worker_owns_decode {
                (worker.clone(), main.clone())
            } else {
                (main.clone(), worker.clone())
            };
            let release = Arc::new(std::sync::Barrier::new(2));
            let decoder_release = release.clone();
            let (started, ready) = std::sync::mpsc::channel();
            let decodes = Arc::new(AtomicUsize::new(0));
            let owner_decodes = decodes.clone();
            let decoding_store = owner.clone();
            let owner_thread = std::thread::spawn(move || {
                load_or_fetch(&owner, 1, true, move || {
                    owner_decodes.fetch_add(1, Ordering::Relaxed);
                    decoding_store.record_decoded_from(1, &path, FileStamp::of(&path).unwrap());
                    started.send(()).unwrap();
                    decoder_release.wait();
                    (TileSlot::Ready(Arc::new(42)), 1)
                })
            });
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            let nonblocking = load_or_fetch(&waiter, 1, false, || {
                panic!("an in-flight owner must prevent a second nonblocking decode")
            });
            let waiter_decodes = decodes.clone();
            let waiter_thread = std::thread::spawn(move || {
                load_or_fetch(&waiter, 1, true, move || {
                    waiter_decodes.fetch_add(1, Ordering::Relaxed);
                    (TileSlot::Ready(Arc::new(42)), 1)
                })
            });
            release.wait();
            let owner_result = owner_thread.join().unwrap();
            let waiter_result = waiter_thread.join().unwrap();
            assert!(matches!(nonblocking, TileFetchResult::Pending));
            let (TileFetchResult::Ready(owner_tile), TileFetchResult::Ready(waiter_tile)) =
                (owner_result, waiter_result)
            else {
                panic!("both callers must receive the decoded tile")
            };
            assert_eq!(
                decodes.load(Ordering::Relaxed),
                1,
                "worker owns decode: {worker_owns_decode}"
            );
            assert!(Arc::ptr_eq(&owner_tile, &waiter_tile));
        }
    }

    #[test]
    fn link_worker_returns_tiles_before_lru_eviction_and_reuses_the_same_allocation() {
        let root = tempfile::tempdir().unwrap();
        let mut main = TileStore::<i32, u8>::new("main", 64);
        let memory = crate::engine::decoded_memory::test_budget(64);
        main.memory = memory.clone();
        let main = Arc::new(main);
        let worker = Arc::new(main.fork_with_current_disk_tiles(1));
        worker.set_eviction_grace_secs(0);
        let decodes = Arc::new(AtomicUsize::new(0));
        let load = |key| {
            let path = root.path().join(format!("{key}.tif"));
            let calls = decodes.clone();
            let decoding_store = worker.clone();
            load_or_fetch(&worker, key, true, move || {
                calls.fetch_add(1, Ordering::Relaxed);
                std::fs::write(&path, [key as u8]).unwrap();
                decoding_store.record_decoded_from(key, &path, FileStamp::of(&path).unwrap());
                (TileSlot::Ready(Arc::new(key as u8)), 1)
            })
        };
        let TileFetchResult::Ready(first) = load(1) else {
            panic!("first tile missing")
        };
        assert!(
            matches!(main.lookup(&1), TileLookup::Ready(ref tile) if Arc::ptr_eq(tile, &first)),
            "share validated tiles while the run is live, rather than only at shutdown"
        );
        assert!(matches!(load(2), TileFetchResult::Ready(_)));
        assert_eq!(worker.cached_bytes(), 1);
        assert!(matches!(worker.lookup(&1), TileLookup::Miss));
        assert!(matches!(load(1), TileFetchResult::Ready(ref tile) if Arc::ptr_eq(tile, &first)));
        assert_eq!(decodes.load(Ordering::Relaxed), 2);
        assert_eq!(main.cached_bytes(), 2);
        assert_eq!(
            memory.resident_bytes(),
            2,
            "shared cache entries count each physical allocation once"
        );
    }

    #[test]
    fn link_worker_rejects_late_donor_tiles_whose_files_changed_or_disappeared() {
        let root = tempfile::tempdir().unwrap();
        let main = Arc::new(TileStore::<i32, u8>::new("main", 64));
        let worker = Arc::new(main.fork_with_current_disk_tiles(1));
        for key in [1, 2] {
            let path = root.path().join(format!("{key}.tif"));
            std::fs::write(&path, b"old").unwrap();
            main.record_decoded_from(key, &path, FileStamp::of(&path).unwrap());
            main.insert_slot(key, TileSlot::Ready(Arc::new(10)), 1);
        }
        std::fs::write(root.path().join("1.tif"), b"replacement").unwrap();
        std::fs::remove_file(root.path().join("2.tif")).unwrap();
        let decodes = Arc::new(AtomicUsize::new(0));
        for key in [1, 2] {
            let calls = decodes.clone();
            assert!(matches!(load_or_fetch(&worker, key, true, move || {
                calls.fetch_add(1, Ordering::Relaxed);
                (TileSlot::Ready(Arc::new(99)), 1)
            }), TileFetchResult::Ready(tile) if *tile == 99));
        }
        assert_eq!(decodes.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn link_workers_reuse_and_return_tiles_decoded_from_unchanged_files() {
        let root = tempfile::tempdir().unwrap();
        let decode = |store: &TileStore<i32, u8>, key: i32, contents: &[u8]| {
            let path = root.path().join(format!("{key}.tif"));
            std::fs::write(&path, contents).unwrap();
            let stamp = FileStamp::of(&path).unwrap();
            store.record_decoded_from(key, &path, stamp);
            store.insert_slot(key, TileSlot::Ready(Arc::new(contents[0])), 1);
        };
        let main = Arc::new(TileStore::<i32, u8>::new("test", 1024));
        decode(&main, 1, b"a");
        decode(&main, 2, b"b");
        // A downloaded tile with no recorded file is never shared.
        main.insert_slot(3, TileSlot::Ready(Arc::new(b'c')), 1);
        // A file replaced after decoding no longer matches its tile.
        std::fs::write(root.path().join("2.tif"), b"replaced").unwrap();

        let worker = main.fork_with_current_disk_tiles(1024);
        assert!(matches!(worker.lookup(&1), TileLookup::Ready(tile) if *tile == b'a'));
        assert!(matches!(worker.lookup(&2), TileLookup::Miss));
        assert!(matches!(worker.lookup(&3), TileLookup::Miss));

        decode(&worker, 4, b"d");
        main.adopt_current_disk_tiles(&worker);
        assert!(matches!(main.lookup(&4), TileLookup::Ready(tile) if *tile == b'd'));
        // The main store keeps what it holds; only absent tiles are adopted.
        assert!(matches!(main.lookup(&2), TileLookup::Ready(tile) if *tile == b'b'));
    }

    #[test]
    fn canceling_a_waiter_does_not_cancel_the_shared_tile() {
        let store = Arc::new(TileStore::<i32, ()>::new("test", 1024));
        let owner = store.try_begin_fetch(1).unwrap();
        let waiting_store = store.clone();
        let active = Arc::new(AtomicU64::new(0));
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            crate::engine::download_tracker::with_task_cancellation(active, || {
                let result = load_or_fetch(&waiting_store, 1, true, || {
                    panic!("a waiter must not take over the shared fetch")
                });
                tx.send(matches!(result, TileFetchResult::Failed)).unwrap();
            });
        });
        let canceled = rx.recv_timeout(Duration::from_secs(1));
        // Release the owner even on failure, to prevent a parked test thread.
        owner.complete(TileSlot::Ready(Arc::new(())), 1);
        waiter.join().unwrap();
        assert_eq!(canceled.ok(), Some(true));
        assert!(matches!(store.lookup(&1), TileLookup::Ready(_)));
    }

    /// The export response names the URL the app fetches next, so it is a
    /// redirect in everything but name and has to be held to a redirect's rules.
    #[test]
    fn an_export_href_cannot_move_the_download_to_another_host() {
        let request = "https://elevation.nationalmap.gov/arcgis/rest/exportImage?f=json";

        assert!(href_is_same_origin(
            request,
            "https://elevation.nationalmap.gov/arcgis/rest/directories/out/tile.tif"
        ));

        for hostile in [
            "https://evil.test/tile.tif",
            "http://elevation.nationalmap.gov/tile.tif",
            "https://elevation.nationalmap.gov.evil.test/tile.tif",
            "https://127.0.0.1/tile.tif",
            "https://[::1]:8080/tile.tif",
            "file:///etc/passwd",
            "not a url",
        ] {
            assert!(
                !href_is_same_origin(request, hostile),
                "{hostile} must be refused"
            );
        }
    }

    /// A stand-in for a decoded tile; only its declared byte size matters.
    fn tile(store: &Arc<TileStore<i32, ()>>, key: i32, bytes: usize) {
        let guard = store
            .try_begin_fetch(key)
            .expect("key should be unclaimed in a single-threaded test");
        guard.complete(TileSlot::Ready(Arc::new(())), bytes);
    }

    fn is_resident(store: &TileStore<i32, ()>, key: i32) -> bool {
        matches!(store.lookup(&key), TileLookup::Ready(_))
    }

    #[test]
    fn missing_files_are_checked_once_until_the_tile_arrives() {
        let store: Arc<TileStore<i32, ()>> = Arc::new(TileStore::new("test", usize::MAX));
        let checks = std::cell::Cell::new(0);
        let missing = || {
            checks.set(checks.get() + 1);
            false
        };

        for _ in 0..1000 {
            assert!(!store.file_on_disk(&7, missing));
        }
        assert_eq!(
            checks.get(),
            1,
            "per-pixel lookups must not re-check the disk"
        );
        assert!(!store.file_on_disk(&8, missing));
        assert_eq!(checks.get(), 2, "other tiles are checked independently");

        tile(&store, 7, 1);
        assert!(
            store.file_on_disk(&7, || true),
            "a tile that arrived must be checked again"
        );

        assert!(!store.file_on_disk(&9, missing));
        store.clear(&9);
        assert!(
            store.file_on_disk(&9, || true),
            "clearing a tile forgets the answer"
        );

        // Present files are never remembered.
        assert!(store.file_on_disk(&10, || true));
        assert!(!store.file_on_disk(&10, || false));
    }

    #[test]
    fn active_tiles_are_kept_resident_instead_of_thrashing() {
        // The real shape of the bug: a 1 GB budget against four ~467 MB 1°
        // bulk tiles that the caller is sampling across. Evicting to fit would
        // force an immediate re-decode of a tile still in use.
        const TILE_BYTES: usize = 467 * 1024 * 1024;
        let store: Arc<TileStore<i32, ()>> = Arc::new(TileStore::new("test", 1024 * 1024 * 1024));

        for key in 0..4 {
            tile(&store, key, TILE_BYTES);
        }

        for key in 0..4 {
            assert!(
                is_resident(&store, key),
                "tile {key} was evicted while still in the active working set, \
                 which forces an endless re-decode loop"
            );
        }
        assert!(
            store.total_bytes.load(Ordering::Relaxed) > store.budget_bytes.load(Ordering::Relaxed),
            "the test did not actually push the store over budget"
        );
    }

    #[test]
    fn tiles_past_the_grace_period_are_still_evicted() {
        const TILE_BYTES: usize = 467 * 1024 * 1024;
        let store: Arc<TileStore<i32, ()>> = Arc::new(TileStore::new("test", 1024 * 1024 * 1024));

        // Grace of zero: every existing tile is immediately evictable, so the
        // budget is enforced exactly as before this fix.
        store.set_eviction_grace_secs(0);
        for key in 0..4 {
            tile(&store, key, TILE_BYTES);
        }

        assert!(
            store.total_bytes.load(Ordering::Relaxed) <= store.budget_bytes.load(Ordering::Relaxed),
            "an idle working set must still be trimmed to the cache budget"
        );
        assert!(
            is_resident(&store, 3),
            "the most recently inserted tile must survive eviction"
        );
    }

    #[test]
    fn background_trim_drops_payloads_after_releasing_the_store_lock() {
        struct Payload {
            store: std::sync::Weak<TileStore<i32, Payload>>,
            unlocked: Arc<AtomicBool>,
        }
        impl Drop for Payload {
            fn drop(&mut self) {
                if let Some(store) = self.store.upgrade() {
                    self.unlocked
                        .store(store.slots.try_read().is_ok(), Ordering::Relaxed);
                }
            }
        }
        let store = Arc::new(TileStore::new("retirement-test", 8));
        let unlocked = Arc::new(AtomicBool::new(false));
        store.insert_slot(
            1,
            TileSlot::Ready(Arc::new(Payload {
                store: Arc::downgrade(&store),
                unlocked: unlocked.clone(),
            })),
            8,
        );
        store.set_eviction_grace_secs(0);
        store.set_budget_bytes(0);
        store.trim_idle();
        assert_eq!(store.cached_bytes(), 0);
        assert!(
            unlocked.load(Ordering::Relaxed),
            "freeing large tiles must not block readers behind the store lock"
        );
    }

    #[test]
    fn automatic_stores_reclaim_idle_tiles_from_one_combined_allowance() {
        let memory = crate::engine::decoded_memory::test_budget(100);
        let mut main = TileStore::new("auto-test", 1);
        main.memory = memory.clone();
        main.set_automatic_cache(true);
        main.insert_slot(1, TileSlot::Ready(Arc::new(1u8)), 60);
        let worker = main.fork_empty(1);
        worker.insert_slot(2, TileSlot::Ready(Arc::new(2u8)), 60);
        // Active tiles survive, even though neither the per-store manual
        // budget nor the combined automatic allowance can hold both.
        assert_eq!(main.cached_bytes() + worker.cached_bytes(), 120);
        main.set_eviction_grace_secs(0);
        main.trim_idle();
        assert_eq!(main.cached_bytes(), 0);
        assert_eq!(worker.cached_bytes(), 60);
        assert_eq!(memory.resident_bytes(), 60);
    }

    #[test]
    fn background_snapshot_cannot_evict_a_tile_refreshed_by_a_reader() {
        let store = Arc::new(TileStore::new("access-race", 64));
        tile(&store, 1, 64);
        store.set_eviction_grace_secs(0);
        let candidates = store.eviction_candidates(&store.slots.read().unwrap(), None);
        assert!(is_resident(&store, 1));
        let retired =
            store.trim_candidates(&mut store.slots.write().unwrap(), 0, candidates, false);
        assert!(retired.is_empty());
        assert_eq!(store.cached_bytes(), 64);
    }

    #[test]
    fn lazy_tiled_raster_growth_trims_older_blocks_within_grace_and_evicts_past_grace() {
        let dir = tempfile::tempdir().unwrap();
        let pixels: Vec<f32> = (0..256 * 256).map(|i| 100.0 + i as f32).collect();
        let bytes = super::super::geotiff::tests::encode_predictor3_tiled_lzw_f32(
            256, 256, 32, 32, &pixels,
        );
        let bounds = super::super::RasterBounds {
            west: 0.0,
            east: 1.0,
            south: 0.0,
            north: 1.0,
        };
        let load_tile = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, &bytes).unwrap();
            Arc::new(super::super::geotiff::load_geotiff_tile(&path, bounds, "lazy-test").unwrap())
        };
        let budget = 320 * 1024;
        let store: Arc<TileStore<i32, super::super::TerrainTile>> =
            Arc::new(TileStore::new("lazy-test", budget));

        let tile1 = load_tile("1.tif");
        let super::super::TerrainStorage::Tiled(raster1) = &tile1.storage else {
            panic!("expected tiled storage")
        };
        store.insert_slot(1, TileSlot::Ready(tile1.clone()), tile1.mem_bytes());
        assert_eq!(raster1.materialize_pixels().unwrap(), pixels);
        assert_eq!(raster1.cached_block_count(), 64);
        assert!(store.cached_bytes() <= budget);

        // Tile 2 inserts at ~4 KiB (1 initial block), still well under the 320 KiB budget,
        // and then expands to ~265 KiB while Tile 1 is still inside EVICTION_GRACE_SECS.
        let tile2 = load_tile("2.tif");
        let super::super::TerrainStorage::Tiled(raster2) = &tile2.storage else {
            panic!("expected tiled storage")
        };
        store.insert_slot(2, TileSlot::Ready(tile2.clone()), tile2.mem_bytes());
        assert_eq!(raster2.materialize_pixels().unwrap(), pixels);

        assert!(
            store.cached_bytes() <= budget,
            "store cached_bytes ({}) exceeded manual budget ({budget})",
            store.cached_bytes()
        );
        assert!(
            !store.over_budget_logged.load(Ordering::Relaxed),
            "unpinned block trimming should prevent over-budget warnings"
        );
        assert_eq!(raster2.cached_block_count(), 64);
        assert!(raster1.cached_block_count() < 64);

        // Once Tile 1's grace period is released, expanding Tile 3 evicts Tile 1 whole.
        store.release_grace(&1);
        let tile3 = load_tile("3.tif");
        let super::super::TerrainStorage::Tiled(raster3) = &tile3.storage else {
            panic!("expected tiled storage")
        };
        store.insert_slot(3, TileSlot::Ready(tile3.clone()), tile3.mem_bytes());
        assert_eq!(raster3.materialize_pixels().unwrap(), pixels);
        assert!(matches!(store.lookup(&1), TileLookup::Miss));
        assert!(store.cached_bytes() <= budget);
        assert!(!store.over_budget_logged.load(Ordering::Relaxed));
    }

    #[test]
    fn fork_with_current_disk_tiles_preserves_grace_expiration_and_lru_order() {
        let root = tempfile::tempdir().unwrap();
        let main = Arc::new(TileStore::<i32, u8>::new("main", 2));
        for key in [1, 2] {
            let path = root.path().join(format!("{key}.tif"));
            std::fs::write(&path, [key as u8]).unwrap();
            main.record_decoded_from(key, &path, FileStamp::of(&path).unwrap());
            main.insert_slot(key, TileSlot::Ready(Arc::new(key as u8)), 1);
        }
        // Mark tile 1 as past its grace period while tile 2 remains active.
        main.release_grace(&1);

        let worker = Arc::new(main.fork_with_current_disk_tiles(2));
        worker.insert_slot(3, TileSlot::Ready(Arc::new(3)), 1);
        assert_eq!(worker.cached_bytes(), 2);
        assert!(
            !worker.over_budget_logged.load(Ordering::Relaxed),
            "forked store must preserve expired grace stamps so idle tiles can be evicted"
        );
        assert!(matches!(worker.lookup(&1), TileLookup::Miss));
        assert!(matches!(worker.lookup(&2), TileLookup::Ready(_)));
        assert!(matches!(worker.lookup(&3), TileLookup::Ready(_)));

        // When both adopted tiles are past grace, LRU order (not HashMap iteration order)
        // decides which tile is evicted first on insert or adopt_current_disk_tiles.
        let ordered = Arc::new(TileStore::<i32, u8>::new("ordered", 2));
        for key in [1, 2] {
            let path = root.path().join(format!("ordered-{key}.tif"));
            std::fs::write(&path, [key as u8]).unwrap();
            ordered.record_decoded_from(key, &path, FileStamp::of(&path).unwrap());
            ordered.insert_slot(key, TileSlot::Ready(Arc::new(key as u8)), 1);
            ordered.release_grace(&key);
        }
        // Touch tile 1 so tile 2 becomes least recently used, then clear tile 1's grace again.
        assert!(matches!(ordered.lookup(&1), TileLookup::Ready(_)));
        ordered.release_grace(&1);

        let lru_fork = Arc::new(ordered.fork_with_current_disk_tiles(2));
        lru_fork.insert_slot(3, TileSlot::Ready(Arc::new(3)), 1);
        assert!(matches!(lru_fork.lookup(&2), TileLookup::Miss));
        assert!(matches!(lru_fork.lookup(&1), TileLookup::Ready(_)));
        assert!(matches!(lru_fork.lookup(&3), TileLookup::Ready(_)));

        // adopt_current_disk_tiles (replace = false) also preserves expired grace stamps.
        let target = Arc::new(TileStore::<i32, u8>::new("target", 2));
        let path4 = root.path().join("4.tif");
        std::fs::write(&path4, [4]).unwrap();
        let source = Arc::new(TileStore::<i32, u8>::new("source", 2));
        source.record_decoded_from(4, &path4, FileStamp::of(&path4).unwrap());
        source.insert_slot(4, TileSlot::Ready(Arc::new(4)), 1);
        source.release_grace(&4);
        target.adopt_current_disk_tiles(&source);
        target.insert_slot(5, TileSlot::Ready(Arc::new(5)), 1);
        target.insert_slot(6, TileSlot::Ready(Arc::new(6)), 1);
        assert!(matches!(target.lookup(&4), TileLookup::Miss));
        assert!(!target.over_budget_logged.load(Ordering::Relaxed));
    }

    #[test]
    fn trim_idle_trims_unpinned_blocks_across_in_grace_tiled_rasters() {
        let dir = tempfile::tempdir().unwrap();
        let pixels: Vec<f32> = (0..256 * 256).map(|i| 100.0 + i as f32).collect();
        let bytes = super::super::geotiff::tests::encode_predictor3_tiled_lzw_f32(
            256, 256, 32, 32, &pixels,
        );
        let bounds = super::super::RasterBounds {
            west: 0.0,
            east: 1.0,
            south: 0.0,
            north: 1.0,
        };
        let load_tile = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, &bytes).unwrap();
            Arc::new(super::super::geotiff::load_geotiff_tile(&path, bounds, "idle-trim").unwrap())
        };
        let store: Arc<TileStore<i32, super::super::TerrainTile>> =
            Arc::new(TileStore::new("idle-trim", 1024 * 1024));
        let tile1 = load_tile("1.tif");
        let tile2 = load_tile("2.tif");
        let (
            super::super::TerrainStorage::Tiled(raster1),
            super::super::TerrainStorage::Tiled(raster2),
        ) = (&tile1.storage, &tile2.storage)
        else {
            panic!("expected tiled storage")
        };
        store.insert_slot(1, TileSlot::Ready(tile1.clone()), tile1.mem_bytes());
        store.insert_slot(2, TileSlot::Ready(tile2.clone()), tile2.mem_bytes());
        assert_eq!(raster1.materialize_pixels().unwrap(), pixels);
        assert_eq!(raster2.materialize_pixels().unwrap(), pixels);
        assert!(store.cached_bytes() > 320 * 1024);

        store.set_budget_bytes(320 * 1024);
        store.trim_idle();

        assert!(
            store.cached_bytes() <= 320 * 1024,
            "trim_idle left {} bytes over 320 KiB manual budget",
            store.cached_bytes()
        );
        assert!(!store.over_budget_logged.load(Ordering::Relaxed));
        assert!(matches!(store.lookup(&1), TileLookup::Ready(_)));
        assert!(matches!(store.lookup(&2), TileLookup::Ready(_)));
        assert_eq!(raster2.cached_block_count(), 64);
        assert!(raster1.cached_block_count() < 64);
    }

    #[test]
    fn manual_retention_allowance_self_trims_when_shared_across_stores() {
        let dir = tempfile::tempdir().unwrap();
        let pixels: Vec<f32> = (0..256 * 256).map(|i| 100.0 + i as f32).collect();
        let bytes = super::super::geotiff::tests::encode_predictor3_tiled_lzw_f32(
            256, 256, 32, 32, &pixels,
        );
        let bounds = super::super::RasterBounds {
            west: 0.0,
            east: 1.0,
            south: 0.0,
            north: 1.0,
        };
        let path = dir.path().join("shared.tif");
        std::fs::write(&path, &bytes).unwrap();
        let tiled = Arc::new(
            super::super::geotiff::load_geotiff_tile(&path, bounds, "shared-limit").unwrap(),
        );
        let super::super::TerrainStorage::Tiled(raster) = &tiled.storage else {
            panic!("expected tiled storage")
        };
        let dense = Arc::new(super::super::TerrainTile {
            bounds,
            width: 1,
            height: 1,
            storage: super::super::TerrainStorage::Dense(vec![1.0; 50 * 1024]),
        });
        let dense_bytes = dense.mem_bytes();
        assert_eq!(dense_bytes, 200 * 1024);

        let budget = 320 * 1024;
        let main: Arc<TileStore<i32, super::super::TerrainTile>> =
            Arc::new(TileStore::new("main", budget));
        let worker: Arc<TileStore<i32, super::super::TerrainTile>> =
            Arc::new(TileStore::new("worker", budget));

        // Dense tile takes 200 KiB inside grace; shared TiledRaster has 120 KiB left in `main`
        // even though `worker` holds only that TiledRaster.
        main.insert_slot(1, TileSlot::Ready(dense), dense_bytes);
        main.insert_slot(2, TileSlot::Ready(tiled.clone()), tiled.mem_bytes());
        worker.insert_slot(2, TileSlot::Ready(tiled.clone()), tiled.mem_bytes());

        assert_eq!(raster.materialize_pixels().unwrap(), pixels);
        assert!(
            main.cached_bytes() <= budget,
            "shared TiledRaster self-trimming left {} bytes in main (> {budget})",
            main.cached_bytes()
        );
        assert!(raster.cached_block_count() < 64);
    }
}
