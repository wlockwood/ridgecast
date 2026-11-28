//! Disk budget and least-recently-used eviction for downloaded geodata.
//!
//! Map tiles, terrain, and land cover accumulate on disk without bound: a few
//! weeks of coverage work can leave tens of gigabytes behind. This module lets
//! the user cap categories independently and enforces those caps by deleting
//! the least recently used files from that same category first.
//!
//! Concurrency ownership: enforcement runs on one background thread owned by
//! this module. Callers only set flags and read the last published usage
//! snapshot, so nothing here walks the cache on the UI thread. The one
//! local inventory is persisted and reconciled on that same worker. Download
//! admission uses shared in-memory byte totals and reservations, never a scan.
//!
//! Safety rules for eviction, in order of importance:
//! - Partially downloaded files (`.tmp`, written by `terrain::fetcher`) are
//!   never candidates and are not counted as cache usage.
//! - A file used or written within `IN_USE_GRACE_SECS` is treated as part of
//!   the active working set and is kept even when that leaves us over budget,
//!   mirroring the in-memory tile cache's grace period.
//! - A delete that fails is logged and skipped, never retried in a loop.
//!   Windows refuses to unlink a file another thread still has open, which is
//!   exactly the case we must not force.

use lru::LruCache;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod index;
pub use index::StorageReservation;

static MUTATION_LOCKS: LazyLock<[Mutex<()>; 64]> =
    LazyLock::new(|| std::array::from_fn(|_| Mutex::new(())));

/// Serialize final publication/removal together with inventory updates. Never
/// hold this across network, capacity admission or decoding.
pub(crate) fn mutation_guard(path: &Path) -> std::sync::MutexGuard<'static, ()> {
    mutation_lock(path)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn mutation_lock(path: &Path) -> &'static Mutex<()> {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hash);
    &MUTATION_LOCKS[hash.finish() as usize % MUTATION_LOCKS.len()]
}

const BYTES_PER_MB: u64 = 1024 * 1024;

/// Smallest cap a user (or an edited config file) may impose. Below this even
/// a single terrain tile would be evicted the moment it landed, turning the
/// cache into a download loop.
pub const MIN_LIMIT_MB: u64 = 64;
/// Upper bound, purely to keep a mistyped value from becoming meaningless.
pub const MAX_LIMIT_MB: u64 = 4 * 1024 * 1024;

/// A file used or written this recently counts as in use and is never evicted,
/// even when keeping it leaves the cache over budget. Matches the intent of
/// `terrain::fetcher::EVICTION_GRACE_SECS` one level down.
const IN_USE_GRACE_SECS: u64 = 60;

/// How long the maintenance thread idles before re-checking the budgets. Only
/// matters for a long-running session that keeps downloading; downloads
/// themselves also trigger sweeps (see `note_bytes_written`).
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(300);

/// Downloaded bytes that may accumulate before the next enforcement sweep.
/// Sweeping per tile would walk the cache thousands of times an hour.
const SWEEP_AFTER_BYTES_WRITTEN: u64 = 256 * BYTES_PER_MB;

/// How many recently used cache files are remembered in RAM. Windows disables
/// last-access updates by default, so the filesystem alone cannot tell a tile
/// read every session from one untouched since it was downloaded.
const RECENT_USE_CAPACITY: usize = 8192;

/// Category of cached geodata. Each maps onto the directories one subsystem
/// downloads into, and each can carry its own cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum CacheCategory {
    MapTiles,
    Terrain,
    LandCover,
    Population,
    /// Resolved LiDAR catalogs and derived DSM/DTM surface tiles.
    LidarSurfaces,
    /// Raw LiDAR point-cloud tiles exactly as the provider served them.
    ///
    /// Tracked apart from the surfaces built out of them because the two behave
    /// nothing alike. Point clouds are the largest thing downloaded, are shared
    /// by every surface that overlaps them, and are the expensive item to
    /// re-fetch; surfaces are small, cheap to rebuild from cached clouds, and
    /// numerous. Capping them together would let a burst of surfaces evict the
    /// clouds that make the next surface cheap.
    PointClouds,
    /// Completed per-node propagation grids.
    Coverage,
    /// Completed network link solves, independent of coverage grids.
    Links,
}

impl CacheCategory {
    pub const ALL: [Self; 8] = [
        Self::MapTiles,
        Self::Terrain,
        Self::LandCover,
        Self::Population,
        Self::LidarSurfaces,
        Self::PointClouds,
        Self::Coverage,
        Self::Links,
    ];

    /// Length of every per-category array below. Derived from `ALL` so adding a
    /// category widens them all instead of panicking on the new index.
    pub const COUNT: usize = Self::ALL.len();

    pub fn label(self) -> &'static str {
        match self {
            Self::MapTiles => "Map tiles",
            Self::Terrain => "Terrain",
            Self::LandCover => "Land cover",
            Self::Population => "Population",
            Self::LidarSurfaces => "LiDAR surfaces",
            Self::PointClouds => "Point clouds",
            Self::Coverage => "Coverage",
            Self::Links => "Links",
        }
    }

    /// One line explaining what the category holds and what deleting it costs.
    pub fn description(self) -> &'static str {
        match self {
            Self::Links => {
                "Completed network link results. Recalculates when settings or source data change; clearing keeps saved networks intact."
            }
            Self::Coverage => {
                "Completed radio coverage grids. Recalculates when inputs change or cached results are removed."
            }
            Self::MapTiles => {
                "Base map imagery and regional water polygons. Re-downloads as you pan."
            }
            Self::Terrain => "Bare-earth elevation tiles used by every calculation.",
            Self::LandCover => {
                "NLCD land-cover tiles and registered WorldCover copies used for clutter classification."
            }
            Self::Population => "WorldPop rasters behind the coverage population readout.",
            Self::LidarSurfaces => {
                "Cropped DSM/DTM surfaces and resolved acquisition lists. Cheap to rebuild while the point clouds they came from are still cached."
            }
            Self::PointClouds => {
                "Raw LiDAR tiles as downloaded. The largest and slowest item to re-fetch, and shared by every surface covering the same ground."
            }
        }
    }

    /// Slot in the per-category arrays (`CacheUsage`, `CacheDirectories`, `Pending::clear`).
    /// Must stay in step with the order of `ALL`.
    fn index(self) -> usize {
        match self {
            Self::MapTiles => 0,
            Self::Terrain => 1,
            Self::LandCover => 2,
            Self::Population => 3,
            Self::LidarSurfaces => 4,
            Self::PointClouds => 5,
            Self::Coverage => 6,
            Self::Links => 7,
        }
    }
}

/// User-selected disk caps, in megabytes. `None` means "no cap".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CacheBudgets {
    /// Legacy overall cap retained only to read existing configuration files.
    ///
    /// Eviction is category-local: a global cap would let one cache evict
    /// unrelated data from another category.
    #[serde(default)]
    pub total_limit_mb: Option<u64>,
    pub map_tiles_limit_mb: Option<u64>,
    pub terrain_limit_mb: Option<u64>,
    pub land_cover_limit_mb: Option<u64>,
    pub population_limit_mb: Option<u64>,
    pub lidar_surfaces_limit_mb: Option<u64>,
    /// Absent from configurations written before point clouds were cached, and
    /// defaults to no cap so an upgrade does not silently start evicting them.
    pub point_clouds_limit_mb: Option<u64>,
    pub coverage_limit_mb: Option<u64>,
    pub links_limit_mb: Option<u64>,
}

impl CacheBudgets {
    pub fn category_limit_mb(&self, category: CacheCategory) -> Option<u64> {
        match category {
            CacheCategory::MapTiles => self.map_tiles_limit_mb,
            CacheCategory::Terrain => self.terrain_limit_mb,
            CacheCategory::LandCover => self.land_cover_limit_mb,
            CacheCategory::Population => self.population_limit_mb,
            CacheCategory::LidarSurfaces => self.lidar_surfaces_limit_mb,
            CacheCategory::PointClouds => self.point_clouds_limit_mb,
            CacheCategory::Coverage => self.coverage_limit_mb,
            CacheCategory::Links => self.links_limit_mb,
        }
    }

    pub fn set_category_limit_mb(&mut self, category: CacheCategory, limit_mb: Option<u64>) {
        let field = match category {
            CacheCategory::MapTiles => &mut self.map_tiles_limit_mb,
            CacheCategory::Terrain => &mut self.terrain_limit_mb,
            CacheCategory::LandCover => &mut self.land_cover_limit_mb,
            CacheCategory::Population => &mut self.population_limit_mb,
            CacheCategory::LidarSurfaces => &mut self.lidar_surfaces_limit_mb,
            CacheCategory::PointClouds => &mut self.point_clouds_limit_mb,
            CacheCategory::Coverage => &mut self.coverage_limit_mb,
            CacheCategory::Links => &mut self.links_limit_mb,
        };
        *field = limit_mb;
    }

    /// Whether any category cap is set. Gates every eviction trigger, so with no caps the
    /// maintenance thread never walks the cache. The legacy total cap is never enforced, so it
    /// does not count.
    pub fn any_limit(&self) -> bool {
        CacheCategory::ALL
            .iter()
            .any(|category| self.category_limit_mb(*category).is_some())
    }

    /// Clamps each cap to `MIN_LIMIT_MB..=MAX_LIMIT_MB`, drops the legacy total cap, and strips
    /// any population cap (population is never evicted; see docs/data-and-caching.md,
    /// "Cache categories and budgets"). Applied on every load and edit.
    pub fn normalized(mut self) -> Self {
        let clamp = |limit: Option<u64>| limit.map(|mb| mb.clamp(MIN_LIMIT_MB, MAX_LIMIT_MB));
        self.total_limit_mb = None;
        for category in CacheCategory::ALL {
            let limit = (category != CacheCategory::Population)
                .then(|| clamp(self.category_limit_mb(category)))
                .flatten();
            self.set_category_limit_mb(category, limit);
        }
        self
    }

