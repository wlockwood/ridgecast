//! Background maintenance worker, its job queue and the public control surface.

use super::directories::{CacheDirectories, CacheUsage};
use super::eviction::{
    CachedFile, clear_categories, compact_files, enforce_budgets, scan, summarize, trim,
};
use super::index;
use super::mutation::note_land_cover_crop_changed;
use super::policy::{BYTES_PER_MB, CacheBudgets, CacheCategory};
use lru::LruCache;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
pub(super) struct State {
    pub(super) index: std::sync::Arc<index::FileIndex>,
    index_loaded: bool,
    retired_indices: Vec<std::sync::Arc<index::FileIndex>>,
    directories: CacheDirectories,
    pub(super) budgets: CacheBudgets,
    usage: Option<CacheUsage>,
    pending: Pending,
    running: bool,
    worker_started: bool,
    last_report: Option<String>,
}

pub(super) struct Service {
    pub(super) state: Mutex<State>,
    wake: Condvar,
}

pub(super) static SERVICE: LazyLock<Service> = LazyLock::new(|| Service {
    state: Mutex::new(State::default()),
    wake: Condvar::new(),
});

/// Cache files used this session, path to unix seconds.
pub(super) static RECENT_USE: LazyLock<Mutex<LruCache<PathBuf, u64>>> = LazyLock::new(|| {
    Mutex::new(LruCache::new(
        NonZeroUsize::new(RECENT_USE_CAPACITY).expect("recent-use capacity is non-zero"),
    ))
});

static BYTES_SINCE_SWEEP: AtomicU64 = AtomicU64::new(0);

pub(super) fn now_secs() -> u64 {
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

/// Used under the same process-wide guard as LiDAR root activation.
#[cfg(test)]
pub(crate) fn test_configuration() -> (CacheDirectories, CacheBudgets) {
    let state = SERVICE.state.lock().unwrap();
    (state.directories.clone(), state.budgets)
}

pub(super) fn local_index() -> std::sync::Arc<index::FileIndex> {
    SERVICE.state.lock().unwrap().index.clone()
}

/// Publish an exact final file size after atomic rename. This only updates memory;
/// persistence and any reconciliation happen on the maintenance thread.
pub fn note_file_written(path: &Path, bytes: u64) {
    note_land_cover_crop_changed(path);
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
    note_land_cover_crop_changed(path);
    local_index().remove(path);
    submit(|pending| pending.flush_index = true);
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

static OFFLINE_TILE_REVISIONS: [AtomicU64; CacheCategory::COUNT] =
    [const { AtomicU64::new(0) }; CacheCategory::COUNT];

pub(super) fn advance_generation(category: CacheCategory) {
    OFFLINE_TILE_REVISIONS[category.index()].fetch_add(1, Ordering::Release);
}

/// Publication and eviction counter. Comparing this never touches the filesystem.
pub fn content_revision(category: CacheCategory) -> u64 {
    OFFLINE_TILE_REVISIONS[category.index()].load(Ordering::Acquire)
}

pub(crate) fn offline_tile_revisions() -> [u64; 2] {
    [CacheCategory::Terrain, CacheCategory::LandCover].map(content_revision)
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

pub(super) fn forget_recent_use(path: &Path) {
    RECENT_USE.lock().unwrap().pop(path);
}

pub(super) fn is_temporary(path: &Path) -> bool {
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
pub(super) fn worker() {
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