    /// The caps applied when the user has never configured any.
    ///
    /// `Default` is every field `None`, which reads as "no cap" and leaves the
    /// eviction worker permanently asleep -- `any_limit` gates all three of its
    /// triggers. That is the correct meaning for a *field* missing from a
    /// configuration the user wrote, since an upgrade must not start deleting
    /// data behind their back. It is the wrong meaning for the absence of any
    /// configuration at all: nothing was chosen, so nothing was ever enforced,
    /// and a cache that only grows is not a defensible default. One real
    /// install reached 164 GB that way.
    ///
    /// Only used when no configuration file exists. Once one does, it is
    /// honoured exactly as written, absent fields included.
    pub fn suggested() -> Self {
        let mut budgets = Self::default();
        for category in CacheCategory::ALL {
            budgets.set_category_limit_mb(category, Some(suggested_limit_mb(category)));
        }
        budgets.normalized()
    }
}

/// Starting value when the user first enables a cap, chosen to be comfortably
/// larger than a typical working area for that category.
pub fn suggested_limit_mb(category: CacheCategory) -> u64 {
    match category {
        CacheCategory::Coverage => 1024,
        CacheCategory::Links => 256,
        CacheCategory::MapTiles => 2 * 1024,
        // A single 1° 3DEP S3 tile is ~400 MB.
        CacheCategory::Terrain => 20 * 1024,
        CacheCategory::LandCover => 4 * 1024,
        // Never applied: population is never evicted, and `normalized` strips any population
        // cap. Kept so the match covers every category.
        CacheCategory::Population => 4 * 1024,
        // High-resolution paired DSM/DTM tiles are intentionally reusable.
        CacheCategory::LidarSurfaces => 16 * 1024,
        // A single suburban neighbourhood pulls a few hundred MB of raw tiles,
        // and they are the one thing worth keeping: every surface overlapping
        // them is built without touching the network again.
        CacheCategory::PointClouds => 16 * 1024,
    }
}

/// Where each category's files live, and which directory names identify them.
///
/// Category roots can coincide: a user-selected cache root puts map tiles and
/// terrain in the same folder (see `CacheLayout::resolve`). Naming the provider
/// directories each category writes keeps the sets disjoint, so usage is never
/// double counted and a terrain cap can never delete a map tile.
///
/// A name is matched against every directory on the way down, not against one
/// fixed position under the root. Layouts have moved: a custom root once held
/// `3dep/` directly beneath it and at another point held `terrain/3dep/`, and a
/// scan anchored to either one measured none of the other's bytes and could
/// evict none of them. On one real cache that left 26 GB of elevation tiles
/// outside every cap -- one directory deeper than the scan looked -- while the
/// settings window cheerfully reported the cache as small.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheDirectories {
    roots: [Vec<PathBuf>; CacheCategory::COUNT],
}

/// Per-provider subdirectory names, mirroring `map::tiles::MapManager::new`.
///
/// These hold a content-addressed HTTP cache written by Walkers, which we
/// cannot hook on read, so map tiles rank by write time rather than by use.
/// Removing a cached body is still safe: the reader treats an unreadable entry
/// as a miss and re-downloads the tile.
const MAP_TILE_SUBDIRECTORIES: [&str; 5] = [
    "map_tiles",
    "road",
    "topographic",
    "satellite",
    "water_vector",
];
/// Mirrors the terrain providers' `cache_dir.join(..)` calls. `terrain` itself
/// is listed because a custom root also accumulated loose `.hgt` tiles directly
/// inside it, beneath no provider directory at all.
const TERRAIN_SUBDIRECTORIES: [&str; 5] = ["terrain", "3dep", "3dep13", "glo30", "legacy_hgt"];
/// Derived LiDAR products, named individually so the raw point-cloud store next
/// to them stays a category of its own.
const LIDAR_SURFACE_SUBDIRECTORIES: [&str; 2] = ["catalog", "surfaces"];
/// Mirrors `engine::lidar::cache::Store::Tiles`.
const POINT_CLOUD_SUBDIRECTORIES: [&str; 1] = ["tiles"];

/// Directory names that mark a category, or an empty slice when the category
/// owns everything beneath its root.
fn subdirectories(category: CacheCategory) -> &'static [&'static str] {
    match category {
        CacheCategory::MapTiles => &MAP_TILE_SUBDIRECTORIES,
        CacheCategory::Terrain => &TERRAIN_SUBDIRECTORIES,
        // Land cover has no per-provider split: the whole directory is
        // downloaded NLCD tiles. Population is WorldPop country rasters.
        CacheCategory::LandCover
        | CacheCategory::Population
        | CacheCategory::Coverage
        | CacheCategory::Links => &[],
        // The LiDAR stores share one root but are budgeted apart, so each names
        // the subdirectories it owns; see `engine::lidar::cache`.
        CacheCategory::LidarSurfaces => &LIDAR_SURFACE_SUBDIRECTORIES,
        CacheCategory::PointClouds => &POINT_CLOUD_SUBDIRECTORIES,
    }
}

impl CacheDirectories {
    /// Builds the layout from the five configured roots. Surfaces and point clouds share the
    /// `lidar` root (split by subdirectory name). Coverage and links are not configurable: they
    /// live in `coverage` and `links` folders next to the `lidar` root.
    pub fn from_roots(
        map_tiles: &Path,
        terrain: &Path,
        land_cover: &Path,
        population: &Path,
        lidar: &Path,
    ) -> Self {
        Self {
            roots: [
                vec![map_tiles.to_path_buf()],
                vec![terrain.to_path_buf()],
                vec![land_cover.to_path_buf()],
                vec![population.to_path_buf()],
                vec![lidar.to_path_buf()],
                vec![lidar.to_path_buf()],
                vec![lidar.parent().unwrap_or(lidar).join("coverage")],
                vec![lidar.parent().unwrap_or(lidar).join("links")],
            ],
        }
    }

    pub fn of(&self, category: CacheCategory) -> &[PathBuf] {
        &self.roots[category.index()]
    }

    /// The outermost roots, each listed once: everything a sweep must walk,
    /// and nothing twice.
    ///
    /// Roots both coincide and nest under a custom cache directory -- map tiles
    /// and terrain take the root itself, while land cover and population sit in
    /// folders inside it. Walking each root separately visited those folders
    /// twice and counted every byte in them twice; population read as 7.5 GB
    /// when it held 3.7 GB. A file is classified from its path, so the
    /// enclosing walk already covers the ones it contains.
    fn distinct_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::new();
        for root in self.roots.iter().flatten() {
            if roots.iter().any(|kept| root.starts_with(kept)) {
                continue;
            }
            roots.retain(|kept| !kept.starts_with(root));
            roots.push(root.clone());
        }
        roots
    }

    /// The category `path` belongs to, or `None` when nothing claims it.
    ///
    /// `None` is not a bug to be papered over: a cache root can hold data this
    /// module has no business deleting -- the amateur license database, saved
    /// node sources -- so unclaimed bytes are measured and reported but never
    /// swept. Guessing would eventually delete something expensive that no
    /// download can bring back.
    fn category_of(&self, path: &Path) -> Option<CacheCategory> {
        // Named directories are considered before whole-root claims. A category
        // that owns everything under its root would otherwise swallow a more
        // specific one whenever the two roots coincide, which is exactly what a
        // custom cache directory arranges.
        for named in [true, false] {
            for category in CacheCategory::ALL {
                let names = subdirectories(category);
                if names.is_empty() == named {
                    continue;
                }
                for root in self.of(category) {
                    let Ok(relative) = path.strip_prefix(root) else {
                        continue;
                    };
                    if names.is_empty() {
                        return Some(category);
                    }
                    // The file's own name is not a directory, so it cannot
                    // claim the file for a category.
                    let directories = relative.components().count().saturating_sub(1);
                    if relative
                        .components()
                        .take(directories)
                        .filter_map(|component| component.as_os_str().to_str())
                        .any(|name| names.contains(&name))
                    {
                        return Some(category);
                    }
                }
            }
        }
        None
    }

    fn is_empty(&self) -> bool {
        self.roots.iter().all(|dirs| dirs.is_empty())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CategoryUsage {
    pub bytes: u64,
    pub files: usize,
}

/// The last measured on-disk usage. Published by the maintenance thread and
/// read by the settings window; never computed on the UI thread.
#[derive(Clone, Copy, Debug, Default)]
pub struct CacheUsage {
    categories: [CategoryUsage; CacheCategory::COUNT],
    /// Files inside a cache root that no category claims.
    ///
    /// Reported so the figure in the settings window matches what the folder
    /// actually weighs. Never evicted: see `CacheDirectories::category_of`.
    pub unclaimed: CategoryUsage,
    /// Unix seconds at which the measurement was taken.
    pub measured_at_secs: u64,
}

impl CacheUsage {
    pub fn of(&self, category: CacheCategory) -> CategoryUsage {
        self.categories[category.index()]
    }

    pub fn total_bytes(&self) -> u64 {
        self.categories.iter().map(|usage| usage.bytes).sum()
    }

    pub fn total_files(&self) -> usize {
        self.categories.iter().map(|usage| usage.files).sum()
    }
}

/// One unit of maintenance work. Every job starts with a full scan of the cache roots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    /// Persist pending inventory updates, without walking the filesystem.
    FlushIndex,
    /// Measure only.
    Scan,
    /// Measure, then delete down to the budgets.
    Evict,
    /// Delete everything in the selected categories.
    Clear([bool; CacheCategory::COUNT]),
    /// Rewrite cached rasters compressed, deleting nothing.
    Compact,
}

/// Requests waiting for the maintenance thread. Repeated requests coalesce:
/// one sweep answers all of them.
#[derive(Clone, Copy, Debug, Default)]
struct Pending {
    flush_index: bool,
    scan: bool,
    evict: bool,
    compact: bool,
    clear: [bool; CacheCategory::COUNT],
}

impl Pending {
    /// Takes the next job in priority order (clear, evict, compact, scan), consuming the flags
    /// it satisfies. Every job re-measures usage, so a higher-priority job also covers a pending scan.
    fn take_job(&mut self) -> Option<Job> {
        if self.clear.iter().any(|selected| *selected) {
            return Some(Job::Clear(std::mem::take(&mut self.clear)));
        }
        if std::mem::take(&mut self.evict) {
            return Some(Job::Evict);
        }
        // After eviction, so a run that is over budget sheds files before
        // spending CPU compressing ones it is about to delete.
        if std::mem::take(&mut self.compact) {
            return Some(Job::Compact);
        }
        if std::mem::take(&mut self.scan) {
            return Some(Job::Scan);
        }
        if std::mem::take(&mut self.flush_index) {
            return Some(Job::FlushIndex);
        }
        None
    }
}

#[derive(Default)]
struct State {
    index: std::sync::Arc<index::FileIndex>,
    index_loaded: bool,
    retired_indices: Vec<std::sync::Arc<index::FileIndex>>,
    directories: CacheDirectories,
    budgets: CacheBudgets,
    usage: Option<CacheUsage>,
    pending: Pending,
    running: bool,
    worker_started: bool,
    last_report: Option<String>,
}

struct Service {
    state: Mutex<State>,
    wake: Condvar,
}

static SERVICE: LazyLock<Service> = LazyLock::new(|| Service {
    state: Mutex::new(State::default()),
    wake: Condvar::new(),
});

/// Cache files used this session, path to unix seconds.
static RECENT_USE: LazyLock<Mutex<LruCache<PathBuf, u64>>> = LazyLock::new(|| {
    Mutex::new(LruCache::new(
        NonZeroUsize::new(RECENT_USE_CAPACITY).expect("recent-use capacity is non-zero"),
    ))
});

static BYTES_SINCE_SWEEP: AtomicU64 = AtomicU64::new(0);

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Points the service at the active cache layout and budgets.
///
/// Called when the cache directories are prepared: once at startup, and again
/// whenever the user applies a different cache root.
pub fn configure(directories: CacheDirectories, budgets: CacheBudgets) {
    let budgets = budgets.normalized();
    let mut state = SERVICE.state.lock().unwrap();
    if state.directories != directories {
        let replacement = std::sync::Arc::new(index::FileIndex::new(directories.clone()));
        let retired = std::mem::replace(&mut state.index, replacement);
        state.retired_indices.push(retired);
        state.index_loaded = false;
        state.directories = directories;
        state.usage = None;
        state.last_report = None;
    }
    state.budgets = budgets;
    // Load/reconcile even with unlimited budgets so a later cap has an inventory.
    state.pending.scan = true;
    ensure_worker(&mut state);
    if budgets.any_limit() {
        state.pending.evict = true;
        ensure_worker(&mut state);
        SERVICE.wake.notify_all();
    }
    SERVICE.wake.notify_all();
}

fn local_index() -> std::sync::Arc<index::FileIndex> {
    SERVICE.state.lock().unwrap().index.clone()
}

/// Publish an exact final file size after atomic rename. This only updates memory;
/// persistence and any reconciliation happen on the maintenance thread.
pub fn note_file_written(path: &Path, bytes: u64) {
    RECENT_USE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(path.to_path_buf(), now_secs());
    local_index().record(path, bytes);
    submit(|pending| pending.flush_index = true);
    note_bytes_written(bytes.min(usize::MAX as u64) as usize);
}

/// Forget a file only after successful removal (or a confirmed missing read).
pub fn note_file_removed(path: &Path) {
    local_index().remove(path);
    submit(|pending| pending.flush_index = true);
}

/// Storage wait outcomes are separate from network failures and must not be retried
/// against another provider.
#[derive(Debug)]
pub enum StorageAdmissionError {
    Canceled,
    Capacity(InsufficientCapacity),
}

struct StorageHeadroom {
    inventory: std::sync::Arc<index::FileIndex>,
    category: CacheCategory,
    bytes: u64,
}

impl Drop for StorageHeadroom {
    fn drop(&mut self) {
        let mut ledger = self
            .inventory
            .ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let headroom = &mut ledger.headroom[self.category.index()];
        *headroom = headroom.saturating_sub(self.bytes);
    }
}

/// Reserve shared capacity until a write completes or is abandoned. The common path
/// performs hash lookups and arithmetic only. First-use inventory and capacity eviction
/// waits are cancelable; all filesystem work is owned by the maintenance worker.
pub fn reserve_storage(
    category: CacheCategory,
    path: &Path,
    bytes: u64,
    active: impl Fn() -> bool,
) -> Result<StorageReservation, StorageAdmissionError> {
    if !active() {
        return Err(StorageAdmissionError::Canceled);
    }
    let inventory = local_index();
    // Protect any existing bytes credited to replacement admission. Acquire
    // outside the ledger lock to preserve mutation -> ledger lock ordering.
    let lease = CacheLease::acquire_while(path.to_path_buf(), &active)
        .ok_or(StorageAdmissionError::Canceled)?;
    let mut eviction_sweep = None;
    let mut _headroom = None;
    loop {
        if !active() {
            return Err(StorageAdmissionError::Canceled);
        }
        let (current, budgets) = {
            let state = SERVICE.state.lock().unwrap();
            (state.index.clone(), state.budgets)
        };
        if !std::sync::Arc::ptr_eq(&inventory, &current) {
            return Err(StorageAdmissionError::Canceled);
        }
        let limit = budgets
            .category_limit_mb(category)
            .map(|mb| mb.saturating_mul(BYTES_PER_MB));
        let mut ledger = inventory.ledger.lock().unwrap_or_else(|e| e.into_inner());
        if ledger.ready || !budgets.any_limit() {
            let extra = ledger.additional(path, bytes);
            let total_fits = budgets.total_limit_mb.is_none_or(|mb| {
                ledger.total_claimed().saturating_add(extra) <= mb.saturating_mul(BYTES_PER_MB)
            });
            if total_fits
                && let Some(ticket) = ledger.reserve(path.to_path_buf(), category, bytes, limit)
            {
                return Ok(StorageReservation {
                    index: inventory.clone(),
                    ticket,
                    _lease: lease,
                });
            }
            if eviction_sweep.is_some_and(|request| ledger.eviction_completed >= request)
                || limit.is_some_and(|limit| bytes > limit)
            {
                return Err(StorageAdmissionError::Capacity(InsufficientCapacity {
                    category,
                    requested_bytes: bytes,
                    limit_bytes: limit.unwrap_or_else(|| {
                        budgets
                            .total_limit_mb
                            .unwrap_or(0)
                            .saturating_mul(BYTES_PER_MB)
                    }),
                    leased_bytes: ledger.claimed(category),
                }));
            }
            if eviction_sweep.is_none() {
                ledger.eviction_requested = ledger.eviction_requested.saturating_add(1);
                eviction_sweep = Some(ledger.eviction_requested);
                ledger.headroom[category.index()] =
                    ledger.headroom[category.index()].saturating_add(extra);
                _headroom = Some(StorageHeadroom {
                    inventory: inventory.clone(),
                    category,
                    bytes: extra,
                });
                drop(ledger);
                request_eviction();
                continue;
            }
        }
        let _ = inventory
            .changed
            .wait_timeout(ledger, Duration::from_millis(25))
            .unwrap_or_else(|e| e.into_inner());
    }
}

pub fn budgets() -> CacheBudgets {
    SERVICE.state.lock().unwrap().budgets
}

/// Applies edited budgets without enforcing them; call `request_eviction` once
/// the user has settled on a value.
pub fn set_budgets(budgets: CacheBudgets) {
    SERVICE.state.lock().unwrap().budgets = budgets.normalized();
}

/// The last published measurement, or `None` before the first scan or after the cache root
/// changed. Reads a snapshot; never touches the disk.
pub fn usage() -> Option<CacheUsage> {
    SERVICE.state.lock().unwrap().usage
}

/// True while the maintenance thread is scanning or deleting.
pub fn is_busy() -> bool {
    SERVICE.state.lock().unwrap().running
}

/// Human-readable result of the last sweep, for the settings window.
pub fn last_report() -> Option<String> {
    SERVICE.state.lock().unwrap().last_report.clone()
}

/// Asks the maintenance thread to re-measure usage. Returns immediately.
pub fn request_scan() {
    submit(|pending| pending.scan = true);
}

/// Asks the maintenance thread to trim every capped category to its cap. Returns immediately;
/// results arrive through `usage` and `last_report`.
pub fn request_eviction() {
    submit(|pending| pending.evict = true);
}

/// Rewrites cached rasters compressed. Deletes nothing, and is safe to cancel
/// by quitting: each file is replaced atomically or not at all.
pub fn request_compaction() {
    submit(|pending| pending.compact = true);
}

/// Deletes every cached file in `category`, or in every category when `None`.
pub fn request_clear(category: Option<CacheCategory>) {
    submit(|pending| match category {
        Some(category) => pending.clear[category.index()] = true,
        None => pending.clear = [true; CacheCategory::COUNT],
    });
}

static CLEAR_REVISIONS: [AtomicU64; CacheCategory::COUNT] =
    [const { AtomicU64::new(0) }; CacheCategory::COUNT];

/// Memory-backed render services notice completed disk clears without UI I/O.
pub fn clear_revision(category: CacheCategory) -> u64 {
    CLEAR_REVISIONS[category.index()].load(Ordering::Acquire)
}

static OFFLINE_TILE_REVISIONS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn offline_tile_revision(category: CacheCategory) -> Option<&'static AtomicU64> {
    match category {
        CacheCategory::Terrain => Some(&OFFLINE_TILE_REVISIONS[0]),
        CacheCategory::LandCover => Some(&OFFLINE_TILE_REVISIONS[1]),
        _ => None,
    }
}

pub(crate) fn offline_tile_revisions() -> [u64; 2] {
    OFFLINE_TILE_REVISIONS
        .each_ref()
        .map(|revision| revision.load(Ordering::Acquire))
}

fn submit(request: impl FnOnce(&mut Pending)) {
    let mut state = SERVICE.state.lock().unwrap();
    request(&mut state.pending);
    ensure_worker(&mut state);
    SERVICE.wake.notify_all();
}

/// Accounts for freshly downloaded bytes and schedules a sweep once enough
/// have landed. Cheap enough for the download path: one atomic add per tile.
pub fn note_bytes_written(bytes: usize) {
    let written = BYTES_SINCE_SWEEP.fetch_add(bytes as u64, Ordering::Relaxed) + bytes as u64;
    if written < SWEEP_AFTER_BYTES_WRITTEN {
        return;
    }
    BYTES_SINCE_SWEEP.store(0, Ordering::Relaxed);
    let mut state = SERVICE.state.lock().unwrap();
    if !state.budgets.any_limit() {
        return;
    }
    state.pending.evict = true;
    ensure_worker(&mut state);
    SERVICE.wake.notify_all();
}

/// Records that a cached file was just read, so eviction ranks it as recently
/// used. Call this wherever a cached file is decoded from disk.
pub fn touch(path: &Path) {
    if is_temporary(path) {
        return;
    }
    let now = SystemTime::now();
    RECENT_USE.lock().unwrap().put(
        path.to_path_buf(),
        now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
    );
    // Best effort: stamp the file's access time too, so the ordering survives a
    // restart (opened for write because `set_times` needs a writable handle on Windows).
    // Ignoring the error is deliberate — read-only media and
    // filesystems that reject the update are not a reason to fail a tile read.
    let _ = std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_times(std::fs::FileTimes::new().set_accessed(now)));
}

fn forget_recent_use(path: &Path) {
    RECENT_USE.lock().unwrap().pop(path);
}

/// Directories held open by active work. Files under a pinned directory are
/// never eviction candidates, however old their timestamps are.
///
/// The 60-second use grace is not enough on its own: a scene built an hour ago
/// and handed to a `Detailed` solve is still in use, and deleting its meshes
/// mid-trace would fail the run rather than save space.
static PINNED_DIRECTORIES: LazyLock<Mutex<Vec<PathBuf>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Protects `directory` and everything under it until [`unpin`] is called.
/// Repeated pins of the same directory nest; the last `unpin` releases it.
#[allow(dead_code)]
pub fn pin(directory: &Path) {
    PINNED_DIRECTORIES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(directory.to_path_buf());
}

#[allow(dead_code)]
pub fn unpin(directory: &Path) {
    let mut pinned = PINNED_DIRECTORIES
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(index) = pinned.iter().rposition(|entry| entry == directory) {
        pinned.remove(index);
    }
}

fn pinned_snapshot() -> Vec<PathBuf> {
    PINNED_DIRECTORIES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

fn is_pinned(path: &Path, pinned: &[PathBuf]) -> bool {
    pinned.iter().any(|directory| path.starts_with(directory))
}

/// Files actively leased by running pipelines or background tasks.
/// Leased files are protected from eviction at all times.
static ACTIVE_LEASES: LazyLock<Mutex<HashMap<PathBuf, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// An RAII lease that protects a cached file from eviction while in active use.
#[derive(Debug)]
pub struct CacheLease {
    path: PathBuf,
}

impl CacheLease {
    /// Protects `path` until the returned lease is dropped. Leases on one path count, so the
    /// file stays protected until the last is dropped. The file need not exist yet.
    pub fn acquire(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let _mutation = mutation_guard(&path);
        Self::acquire_guarded(path)
    }

    fn acquire_while(path: PathBuf, active: &impl Fn() -> bool) -> Option<Self> {
        let lock = mutation_lock(&path);
        loop {
            if !active() {
                return None;
            }
            match lock.try_lock() {
                Ok(_mutation) => return Some(Self::acquire_guarded(path)),
                Err(std::sync::TryLockError::Poisoned(error)) => {
                    let _mutation = error.into_inner();
                    return Some(Self::acquire_guarded(path));
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    fn acquire_guarded(path: PathBuf) -> Self {
        let mut leases = ACTIVE_LEASES.lock().unwrap_or_else(|e| e.into_inner());
        *leases.entry(path.clone()).or_insert(0) += 1;
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CacheLease {
    fn drop(&mut self) {
        let mut leases = ACTIVE_LEASES.lock().unwrap_or_else(|e| e.into_inner());
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            leases.entry(self.path.clone())
        {
            if *entry.get() <= 1 {
                entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
    }
}

/// Whether a live `CacheLease` covers exactly `path` (leases do not cover directories).
pub fn is_leased(path: &Path) -> bool {
    let leases = ACTIVE_LEASES.lock().unwrap_or_else(|e| e.into_inner());
    leases.get(path).copied().unwrap_or(0) > 0
}

pub fn active_lease_count() -> usize {
    let leases = ACTIVE_LEASES.lock().unwrap_or_else(|e| e.into_inner());
    leases.values().sum()
}

#[cfg(test)]
pub fn clear_leases_for_test() {
    ACTIVE_LEASES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

pub fn total_leased_bytes(category: CacheCategory, directories: &CacheDirectories) -> u64 {
    let leases = ACTIVE_LEASES.lock().unwrap_or_else(|e| e.into_inner());
    let mut total = 0u64;
    for path in leases.keys() {
        if directories.category_of(path) == Some(category)
            && let Ok(meta) = std::fs::metadata(path)
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Returned by `admit_category_storage` when leased (in-use) files plus the new data would
/// exceed the category cap, so eviction cannot make room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InsufficientCapacity {
    pub category: CacheCategory,
    pub requested_bytes: u64,
    pub limit_bytes: u64,
    pub leased_bytes: u64,
}

impl std::fmt::Display for InsufficientCapacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "insufficient {} cache capacity (limit {} bytes, stored/reserved {} bytes, requested {} bytes)",
            self.category.label(),
            self.limit_bytes,
            self.leased_bytes,
            self.requested_bytes,
        )
    }
}

impl std::error::Error for InsufficientCapacity {}

/// Checks whether `bytes` can fit in `category` under the current budgets.
/// Compatibility check for callers that do not retain a reservation. New writers should
/// use `reserve_storage` to protect capacity until publication. Worker threads only.
pub fn admit_category_storage(
    category: CacheCategory,
    bytes: u64,
) -> Result<(), InsufficientCapacity> {
    match reserve_storage(category, Path::new("<capacity-check>"), bytes, || true) {
        Ok(_reservation) => Ok(()),
        Err(StorageAdmissionError::Capacity(error)) => Err(error),
        Err(StorageAdmissionError::Canceled) => Err(InsufficientCapacity {
            category,
            requested_bytes: bytes,
            limit_bytes: 0,
            leased_bytes: 0,
        }),
    }
}

fn is_temporary(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("tmp"))
        || path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".tmp"))
}

/// Caller must hold the state lock.
fn ensure_worker(state: &mut State) {
    if state.worker_started {
        return;
    }
    state.worker_started = true;
    if let Err(err) = std::thread::Builder::new()
        .name("geodata-cache".to_string())
        .spawn(worker)
    {
        eprintln!("[GeodataCache] Could not start the cache maintenance thread: {err}");
        state.worker_started = false;
    }
}

/// The maintenance thread body: sleeps until work is pending, runs one job without holding the
/// state lock, then publishes usage. Never returns.
fn worker() {
    let mut last_flush = std::time::Instant::now();
    'maintenance: loop {
        let mut state = SERVICE.state.lock().unwrap();
        if !state.retired_indices.is_empty() {
            let retired = std::mem::take(&mut state.retired_indices);
            drop(state);
            drop(retired);
            continue;
        }
        if !state.index_loaded {
            state.index_loaded = true;
            let inventory = state.index.clone();
            drop(state);
            if let Some(snapshot) = index::Snapshot::load(&inventory.directories) {
                let prepared = index::Ledger::prepare(snapshot.into_files());
                let retired = inventory
                    .ledger
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .replace_scan(prepared);
                drop(retired);
                inventory.changed.notify_all();
            }
            continue;
        }
        let job = loop {
            if !state.index_loaded || !state.retired_indices.is_empty() {
                drop(state);
                continue 'maintenance;
            }
            // Coalesce file updates without delaying explicit eviction/clear work.
            if state.pending.flush_index
                && !state.pending.scan
                && !state.pending.evict
                && !state.pending.compact
                && !state.pending.clear.iter().any(|clear| *clear)
                && last_flush.elapsed() < Duration::from_secs(5)
            {
                let wait = Duration::from_secs(5).saturating_sub(last_flush.elapsed());
                state = SERVICE.wake.wait_timeout(state, wait).unwrap().0;
                continue;
            }
            if let Some(job) = state.pending.take_job() {
                break job;
            }
            let (guard, timeout) = SERVICE
                .wake
                .wait_timeout(state, IDLE_SWEEP_INTERVAL)
                .unwrap();
            state = guard;
            // A long session keeps downloading; re-check the budgets on a slow
            // timer so enforcement does not depend on the user opening
            // Settings.
            if timeout.timed_out() && state.budgets.any_limit() && !state.directories.is_empty() {
                state.pending.evict = true;
            }
        };
        let directories = state.directories.clone();
        let inventory = state.index.clone();
        let budgets = state.budgets;
        state.running = true;
        drop(state);

        let mut checkpoint = None;
        let result = if job == Job::FlushIndex {
            None
        } else {
            inventory
                .ledger
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .begin_scan();
            let (headroom, eviction_request) = {
                let ledger = inventory.ledger.lock().unwrap_or_else(|e| e.into_inner());
                if job == Job::Evict {
                    let mut headroom = ledger.headroom;
                    for category in CacheCategory::ALL {
                        headroom[category.index()] =
                            headroom[category.index()].saturating_add(ledger.reserved(category));
                    }
                    (headroom, ledger.eviction_requested)
                } else {
                    ([0; CacheCategory::COUNT], 0)
                }
            };
            let (usage, report, files) = run_job(job, &directories, budgets, headroom);
            let entries: Vec<_> = files
                .into_iter()
                .map(|f| {
                    (
                        f.path,
                        index::Entry {
                            category: f.category,
                            bytes: f.bytes,
                        },
                    )
                })
                .collect();
            checkpoint = Some(index::Snapshot::from_files(&directories, entries.clone()));
            let prepared = index::Ledger::prepare(entries);
            let retired = {
                let mut ledger = inventory.ledger.lock().unwrap_or_else(|e| e.into_inner());
                let retired = ledger.replace_scan(prepared);
                if job == Job::Evict {
                    ledger.eviction_completed = eviction_request;
                }
                retired
            };
            drop(retired);
            inventory.changed.notify_all();
            Some((usage, report))
        };
        let updates = {
            let mut ledger = inventory.ledger.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut ledger.pending)
        };
        let persisted = if let Some(snapshot) = checkpoint {
            snapshot.save_with_updates(&updates)
        } else {
            index::Snapshot::update(&directories, &updates)
        };
        if let Err(error) = persisted {
            eprintln!("[GeodataCache] Could not persist local inventory: {error}");
            let mut ledger = inventory.ledger.lock().unwrap_or_else(|e| e.into_inner());
            for (path, entry) in updates {
                ledger.pending.entry(path).or_insert(entry);
            }
        }
        last_flush = std::time::Instant::now();

        if let Job::Clear(categories) = job {
            for (index, clear) in categories.into_iter().enumerate() {
                if clear {
                    CLEAR_REVISIONS[index].fetch_add(1, Ordering::Release);
                }
            }
        }

        let mut state = SERVICE.state.lock().unwrap();
        state.running = false;
        // The cache root may have changed while the sweep ran; a measurement of
        // the previous layout must not be published as the current one.
        if std::sync::Arc::ptr_eq(&state.index, &inventory)
            && let Some((usage, report)) = result
        {
            state.usage = Some(usage);
            if let Some(report) = report {
                state.last_report = Some(report);
            }
        }
    }
}

/// Runs `job` against a fresh scan. Returns the post-job usage and, for jobs that change files,
/// a report for the settings window.
fn run_job(
    job: Job,
    directories: &CacheDirectories,
    budgets: CacheBudgets,
    headroom: [u64; CacheCategory::COUNT],
) -> (CacheUsage, Option<String>, Vec<CachedFile>) {
    let now = now_secs();
    let (mut files, unclaimed) = scan(directories, now);
    let outcome = match job {
        Job::FlushIndex => unreachable!("flush does not scan"),
        Job::Scan => None,
        Job::Evict => {
            let mut outcome = enforce_budgets(&mut files, budgets);
            for category in CacheCategory::ALL {
                if let Some(limit) = budgets.category_limit_mb(category)
                    && headroom[category.index()] > 0
                {
                    trim(
                        &mut files,
                        limit
                            .saturating_mul(BYTES_PER_MB)
                            .saturating_sub(headroom[category.index()]),
                        |file| file.category == category,
                        &mut outcome,
                    );
                }
            }
            Some(outcome)
        }
        Job::Clear(categories) => Some(clear_categories(&mut files, categories)),
        Job::Compact => Some(compact_files(&mut files)),
    };
    let mut usage = summarize(&files, now_secs());
    usage.unclaimed = unclaimed;
    let report = outcome.map(|outcome| match job {
        Job::Compact => outcome.compaction_report(),
        _ => outcome.report(),
    });
    (usage, report, files)
}

/// One cached file, as seen by a sweep.
struct CachedFile {
    path: PathBuf,
    category: CacheCategory,
    bytes: u64,
    /// Newest of: this session's recorded use, the file's access time, its
    /// modification time.
    last_used_secs: u64,
    modified: Option<SystemTime>,
    /// In the active working set, so never a deletion candidate.
    protected: bool,
}

fn scan(directories: &CacheDirectories, now: u64) -> (Vec<CachedFile>, CategoryUsage) {
    let recent_use: HashMap<PathBuf, u64> = {
        let recent = RECENT_USE.lock().unwrap();
        recent
            .iter()
            .map(|(path, stamp)| (path.clone(), *stamp))
            .collect()
    };

    let pinned = pinned_snapshot();
    let mut files = Vec::new();
    let mut unclaimed = CategoryUsage::default();
    for root in directories.distinct_roots() {
        collect_files(
            &root,
            directories,
            now,
            &recent_use,
            &pinned,
            &mut files,
            &mut unclaimed,
        );
    }
    (files, unclaimed)
}

/// Iterative directory walk of `root`. Skips symlinks and `.tmp` files and silently ignores
/// unreadable directories, so a scan never fails; it just under-counts.
#[allow(clippy::too_many_arguments)]
fn collect_files(
    root: &Path,
    directories: &CacheDirectories,
    now: u64,
    recent_use: &HashMap<PathBuf, u64>,
    pinned: &[PathBuf],
    out: &mut Vec<CachedFile>,
    unclaimed: &mut CategoryUsage,
) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            // Never follow a link: it could point anywhere outside the cache.
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            if file_type.is_dir() {
                if !is_temporary(&path) {
                    pending.push(path);
                }
                continue;
            }
            if !file_type.is_file() || is_temporary(&path) || index::is_snapshot(&path) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let Some(category) = directories.category_of(&path) else {
                unclaimed.bytes += metadata.len();
                unclaimed.files += 1;
                continue;
            };
            let last_used_secs = last_used_secs(&path, &metadata, recent_use, now);
            out.push(CachedFile {
                protected: now.saturating_sub(last_used_secs) < IN_USE_GRACE_SECS
                    || is_pinned(&path, pinned)
                    || is_leased(&path),
                path,
                category,
                bytes: metadata.len(),
                last_used_secs,
                modified: metadata.modified().ok(),
            });
        }
    }
}

fn last_used_secs(
    path: &Path,
    metadata: &std::fs::Metadata,
    recent_use: &HashMap<PathBuf, u64>,
    now: u64,
) -> u64 {
    let unix_secs = |time: std::io::Result<SystemTime>| {
        time.ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|since_epoch| since_epoch.as_secs())
            .unwrap_or(0)
    };
    let stamp = recent_use
        .get(path)
        .copied()
        .unwrap_or(0)
        .max(unix_secs(metadata.accessed()))
        .max(unix_secs(metadata.modified()));
    // A filesystem that reports neither timestamp leaves nothing to rank by.
    // Treat the file as just used rather than delete at random.
    if stamp == 0 { now } else { stamp }
}

/// Tallies for one job. Compaction reuses the fields: "removed" counts files rewritten and
/// bytes saved.
#[derive(Default)]
struct EvictionOutcome {
    removed_files: usize,
    removed_bytes: u64,
    /// Kept despite being over budget: in use, or undeletable right now.
    skipped_files: usize,
}

impl EvictionOutcome {
    fn report(&self) -> String {
        let mut report = if self.removed_files == 0 {
            "Nothing to remove.".to_string()
        } else {
            format!(
                "Removed {} file(s), freeing {}.",
                self.removed_files,
                format_bytes(self.removed_bytes)
            )
        };
        if self.skipped_files > 0 {
            report.push_str(&format!(
                " {} file(s) in use were kept.",
                self.skipped_files
            ));
        }
        report
    }

    /// The same counters, worded for a pass that rewrites rather than deletes.
    fn compaction_report(&self) -> String {
        let mut report = if self.removed_files == 0 {
            "Already compact.".to_string()
        } else {
            format!(
                "Compressed {} file(s), reclaiming {}.",
                self.removed_files,
                format_bytes(self.removed_bytes)
            )
        };
        if self.skipped_files > 0 {
            report.push_str(&format!(
                " {} file(s) in use were left as they were.",
                self.skipped_files
            ));
        }
        report
    }
}

/// Rewrites cached rasters compressed, in place.
///
/// Terrain tiles and LiDAR surface rasters are compacted. Map tiles are PNG and
/// JPEG, point clouds are LAZ, and land cover is a palette image -- all already
/// entropy coded, so wrapping them spends CPU to save nothing (measured at
/// 99.9% for LAZ).
///
/// A file in the active working set is skipped rather than rewritten: the
/// rename underneath a reader would be a decode failure, and the file will
/// still be here for the next run.
fn compact_files(files: &mut [CachedFile]) -> EvictionOutcome {
    let mut outcome = EvictionOutcome::default();
    for file in files.iter_mut() {
        if !is_compactable(file) {
            continue;
        }
        let _mutation = mutation_guard(&file.path);
        let replaced = std::fs::metadata(&file.path).is_ok_and(|metadata| {
            metadata.len() != file.bytes || metadata.modified().ok() != file.modified
        });
        if file.protected || replaced || is_leased(&file.path) {
            outcome.skipped_files += 1;
            continue;
        }
        match crate::engine::terrain::blob::compact(&file.path) {
            Ok(0) => {}
            Ok(saved) => {
                outcome.removed_bytes += saved;
                outcome.removed_files += 1;
                file.bytes = file.bytes.saturating_sub(saved);
                file.modified = std::fs::metadata(&file.path)
                    .ok()
                    .and_then(|m| m.modified().ok());
                note_file_written(&file.path, file.bytes);
            }
            Err(err) => {
                eprintln!(
                    "[GeodataCache] Could not compact {}: {err}",
                    file.path.display()
                );
                outcome.skipped_files += 1;
            }
        }
    }
    outcome
}

/// Whether a cached file is one of the raw rasters worth wrapping.
///
/// The LiDAR surface store holds `.tif` rasters alongside `surface.json`
/// manifests, and the catalog store is JSON throughout. Both are read with
/// plain `fs::read` and `serde_json`, not through the blob reader, so
/// compressing them would make them unparseable. Extension is the only thing
/// that separates them, and it is checked rather than assumed.
fn is_compactable(file: &CachedFile) -> bool {
    match file.category {
        CacheCategory::Terrain => true,
        CacheCategory::LidarSurfaces => file
            .path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("tif")),
        _ => false,
    }
}

/// Trims each capped category to its cap, oldest use first. Population is skipped outright
/// even if a cap is somehow set, since re-fetching those rasters is costly.
fn enforce_budgets(files: &mut Vec<CachedFile>, budgets: CacheBudgets) -> EvictionOutcome {
    let mut outcome = EvictionOutcome::default();
    // Least recently used first within every individual category.
    files.sort_by_key(|file| file.last_used_secs);

    for category in CacheCategory::ALL {
        if category == CacheCategory::Population {
            continue;
        }
        if let Some(limit_mb) = budgets.category_limit_mb(category) {
            trim(
                files,
                limit_mb * BYTES_PER_MB,
                |file| file.category == category,
                &mut outcome,
            );
        }
    }
    outcome
}

fn clear_categories(
    files: &mut Vec<CachedFile>,
    categories: [bool; CacheCategory::COUNT],
) -> EvictionOutcome {
    let mut outcome = EvictionOutcome::default();
    files.sort_by_key(|file| file.last_used_secs);
    trim(
        files,
        0,
        |file| categories[file.category.index()],
        &mut outcome,
    );
    outcome
}

/// Deletes selected files, least recently used first, until they fit
/// `limit_bytes`. Survivors stay in `files` so a later pass sees the real
/// remaining usage.
fn trim(
    files: &mut Vec<CachedFile>,
    limit_bytes: u64,
    selected: impl Fn(&CachedFile) -> bool,
    outcome: &mut EvictionOutcome,
) {
    let mut used: u64 = files
        .iter()
        .filter(|file| selected(file))
        .map(|file| file.bytes)
        .sum();
    if used <= limit_bytes {
        return;
    }

    // Taken once per pass (it locks and clones the pin list), after the scan and
    // just before the first delete.
    let pinned = pinned_snapshot();
    let mut kept = Vec::with_capacity(files.len());
    for file in std::mem::take(files) {
        if used <= limit_bytes || !selected(&file) {
            kept.push(file);
            continue;
        }
        let _mutation = mutation_guard(&file.path);
        let recently_used = RECENT_USE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peek(&file.path)
            .is_some_and(|stamp| now_secs().saturating_sub(*stamp) < IN_USE_GRACE_SECS);
        let replaced = std::fs::metadata(&file.path).is_ok_and(|metadata| {
            metadata.len() != file.bytes || metadata.modified().ok() != file.modified
        });
        if recently_used || replaced {
            outcome.skipped_files += 1;
            kept.push(file);
            continue;
        }
        // Re-checked under the same guard as lease acquisition and publication.
        if file.protected || is_leased(&file.path) || is_pinned(&file.path, &pinned) {
            outcome.skipped_files += 1;
            kept.push(file);
            continue;
        }
        match std::fs::remove_file(&file.path) {
            Ok(()) => {
                used = used.saturating_sub(file.bytes);
                outcome.removed_files += 1;
                outcome.removed_bytes += file.bytes;
                forget_recent_use(&file.path);
                note_file_removed(&file.path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                used = used.saturating_sub(file.bytes);
                note_file_removed(&file.path);
            }
            Err(err) => {
                // Windows refuses to unlink a file another thread has open,
                // which is precisely the file we must not delete.
                eprintln!(
                    "[GeodataCache] Keeping {} (could not remove it: {err})",
                    file.path.display()
                );
                outcome.skipped_files += 1;
                kept.push(file);
            }
        }
    }
    *files = kept;
}

fn summarize(files: &[CachedFile], now: u64) -> CacheUsage {
    let mut usage = CacheUsage {
        measured_at_secs: now,
        ..CacheUsage::default()
    };
    for file in files {
        let category = &mut usage.categories[file.category.index()];
        category.bytes += file.bytes;
        category.files += 1;
    }
    usage
}

/// Shared formatting so the settings readout and the sweep reports agree.
pub fn format_bytes(bytes: u64) -> String {
    const GB: f64 = (1024 * 1024 * 1024) as f64;
    const MB: f64 = (1024 * 1024) as f64;
    let bytes = bytes as f64;
    if bytes >= GB {
        format!("{:.2} GB", bytes / GB)
    } else if bytes >= MB {
        format!("{:.0} MB", bytes / MB)
    } else {
        format!("{:.0} KB", bytes / 1024.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canceled_admission_does_not_wait_for_a_busy_mutation_lock() {
        let path = PathBuf::from("canceled-admission-fixture");
        let _mutation = mutation_guard(&path);
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            send.send(matches!(
                reserve_storage(CacheCategory::PointClouds, &path, 1, || false),
                Err(StorageAdmissionError::Canceled)
            ))
            .unwrap();
        });
        let result = receive.recv_timeout(Duration::from_secs(2));
        drop(_mutation);
        worker.join().unwrap();
        assert!(result.unwrap());
    }

    #[test]
    fn abandoned_capacity_wait_withdraws_its_eviction_headroom() {
        let inventory = std::sync::Arc::new(index::FileIndex::default());
        inventory.ledger.lock().unwrap().headroom[CacheCategory::PointClouds.index()] = 80;
        let request = StorageHeadroom {
            inventory: inventory.clone(),
            category: CacheCategory::PointClouds,
            bytes: 30,
        };
        drop(request);
        assert_eq!(
            inventory.ledger.lock().unwrap().headroom[CacheCategory::PointClouds.index()],
            50
        );
    }

    #[test]
    fn point_clouds_are_budgeted_apart_from_the_surfaces_built_from_them() {
        // The layout the application actually builds: map tiles and terrain
        // share the chosen root, the rest get their own directory.
        let root = Path::new("/cache");
        let dirs = CacheDirectories::from_roots(
            root,
            root,
            &root.join("landcover"),
            &root.join("population"),
            &root.join("lidar"),
        );

        // Disjoint, or usage is double counted and a surface cap could delete
        // the point clouds that make the next surface cheap to build. The two
        // stores sit side by side under one root, so only the store directory
        // tells them apart.
        assert_eq!(
            dirs.category_of(&root.join("lidar/tiles/0-0-0-0.laz")),
            Some(CacheCategory::PointClouds)
        );
        assert_eq!(
            dirs.category_of(&root.join("lidar/surfaces/abcd/dsm.tif")),
            Some(CacheCategory::LidarSurfaces)
        );
        assert_eq!(
            dirs.category_of(&root.join("lidar/catalog/usgs.json")),
            Some(CacheCategory::LidarSurfaces)
        );
        // A file loose in the LiDAR root belongs to neither store, and is not
        // guessed into one of them.
        assert_eq!(dirs.category_of(&root.join("lidar/stray.bin")), None);
    }

    #[test]
    fn terrain_is_found_however_deeply_the_layout_nested_it() {
        // Both layouts this application has shipped, plus the loose `.hgt`
        // tiles that landed directly in the terrain directory. Before these
        // were all recognized, 26 GB of elevation sat outside every cap
        // because the scan only looked one level down.
        let root = PathBuf::from("/radio-cache");
        let dirs = CacheDirectories::from_roots(
            &root,
            &root,
            &root.join("landcover"),
            &root.join("population"),
            &root.join("lidar"),
        );
        for path in [
            "3dep/3dep_v2_-122.5_45.8.tif",
            "terrain/3dep/3dep_v2_-122.5_45.8.tif",
            "terrain/3dep13/n47w122.tif",
            "terrain/N47W122.hgt",
            "terrain/glo30/n47w122.tif",
        ] {
            assert_eq!(
                dirs.category_of(&root.join(path)),
                Some(CacheCategory::Terrain),
                "{path} was not recognized as terrain"
            );
        }
    }

    /// Measures the real cache on this machine, so the classifier is checked
    /// against a layout nobody designed. Ignored by default; run with
    /// `--ignored` after touching classification.
    #[test]
    #[ignore]
    fn the_real_cache_on_disk_is_accounted_for() {
        let Ok(root) = std::env::var("RIDGECAST_CACHE_ROOT") else {
            eprintln!("set RIDGECAST_CACHE_ROOT to measure a real cache");
            return;
        };
        let root = PathBuf::from(root);
        let directories = CacheDirectories::from_roots(
            &root,
            &root,
            &root.join("landcover"),
            &root.join("population"),
            &root.join("lidar"),
        );
        let (files, unclaimed) = scan(&directories, now_secs());
        let usage = summarize(&files, now_secs());
        let gb = |bytes: u64| bytes as f64 / 1024.0 / 1024.0 / 1024.0;
        for category in CacheCategory::ALL {
            let measured = usage.of(category);
            println!(
                "{:>16} {:8.2} GB {:8} files",
                category.label(),
                gb(measured.bytes),
                measured.files
            );
        }
        println!(
            "{:>16} {:8.2} GB {:8} files",
            "unclaimed",
            gb(unclaimed.bytes),
            unclaimed.files
        );
        println!(
            "{:>16} {:8.2} GB {:8} files",
            "TOTAL",
            gb(usage.total_bytes() + unclaimed.bytes),
            files.len() + unclaimed.files
        );
    }

    #[test]
    fn data_no_category_claims_is_left_alone() {
        // The amateur license database costs an import to rebuild and is held
        // open by sqlite. Sweeping it because it happens to sit in the cache
        // root would be an expensive, silent loss.
        let root = PathBuf::from("/radio-cache");
        let dirs = CacheDirectories::from_roots(
            &root,
            &root,
            &root.join("landcover"),
            &root.join("population"),
            &root.join("lidar"),
        );
        assert_eq!(dirs.category_of(&root.join("amateur/amateur.sqlite")), None);
        assert_eq!(dirs.category_of(&root.join("node_sources/mine.json")), None);
        assert_eq!(dirs.category_of(&root.join("cache_config.json")), None);
    }

    #[test]
    fn every_category_is_shown_measured_and_capped_independently() {
        // The dialog iterates ALL, so a variant missing from it is invisible.
        assert_eq!(CacheCategory::ALL.len(), CacheCategory::COUNT);
        let mut budgets = CacheBudgets::default();
        for category in CacheCategory::ALL {
            assert!(!category.label().is_empty());
            assert!(!category.description().is_empty());
            assert!(suggested_limit_mb(category) > 0);
            assert_eq!(budgets.category_limit_mb(category), None);
            budgets.set_category_limit_mb(category, Some(1234));
            assert_eq!(
                budgets.category_limit_mb(category),
                Some(1234),
                "{} did not round-trip its own cap",
                category.label()
            );
        }
        // Indices must be distinct or two categories share a usage slot.
        let mut seen: Vec<usize> = CacheCategory::ALL.iter().map(|c| c.index()).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), CacheCategory::COUNT);
    }

    #[test]
    fn a_budget_written_before_point_clouds_existed_loads_uncapped() {
        let legacy = r#"{"total_limit_mb":8192,"map_tiles_limit_mb":2048,
            "terrain_limit_mb":null,"land_cover_limit_mb":null,
            "population_limit_mb":null,"lidar_surfaces_limit_mb":4096}"#;
        let budgets: CacheBudgets = serde_json::from_str(legacy).expect("legacy budgets load");
        assert_eq!(budgets.total_limit_mb, Some(8192));
        assert_eq!(budgets.lidar_surfaces_limit_mb, Some(4096));
        // Upgrading must not silently start evicting the newly cached clouds.
        assert_eq!(budgets.category_limit_mb(CacheCategory::PointClouds), None);
    }

    #[test]
    fn an_unconfigured_cache_is_still_capped() {
        // `Default` leaves every trigger of the eviction worker gated off, so a
        // cache that was never configured grows without limit. One real install
        // reached 164 GB, 87 of it surface rasters.
        assert!(
            !CacheBudgets::default().any_limit(),
            "the no-cap default is what makes the fallback matter"
        );
        let suggested = CacheBudgets::suggested();
        assert!(suggested.any_limit());
        assert_eq!(suggested.total_limit_mb, None);
        for category in CacheCategory::ALL {
            let expected_limit = (category != CacheCategory::Population)
                .then(|| Some(suggested_limit_mb(category)))
                .flatten();
            assert_eq!(
                suggested.category_limit_mb(category),
                expected_limit,
                "{} has no cap when nothing was configured",
                category.label()
            );
        }
    }

    #[test]
    fn compaction_leaves_the_json_beside_the_rasters_alone() {
        // The LiDAR stores mix `.tif` rasters with `surface.json` manifests and
        // catalog entries, and only the rasters are read through the blob
        // reader. Wrapping the JSON would make it unparseable.
        let root = test_dir("compactable");
        let raster = cached_file(&root, "dsm-0-0.tif", CacheCategory::LidarSurfaces, 1, 0);
        let manifest = cached_file(&root, "surface.json", CacheCategory::LidarSurfaces, 1, 0);
        let cloud = cached_file(&root, "0-0-0-0.laz", CacheCategory::PointClouds, 1, 0);
        let tile = cached_file(&root, "3dep_v2.tif", CacheCategory::Terrain, 1, 0);

        assert!(is_compactable(&raster));
        assert!(is_compactable(&tile));
        assert!(!is_compactable(&manifest));
        // Already entropy coded; wrapping spends CPU to save nothing.
        assert!(!is_compactable(&cloud));

        let _ = std::fs::remove_dir_all(root);
    }

    fn test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "ridgecast_disk_cache_test_{}_{}_{}",
            name,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time must follow Unix epoch")
                .as_nanos()
        ))
    }

    /// A cache file of `bytes` bytes, last used `age_secs` ago.
    fn cached_file(
        directory: &Path,
        name: &str,
        category: CacheCategory,
        bytes: usize,
        age_secs: u64,
    ) -> CachedFile {
        std::fs::create_dir_all(directory).expect("test cache directory should be created");
        let path = directory.join(name);
        std::fs::write(&path, vec![0u8; bytes]).expect("test cache file should be written");
        let now = now_secs();
        let modified = std::fs::metadata(&path).unwrap().modified().ok();
        CachedFile {
            path,
            category,
            bytes: bytes as u64,
            last_used_secs: now.saturating_sub(age_secs),
            modified,
            protected: age_secs < IN_USE_GRACE_SECS,
        }
    }

    #[test]
    fn eviction_removes_the_least_recently_used_files_first() {
        let root = test_dir("lru_order");
        let mut files = vec![
            cached_file(&root, "oldest", CacheCategory::Terrain, 2048, 3_600),
            cached_file(&root, "middle", CacheCategory::Terrain, 2048, 1_800),
            cached_file(&root, "newest", CacheCategory::Terrain, 2048, 600),
        ];
        // Budgets are expressed in megabytes, so this trims to an explicit
        // byte budget instead: the eviction order is what matters here.
        let mut outcome = EvictionOutcome::default();
        files.sort_by_key(|file| file.last_used_secs);
        trim(&mut files, 2048, |_| true, &mut outcome);

        assert_eq!(outcome.removed_files, 2);
        assert!(!root.join("oldest").exists(), "oldest file survived");
        assert!(!root.join("middle").exists(), "middle file survived");
        assert!(
            root.join("newest").exists(),
            "the most recently used file must be the last to go"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn files_in_active_use_are_never_evicted() {
        let root = test_dir("in_use");
        let mut files = vec![
            cached_file(&root, "in_use", CacheCategory::Terrain, 4096, 0),
            cached_file(&root, "idle", CacheCategory::Terrain, 4096, 7_200),
        ];
        let mut outcome = EvictionOutcome::default();
        files.sort_by_key(|file| file.last_used_secs);
        // A budget of zero: without the grace period both files would go.
        trim(&mut files, 0, |_| true, &mut outcome);

        assert!(
            root.join("in_use").exists(),
            "a file written or read seconds ago is part of the working set"
        );
        assert!(!root.join("idle").exists());
        assert_eq!(outcome.skipped_files, 1);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_category_cap_only_evicts_its_own_category() {
        let root = test_dir("category_cap");
        let terrain = root.join("terrain");
        let tiles = root.join("tiles");
        let mut files = vec![
            cached_file(&terrain, "tile.tif", CacheCategory::Terrain, 4096, 7_200),
            cached_file(&tiles, "tile.png", CacheCategory::MapTiles, 4096, 7_200),
        ];
        let mut outcome = EvictionOutcome::default();
        files.sort_by_key(|file| file.last_used_secs);
        trim(
            &mut files,
            0,
            |file| file.category == CacheCategory::Terrain,
            &mut outcome,
        );

        assert!(!terrain.join("tile.tif").exists());
        assert!(
            tiles.join("tile.png").exists(),
            "a terrain cap must not delete map tiles"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn population_rasters_are_never_evicted_automatically() {
        let root = test_dir("population_retained");
        let terrain = cached_file(&root, "terrain.tif", CacheCategory::Terrain, 2048, 7_200);
        let population = cached_file(
            &root,
            "usa_ppp_2020_UNadj_constrained.tif",
            CacheCategory::Population,
            4096,
            7_200,
        );
        let population_path = population.path.clone();
        let mut files = vec![terrain, population];
        let budgets = CacheBudgets {
            total_limit_mb: Some(0),
            terrain_limit_mb: Some(0),
            population_limit_mb: Some(0),
            ..CacheBudgets::default()
        };

        let outcome = enforce_budgets(&mut files, budgets);
        assert_eq!(outcome.removed_files, 1);
        assert!(population_path.exists(), "population data must be retained");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].category, CacheCategory::Population);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn partial_downloads_are_neither_measured_nor_evicted() {
        let root = test_dir("partial");
        let land_cover = root.join("landcover");
        std::fs::create_dir_all(&land_cover).expect("test cache directory should be created");
        std::fs::write(land_cover.join("nlcd_n47_w123.tif"), vec![0u8; 2048])
            .expect("test cache file should be written");
        std::fs::write(land_cover.join("nlcd_n47_w122.tmp"), vec![0u8; 4096])
            .expect("test cache file should be written");

        let directories = CacheDirectories::from_roots(
            &root.join("map_tiles"),
            &root.join("terrain"),
            &land_cover,
            &root.join("population"),
            &root.join("lidar"),
        );
        let now = now_secs();
        let (mut files, _) = scan(&directories, now);

        assert_eq!(
            files.len(),
            1,
            "the in-progress download must not be listed"
        );
        assert_eq!(
            summarize(&files, now).of(CacheCategory::LandCover).bytes,
            2048
        );

        let mut outcome = EvictionOutcome::default();
        trim(&mut files, 0, |_| true, &mut outcome);
        assert!(
            land_cover.join("nlcd_n47_w122.tmp").exists(),
            "an in-progress download must survive eviction"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn categories_stay_disjoint_when_they_share_a_root() {
        // A user-selected cache root gives map tiles and terrain the same
        // directory; only the provider subdirectories keep them apart.
        let root = PathBuf::from("/radio-cache");
        let directories = CacheDirectories::from_roots(
            &root,
            &root,
            &root.join("landcover"),
            &root.join("population"),
            &root.join("lidar"),
        );

        // One root, walked once: the two categories are told apart by the
        // provider directory alone, so a terrain cap can never take a map tile.
        assert_eq!(
            directories.category_of(&root.join("satellite/12/345/678.png")),
            Some(CacheCategory::MapTiles)
        );
        assert_eq!(
            directories.category_of(&root.join("3dep13/n47w122.tif")),
            Some(CacheCategory::Terrain)
        );
        // Land cover and population live inside the chosen root, so the walk
        // of that root already covers them; listing them again would count
        // every byte in them twice.
        assert_eq!(
            directories.distinct_roots(),
            vec![root.clone()],
            "nested roots must collapse into the walk that contains them"
        );
        assert_eq!(
            directories.category_of(&root.join("landcover/nlcd_47_-122.tif")),
            Some(CacheCategory::LandCover)
        );
    }

    #[test]
    fn every_category_is_measured_and_cleared() {
        // The per-category arrays are indexed by `CacheCategory::index`, so a
        // category added without widening them panics on the new index.
        let root = test_dir("all_categories");
        let mut files: Vec<CachedFile> = CacheCategory::ALL
            .iter()
            .enumerate()
            .map(|(nth, category)| {
                cached_file(&root.join(nth.to_string()), "tile", *category, 2048, 7_200)
            })
            .collect();

        let usage = summarize(&files, now_secs());
        for category in CacheCategory::ALL {
            assert_eq!(
                usage.of(category).files,
                1,
                "{} was not measured",
                category.label()
            );
        }
        assert_eq!(usage.total_bytes(), 2048 * CacheCategory::COUNT as u64);

        let outcome = clear_categories(&mut files, [true; CacheCategory::COUNT]);
        assert_eq!(outcome.removed_files, CacheCategory::COUNT);
        assert!(files.is_empty());

        let _ = std::fs::remove_dir_all(root);
    }

    fn regional_water_cache_fixture() -> (tempfile::TempDir, CacheDirectories, u64) {
        let root = tempfile::tempdir().unwrap();
        let mut water_bytes = 0;
        for (path, length) in [
            ("water_vector/metadata.json", 32),
            ("water_vector/previous.json", 24),
            ("water_vector/source-identity/12/655/1423.mvt", 64),
            ("water_vector/source-identity/12/655/1423.mvt.json", 48),
        ] {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, vec![0; length]).unwrap();
            water_bytes += length as u64;
        }
        std::fs::create_dir_all(root.path().join("glo30")).unwrap();
        std::fs::write(root.path().join("glo30/land.tif"), [0; 16]).unwrap();
        let directories = CacheDirectories::from_roots(
            root.path(),
            root.path(),
            &root.path().join("landcover"),
            &root.path().join("population"),
            &root.path().join("lidar"),
        );
        (root, directories, water_bytes)
    }

    #[test]
    fn regional_water_metadata_raw_tiles_and_sidecars_are_measured_and_evicted() {
        let (root, directories, water_bytes) = regional_water_cache_fixture();
        let (mut files, unclaimed) = scan(&directories, now_secs() + IN_USE_GRACE_SECS + 1);
        assert_eq!(unclaimed.bytes, 0);
        let usage = summarize(&files, now_secs());
        assert_eq!(usage.of(CacheCategory::MapTiles).files, 4);
        assert_eq!(usage.of(CacheCategory::MapTiles).bytes, water_bytes);
        assert_eq!(usage.total_bytes(), water_bytes + 16);

        let mut outcome = EvictionOutcome::default();
        trim(
            &mut files,
            0,
            |file| file.category == CacheCategory::MapTiles,
            &mut outcome,
        );
        assert_eq!(outcome.removed_files, 4);
        assert_eq!(outcome.removed_bytes, water_bytes);
        assert!(root.path().join("glo30/land.tif").exists());
        assert_eq!(summarize(&files, now_secs()).total_bytes(), 16);
    }

    #[test]
    fn clearing_map_tiles_removes_regional_water_without_clearing_terrain() {
        let (root, directories, _) = regional_water_cache_fixture();
        let (mut files, _) = scan(&directories, now_secs() + IN_USE_GRACE_SECS + 1);
        let mut categories = [false; CacheCategory::COUNT];
        categories[CacheCategory::MapTiles.index()] = true;
        let outcome = clear_categories(&mut files, categories);
        assert_eq!(outcome.removed_files, 4);
        assert!(root.path().join("glo30/land.tif").exists());
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].category, CacheCategory::Terrain);
    }

    #[test]
    fn budgets_clamp_out_of_range_limits() {
        let budgets = CacheBudgets {
            total_limit_mb: Some(0),
            terrain_limit_mb: Some(MAX_LIMIT_MB * 4),
            map_tiles_limit_mb: None,
            land_cover_limit_mb: Some(1024),
            lidar_surfaces_limit_mb: None,
            point_clouds_limit_mb: None,
            coverage_limit_mb: None,
            links_limit_mb: None,
            population_limit_mb: None,
        }
        .normalized();

        assert_eq!(budgets.total_limit_mb, None);
        assert_eq!(budgets.terrain_limit_mb, Some(MAX_LIMIT_MB));
        assert_eq!(budgets.map_tiles_limit_mb, None);
        assert_eq!(budgets.land_cover_limit_mb, Some(1024));
    }

    #[test]
    fn a_legacy_total_cap_alone_is_not_a_limit() {
        let budgets = CacheBudgets {
            total_limit_mb: Some(8192),
            ..CacheBudgets::default()
        };
        assert!(!budgets.any_limit());
        assert_eq!(budgets.normalized().total_limit_mb, None);
    }

    #[test]
    fn missing_budget_fields_default_to_no_limit() {
        let budgets: CacheBudgets = serde_json::from_str(r#"{"terrain_limit_mb":4096}"#)
            .expect("partial budgets should use defaults");

        assert_eq!(budgets.terrain_limit_mb, Some(4096));
        assert_eq!(budgets.total_limit_mb, None);
        assert!(budgets.any_limit());
        assert!(!CacheBudgets::default().any_limit());
    }

    #[test]
    fn links_have_a_separate_category_and_new_installation_budget() {
        let root = PathBuf::from("/radio-cache");
        let directories = CacheDirectories::from_roots(
            &root,
            &root,
            &root.join("landcover"),
            &root.join("population"),
            &root.join("lidar"),
        );
        assert_eq!(
            directories
                .category_of(&root.join("links/example.rlinks"))
                .map(CacheCategory::label),
            Some("Links")
        );
        let budgets = serde_json::to_value(CacheBudgets::suggested()).unwrap();
        assert_eq!(
            budgets
                .get("links_limit_mb")
                .and_then(|value| value.as_u64()),
            Some(256)
        );
    }

    #[test]
    fn coverage_has_its_own_budget_and_tracks_usage_across_sessions() {
        let root = test_dir("coverage");
        let path = root.join("coverage/example.rcov");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"grid").unwrap();
        touch(&path);
        // Forget process-local tracking, as a restart would.
        forget_recent_use(&path);
        let metadata = std::fs::metadata(&path).unwrap();
        let now = now_secs();
        assert!(now.saturating_sub(last_used_secs(&path, &metadata, &HashMap::new(), now)) < 5);
        let directories = CacheDirectories::from_roots(
            &root,
            &root,
            &root.join("landcover"),
            &root.join("population"),
            &root.join("lidar"),
        );
        assert_eq!(
            directories.category_of(&path),
            Some(CacheCategory::Coverage)
        );
        assert_eq!(
            CacheBudgets::suggested().category_limit_mb(CacheCategory::Coverage),
            Some(1024)
        );
        assert_eq!(
            CacheBudgets::default().category_limit_mb(CacheCategory::Coverage),
            None
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn leases_protect_files_from_eviction_and_release_on_drop() {
        let root = test_dir("leases");
        clear_leases_for_test();
        let path1 = root.join("tiles/tile1.laz");
        let path2 = root.join("tiles/tile2.laz");
        std::fs::create_dir_all(path1.parent().unwrap()).unwrap();
        std::fs::write(&path1, vec![1u8; 1024]).unwrap();
        std::fs::write(&path2, vec![2u8; 1024]).unwrap();

        let directories = CacheDirectories::from_roots(
            &root,
            &root,
            &root.join("landcover"),
            &root.join("population"),
            &root,
        );

        // Acquire lease on path2 only
        let lease2 = CacheLease::acquire(&path2);
        assert_eq!(active_lease_count(), 1);
        assert!(is_leased(&path2));
        assert!(!is_leased(&path1));

        let now = now_secs() + IN_USE_GRACE_SECS + 10;
        let (mut files, _) = scan(&directories, now);
        assert_eq!(files.len(), 2);

        // File 2 is protected by lease, File 1 is not
        let f1 = files.iter().find(|f| f.path == path1).unwrap();
        let f2 = files.iter().find(|f| f.path == path2).unwrap();
        assert!(!f1.protected);
        assert!(f2.protected);

        // Evict down to 0 bytes: path1 should be deleted, path2 must be kept!
        let mut outcome = EvictionOutcome::default();
        trim(&mut files, 0, |_| true, &mut outcome);
        assert_eq!(outcome.removed_files, 1);
        assert_eq!(outcome.skipped_files, 1);
        assert!(!path1.exists());
        assert!(path2.exists());

        // Now drop the lease on path2
        drop(lease2);
        assert_eq!(active_lease_count(), 0);
        assert!(!is_leased(&path2));

        // Evict again: now path2 is removed
        let (mut files, _) = scan(&directories, now);
        assert_eq!(files.len(), 1);
        assert!(!files[0].protected);
        let mut outcome = EvictionOutcome::default();
        trim(&mut files, 0, |_| true, &mut outcome);
        assert_eq!(outcome.removed_files, 1);
        assert!(!path2.exists());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn admit_category_storage_rejects_insufficient_capacity() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = test_dir("admit");
        clear_leases_for_test();
        let dir = root.join("lidar/tiles");
        std::fs::create_dir_all(&dir).unwrap();
        let tile = dir.join("big.laz");
        // 60 MB file
        std::fs::write(&tile, vec![0u8; 1024]).unwrap();

        let directories = CacheDirectories::from_roots(
            &root,
            &root,
            &root.join("landcover"),
            &root.join("population"),
            &root.join("lidar"),
        );
        let budgets = CacheBudgets {
            point_clouds_limit_mb: Some(64),
            ..Default::default()
        };
        configure(directories, budgets);

        // Without lease: admitting 10 MB succeeds
        assert!(admit_category_storage(CacheCategory::PointClouds, 10 * 1024 * 1024).is_ok());

        // Now lease a 60 MB file
        let lease = CacheLease::acquire(&tile);
        // Mock the metadata by asserting leased bytes calculation
        // If leased bytes + 10 MB > 64 MB:
        // Here tile is 1024 bytes, so requesting 65 MB will fail
        let over_limit = 65 * 1024 * 1024;
        let err = admit_category_storage(CacheCategory::PointClouds, over_limit).unwrap_err();
        assert_eq!(err.category, CacheCategory::PointClouds);
        assert_eq!(err.limit_bytes, 64 * 1024 * 1024);

        drop(lease);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn stale_scan_cannot_evict_a_freshly_published_replacement() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let path = root.join("lidar/tiles/tile.laz");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"old").unwrap();
        let stamp = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(stamp)
                    .set_modified(stamp),
            )
            .unwrap();
        let directories = CacheDirectories::from_roots(
            root,
            root,
            &root.join("landcover"),
            &root.join("population"),
            &root.join("lidar"),
        );
        let (mut files, _) = scan(&directories, now_secs());
        assert_eq!(files.len(), 1);
        assert!(!files[0].protected);
        {
            let _mutation = mutation_guard(&path);
            std::fs::write(&path, b"new").unwrap();
            note_file_written(&path, 3);
        }
        trim(&mut files, 0, |_| true, &mut EvictionOutcome::default());
        assert_eq!(std::fs::read(path).unwrap(), b"new");
    }

    #[test]
    fn atomic_temporary_files_and_directories_are_not_inventory_entries() {
        use std::io::Write;
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        std::fs::create_dir_all(root.join("lidar/tiles")).unwrap();
        let mut temporary = tempfile::NamedTempFile::new_in(root.join("lidar/tiles")).unwrap();
        temporary.write_all(b"not published").unwrap();
        let staging = tempfile::tempdir_in(root.join("lidar/tiles")).unwrap();
        std::fs::write(staging.path().join("tile.laz"), b"not published").unwrap();
        let directories = CacheDirectories::from_roots(
            root,
            root,
            &root.join("landcover"),
            &root.join("population"),
            &root.join("lidar"),
        );
        assert!(scan(&directories, now_secs()).0.is_empty());
        temporary
            .persist(root.join("lidar/tiles/ready.laz"))
            .unwrap();
        assert_eq!(scan(&directories, now_secs()).0.len(), 1);
    }
}
