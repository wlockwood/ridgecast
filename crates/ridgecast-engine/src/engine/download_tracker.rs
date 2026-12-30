use crate::engine::terrain::RasterBounds;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

// Logical-task cancellation. A worker scopes itself with `with_task_cancellation`, which gives
// it a numeric id in `TASK_CANCEL_FLAGS` (held weakly, so a dropped job cancels its downloads).
// Id 0 means "no task". A registration is live while its flag holds the expected value.
// The id is thread-local, so Rayon workers must capture the ordinary task flag first.
type TaskCancelRegistration = (std::sync::Weak<AtomicU64>, u64);
static TASK_CANCEL_FLAGS: LazyLock<Mutex<HashMap<u64, TaskCancelRegistration>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_TASK_CANCEL: AtomicU64 = AtomicU64::new(1);
thread_local! {static CURRENT_TASK_CANCEL:std::cell::Cell<u64>=const {std::cell::Cell::new(0)};}
thread_local! {
    static CURRENT_DOWNLOAD_GENERATION: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static CACHED_DOWNLOADS_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Calculations consume prepared inputs. A cache miss must remain a miss,
/// rather than parking a CPU worker on a paused or newly discovered download.
pub fn with_cached_downloads_only<R>(operation: impl FnOnce() -> R) -> R {
    let previous = CACHED_DOWNLOADS_ONLY.with(|current| current.replace(true));
    struct Guard(bool);
    impl Drop for Guard {
        fn drop(&mut self) {
            CACHED_DOWNLOADS_ONLY.with(|current| current.set(self.0));
        }
    }
    let _guard = Guard(previous);
    operation()
}

/// Keep every acquisition belonging to a calculation in the generation it
/// started with. Cancel All must also refuse its later, not-yet-started tiles.
pub fn with_download_generation<R>(generation: u64, operation: impl FnOnce() -> R) -> R {
    let previous = CURRENT_DOWNLOAD_GENERATION.with(|current| current.replace(Some(generation)));
    struct Guard(Option<u64>);
    impl Drop for Guard {
        fn drop(&mut self) {
            CURRENT_DOWNLOAD_GENERATION.with(|current| current.set(self.0));
        }
    }
    let _guard = Guard(previous);
    operation()
}
fn registered_task_active((flag, expected): &TaskCancelRegistration) -> bool {
    flag.upgrade()
        .is_some_and(|flag| flag.load(Ordering::Relaxed) == *expected)
}

/// True for "no task" (id 0) or a task whose flag is still at its registered value.
fn task_active(id: u64) -> bool {
    id == 0
        || TASK_CANCEL_FLAGS
            .lock()
            .ok()
            .is_some_and(|flags| flags.get(&id).is_some_and(registered_task_active))
}

/// Capture a logical cancellation flag before entering a parallel CPU worker.
/// `None` when there is no binding that can be carried as an ordinary 1-active flag.
pub(crate) fn current_task_cancellation() -> Option<std::sync::Arc<AtomicU64>> {
    let id = CURRENT_TASK_CANCEL.with(|current| current.get());
    let flags = TASK_CANCEL_FLAGS.lock().ok()?;
    let (flag, expected) = flags.get(&id)?;
    if *expected == 1 { flag.upgrade() } else { None }
}
/// Whether the calling thread's task (if any) has not been canceled.
pub fn current_task_active() -> bool {
    task_active(CURRENT_TASK_CANCEL.with(|current| current.get()))
}
#[cfg(test)]
pub(crate) fn with_captured_task_cancellation<R>(
    flag: Option<std::sync::Arc<AtomicU64>>,
    operation: impl FnOnce() -> R,
) -> R {
    match flag {
        Some(flag) => with_task_cancellation(flag, operation),
        None => operation(),
    }
}
/// Scope one worker's logical downloads to its own cancellation flag. Unrelated transfers retain their tickets.
/// The task is live while `flag` holds 1; any other value cancels the downloads started inside
/// `operation`. Nesting restores the outer task on exit.
pub fn with_task_cancellation<R>(
    flag: std::sync::Arc<AtomicU64>,
    operation: impl FnOnce() -> R,
) -> R {
    with_task_cancellation_at_version(flag, 1, operation)
}

/// Scope downloads to a calculation's existing generation flag.
pub(crate) fn with_task_cancellation_at_version<R>(
    flag: std::sync::Arc<AtomicU64>,
    expected: u64,
    operation: impl FnOnce() -> R,
) -> R {
    let id = NEXT_TASK_CANCEL.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut flags) = TASK_CANCEL_FLAGS.lock() {
        flags.insert(id, (std::sync::Arc::downgrade(&flag), expected));
    }
    let previous = CURRENT_TASK_CANCEL.with(|current| current.replace(id));
    struct Guard {
        previous: u64,
        id: u64,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            CURRENT_TASK_CANCEL.with(|current| current.set(self.previous));
            if let Ok(mut flags) = TASK_CANCEL_FLAGS.lock() {
                flags.remove(&self.id);
            }
        }
    }
    let _guard = Guard { previous, id };
    operation()
}
/// Per-download state shown in the Downloads window. Pausing or going offline moves every
/// non-failed entry to `Paused`; `Failed` entries survive Cancel All so they can be retried.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DownloadStatus {
    Running,
    Paused,
    Failed,
}

/// Why a download was started, recorded when it registers (see `with_download_trigger`).
/// Defaults to `OnDemand` when no scope sets one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadTrigger {
    AutomaticNodePrefetch,
    UserRequestedArea,
    UserRequestedLandCover,
    OnDemand,
    PropagationCalculation,
    SiteFinder,
    MapWater,
    SiteFinderWater,
    OfflineWaterPreparation,
    Retry,
    FccAmateur,
    CensusGeocoder,
    /// LiDAR catalog lookups and EPT point-cloud fetches behind a DSM surface.
    LidarSurface,
    /// LiDAR point-cloud fetches for a link corridor.
    LidarLinkCorridor,
    /// LiDAR point-cloud fetches for a node proximity clutter blob.
    LidarProximityBlob,
    /// Population raster requests tracked independently of terrain and clutter.
    PopulationData,
}

impl DownloadTrigger {
    pub fn label(&self) -> &str {
        match self {
            Self::AutomaticNodePrefetch => "Automatic prefetch near nodes / coverage area",
            Self::UserRequestedArea => "User requested visible terrain",
            Self::UserRequestedLandCover => "User requested visible land cover",
            Self::OnDemand => "On-demand terrain or land-cover request",
            Self::PropagationCalculation => "Terrain needed by a propagation calculation",
            Self::SiteFinder => "Site finder terrain analysis",
            Self::MapWater => "Terrain map water layer",
            Self::SiteFinderWater => "Site Finder water data",
            Self::OfflineWaterPreparation => "Offline data preparation",
            Self::Retry => "User retried a failed download",
            Self::FccAmateur => "FCC amateur license database refresh",
            Self::CensusGeocoder => "Census batch geocoding for amateur licenses",
            Self::LidarSurface => "LiDAR surface clutter for propagation",
            Self::LidarLinkCorridor => "LiDAR surface for link corridor",
            Self::LidarProximityBlob => "LiDAR surface for proximity blob",
            Self::PopulationData => "Population raster download",
        }
    }
}

/// What a download is being fetched for, in terms the user can act on.
///
/// The Downloads window renders this as the "Triggered by" line *and* uses it
/// to decide what "Show on map" should frame, so it carries node identities
/// rather than a finished sentence. A download with no context is ground
/// requested for its own sake, and its own extent is all there is to say.
#[derive(Clone, Debug, PartialEq)]
pub enum DownloadContext {
    /// Ground one node needs for its own coverage.
    NodeCoverage {
        node: crate::graph::models::NodeId,
        name: String,
    },
    /// Ground one node needs for its proximity clutter blob.
    ProximityBlob {
        node: crate::graph::models::NodeId,
        name: String,
    },
    /// Ground the corridor between two nodes needs.
    LinkCorridor {
        a: crate::graph::models::NodeId,
        b: crate::graph::models::NodeId,
        a_name: String,
        b_name: String,
    },
}

impl DownloadContext {
    pub fn node_coverage(node: &crate::graph::models::ResolvedNodeProfile) -> Self {
        Self::NodeCoverage {
            node: node.id,
            name: node.name.clone(),
        }
    }

    pub fn proximity_blob(node: &crate::graph::models::ResolvedNodeProfile) -> Self {
        Self::ProximityBlob {
            node: node.id,
            name: node.name.clone(),
        }
    }

    pub fn link_corridor(
        a: &crate::graph::models::ResolvedNodeProfile,
        b: &crate::graph::models::ResolvedNodeProfile,
    ) -> Self {
        Self::LinkCorridor {
            a: a.id,
            b: b.id,
            a_name: a.name.clone(),
            b_name: b.name.clone(),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::NodeCoverage { name, .. } => format!("coverage for {name}"),
            Self::ProximityBlob { name, .. } => format!("proximity blob for {name}"),
            Self::LinkCorridor { a_name, b_name, .. } => {
                format!("link corridor for {a_name} <-> {b_name}")
            }
        }
    }
}

thread_local! {
    static CURRENT_TRIGGER: RefCell<DownloadTrigger> =
        const { RefCell::new(DownloadTrigger::OnDemand) };
    static CURRENT_REQUEST_CONTEXT: RefCell<Option<DownloadContext>> = const { RefCell::new(None) };
}

/// Run `f` while attributing any downloads it starts to `trigger`. The scope is thread-local:
/// work handed to another thread needs `current_download_policy` / `with_download_policy`.
pub fn with_download_trigger<R>(trigger: DownloadTrigger, f: impl FnOnce() -> R) -> R {
    let _guard = set_download_trigger(trigger);
    f()
}

/// Restores the previous trigger on drop; scopes nest.
pub struct DownloadTriggerGuard {
    previous: Option<DownloadTrigger>,
}

pub fn set_download_trigger(trigger: DownloadTrigger) -> DownloadTriggerGuard {
    let previous = CURRENT_TRIGGER.with(|current| current.replace(trigger));
    DownloadTriggerGuard {
        previous: Some(previous),
    }
}

impl Drop for DownloadTriggerGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            CURRENT_TRIGGER.with(|current| {
                current.replace(previous);
            });
        }
    }
}

pub fn current_trigger() -> DownloadTrigger {
    CURRENT_TRIGGER.with(|current| *current.borrow())
}

/// Runs `f` while attributing any downloads it starts to `request_context`.
#[cfg(test)]
pub fn with_download_context<R>(request_context: DownloadContext, f: impl FnOnce() -> R) -> R {
    let _guard = set_download_context(request_context);
    f()
}

/// Restores the previous request context on drop; scopes nest.
pub struct DownloadContextGuard {
    previous: Option<Option<DownloadContext>>,
}

pub fn set_download_context(request_context: DownloadContext) -> DownloadContextGuard {
    let previous = CURRENT_REQUEST_CONTEXT.with(|current| current.replace(Some(request_context)));
    DownloadContextGuard {
        previous: Some(previous),
    }
}

impl Drop for DownloadContextGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            CURRENT_REQUEST_CONTEXT.with(|current| {
                current.replace(previous);
            });
        }
    }
}

pub fn current_request_context() -> Option<DownloadContext> {
    CURRENT_REQUEST_CONTEXT.with(|current| current.borrow().clone())
}

/// Explicitly carry thread-local acquisition rules into Rayon workers.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DownloadPolicy {
    pub generation: Option<u64>,
    pub cached_only: bool,
    pub trigger: DownloadTrigger,
}

/// Snapshot of the calling thread's acquisition rules, to hand to `with_download_policy` on a
/// worker thread.
pub(crate) fn current_download_policy() -> DownloadPolicy {
    DownloadPolicy {
        generation: CURRENT_DOWNLOAD_GENERATION.with(|current| current.get()),
        cached_only: CACHED_DOWNLOADS_ONLY.with(|current| current.get()),
        trigger: current_trigger(),
    }
}

/// Installs `policy` on this thread for the duration of `operation`, then restores what was
/// there. The request context and task cancellation are not part of the policy.
pub(crate) fn with_download_policy<R>(policy: DownloadPolicy, operation: impl FnOnce() -> R) -> R {
    let previous = current_download_policy();
    CURRENT_DOWNLOAD_GENERATION.with(|current| current.set(policy.generation));
    CACHED_DOWNLOADS_ONLY.with(|current| current.set(policy.cached_only));
    CURRENT_TRIGGER.with(|current| current.replace(policy.trigger));
    struct Guard(DownloadPolicy);
    impl Drop for Guard {
        fn drop(&mut self) {
            CURRENT_DOWNLOAD_GENERATION.with(|current| current.set(self.0.generation));
            CACHED_DOWNLOADS_ONLY.with(|current| current.set(self.0.cached_only));
            CURRENT_TRIGGER.with(|current| current.replace(self.0.trigger));
        }
    }
    let _guard = Guard(previous);
    operation()
}

/// Global transfer switch. `Paused` makes running transfers wait and new ones queue; `Offline`
/// also refuses to start new transfers at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadControlState {
    Running,
    Paused,
    Offline,
}

impl DownloadControlState {
    fn as_u8(self) -> u8 {
        match self {
            Self::Running => 0,
            Self::Paused => 1,
            Self::Offline => 2,
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Paused,
            2 => Self::Offline,
            _ => Self::Running,
        }
    }
}

struct DownloadControl {
    state: DownloadControlState,
    /// Bumped by Cancel All; tickets and queued work from an earlier generation are refused.
    generation: u64,
}

struct DownloadGate {
    control: Mutex<DownloadControl>,
    /// Lock-free mirrors of the fields inside `control`, always published
    /// while the mutex is held.
    ///
    /// The queries alone (`state`, `generation`, `is_generation_current`) sit
    /// on per-frame and per-tile paths: the map asks whether downloads are
    /// blocked once for every basemap tile it draws. Answering those from the
    /// mutex puts the UI thread in line behind every download worker parked in
    /// `checkpoint`, which is what makes a busy transfer freeze the window.
    /// Only the blocking waits need the real lock.
    state_snapshot: AtomicU8,
    generation_snapshot: AtomicU64,
    cvar: Condvar,
}

impl DownloadGate {
    /// Nonblocking admission check for callers with their own cancelable wait loop. Contended
    /// locks report `Wait` rather than blocking, so this is safe on latency-sensitive threads.
    /// `started` distinguishes a transfer already under way (waits through offline) from a new
    /// one (refused while offline).
    fn poll(&self, generation: u64, started: bool, task_id: u64) -> DownloadAdmission {
        if self.generation() != generation {
            return DownloadAdmission::Canceled;
        }
        if task_id != 0 {
            let flags = match TASK_CANCEL_FLAGS.try_lock() {
                Ok(flags) => flags,
                Err(std::sync::TryLockError::WouldBlock) => return DownloadAdmission::Wait,
                Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            };
            if !flags.get(&task_id).is_some_and(registered_task_active) {
                return DownloadAdmission::Canceled;
            }
        }
        let control = match self.control.try_lock() {
            Ok(control) => control,
            Err(std::sync::TryLockError::WouldBlock) => return DownloadAdmission::Wait,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        };
        if control.generation != generation {
            return DownloadAdmission::Canceled;
        }
        match control.state {
            DownloadControlState::Running => DownloadAdmission::Ready(DownloadTicket {
                generation,
                task_id,
            }),
            DownloadControlState::Offline if !started => DownloadAdmission::Offline,
            DownloadControlState::Paused | DownloadControlState::Offline => DownloadAdmission::Wait,
        }
    }

    fn new() -> Self {
        Self {
            control: Mutex::new(DownloadControl {
                state: DownloadControlState::Running,
                generation: 0,
            }),
            state_snapshot: AtomicU8::new(DownloadControlState::Running.as_u8()),
            generation_snapshot: AtomicU64::new(0),
            cvar: Condvar::new(),
        }
    }

    /// Blocks while paused. `None` means do not download: cached-only scope, canceled
    /// task or generation, or offline. Uses the scoped generation if one is set, otherwise
    /// the current one.
    fn begin(&self) -> Option<DownloadTicket> {
        let generation = CURRENT_DOWNLOAD_GENERATION
            .with(|current| current.get())
            .unwrap_or_else(|| self.generation());
        self.begin_for_generation(generation)
    }

    fn begin_for_generation(&self, generation: u64) -> Option<DownloadTicket> {
        self.begin_for_generation_cancellable(generation, &|| false)
    }

    fn begin_for_generation_cancellable(
        &self,
        generation: u64,
        canceled: &dyn Fn() -> bool,
    ) -> Option<DownloadTicket> {
        if CACHED_DOWNLOADS_ONLY.with(|current| current.get()) {
            return None;
        }
        let task_id = CURRENT_TASK_CANCEL.with(|current| current.get());
        let mut control = self.control.lock().unwrap();
        loop {
            if canceled() || !task_active(task_id) || control.generation != generation {
                return None;
            }
            match control.state {
                DownloadControlState::Running => {
                    return Some(DownloadTicket {
                        generation,
                        task_id,
                    });
                }
                DownloadControlState::Paused => {
                    control = self
                        .cvar
                        .wait_timeout(control, Duration::from_millis(100))
                        .unwrap()
                        .0;
                }
                DownloadControlState::Offline => return None,
            }
        }
    }

    /// Blocks while paused or offline (re-checking every 100 ms as a backstop for missed
    /// notifications). False once the ticket's task or generation is canceled.
    fn checkpoint(&self, ticket: DownloadTicket) -> bool {
        self.checkpoint_cancellable(ticket, &|| false)
    }

    fn checkpoint_cancellable(&self, ticket: DownloadTicket, canceled: &dyn Fn() -> bool) -> bool {
        let mut control = self.control.lock().unwrap();
        loop {
            if canceled() || !task_active(ticket.task_id) || control.generation != ticket.generation
            {
                return false;
            }
            match control.state {
                DownloadControlState::Running => return true,
                DownloadControlState::Paused | DownloadControlState::Offline => {
                    control = self
                        .cvar
                        .wait_timeout(control, Duration::from_millis(100))
                        .unwrap()
                        .0;
                }
            }
        }
    }

    fn state(&self) -> DownloadControlState {
        DownloadControlState::from_u8(self.state_snapshot.load(Ordering::Relaxed))
    }

    fn generation(&self) -> u64 {
        self.generation_snapshot.load(Ordering::Relaxed)
    }

    fn is_generation_current(&self, generation: u64) -> bool {
        self.generation() == generation
    }

    /// Applies `mutate` under the lock and republishes the mirrors, so a
    /// lock-free reader can never observe a state the mutex has moved past.
    fn update(&self, mutate: impl FnOnce(&mut DownloadControl)) {
        let mut control = self.control.lock().unwrap();
        mutate(&mut control);
        self.state_snapshot
            .store(control.state.as_u8(), Ordering::Relaxed);
        self.generation_snapshot
            .store(control.generation, Ordering::Relaxed);
        self.cvar.notify_all();
    }

    fn pause(&self) {
        self.update(|control| {
            if control.state == DownloadControlState::Running {
                control.state = DownloadControlState::Paused;
            }
        });
    }

    fn resume(&self) {
        self.update(|control| control.state = DownloadControlState::Running);
    }

    fn set_offline(&self, offline: bool) {
        self.update(|control| {
            control.state = if offline {
                DownloadControlState::Offline
            } else {
                DownloadControlState::Running
            };
        });
    }

    /// Invalidates every outstanding ticket and queued generation without touching the
    /// pause/offline state.
    fn cancel(&self) {
        self.update(|control| control.generation = control.generation.wrapping_add(1));
    }
}

static DOWNLOAD_CONTROL: LazyLock<DownloadGate> = LazyLock::new(DownloadGate::new);

/// A cancellation token for one logical download. Existing tickets wait while
/// paused/offline; offline mode refuses to issue tickets to future downloads.
#[derive(Clone, Copy, Debug)]
pub struct DownloadTicket {
    generation: u64,
    task_id: u64,
}

/// Nonblocking admission for a caller that supplies its own cancelable wait.
#[derive(Clone, Copy, Debug)]
pub enum DownloadAdmission {
    Ready(DownloadTicket),
    Wait,
    Offline,
    Canceled,
}

/// Nonblocking form of `begin_download_for_generation`; see `DownloadGate::poll`.
pub fn poll_download_start(generation: u64) -> DownloadAdmission {
    DOWNLOAD_CONTROL.poll(
        generation,
        false,
        CURRENT_TASK_CANCEL.with(|current| current.get()),
    )
}

/// Nonblocking form of `checkpoint` for a transfer already under way.
pub(crate) fn poll_download_checkpoint(ticket: DownloadTicket) -> DownloadAdmission {
    DOWNLOAD_CONTROL.poll(ticket.generation, true, ticket.task_id)
}

impl DownloadTicket {
    pub(crate) fn generation(self) -> u64 {
        self.generation
    }
}

/// Asks permission to start a download, blocking while paused. `None` when the download must
/// not happen (offline, canceled, or inside `with_cached_downloads_only`), so callers treat it
/// as a cache miss. Do not call on the UI thread.
pub fn begin_download() -> Option<DownloadTicket> {
    DOWNLOAD_CONTROL.begin()
}

pub(crate) fn begin_download_cancellable(canceled: &dyn Fn() -> bool) -> Option<DownloadTicket> {
    DOWNLOAD_CONTROL.begin_for_generation_cancellable(current_download_generation(), canceled)
}

/// Begins work only if `generation` is still current. This closes the race
/// between a caller observing Cancel All and starting a follow-on batch under
/// the newly current generation.
pub fn begin_download_for_generation(generation: u64) -> Option<DownloadTicket> {
    DOWNLOAD_CONTROL.begin_for_generation(generation)
}

/// Reserves a tracker row for a queue. Each transfer still needs admission
/// before making a request, so the queue can be visible while paused.
pub(crate) fn queued_download_ticket(generation: u64) -> Option<DownloadTicket> {
    let task_id = CURRENT_TASK_CANCEL.with(|current| current.get());
    (!current_download_policy().cached_only
        && task_active(task_id)
        && is_cancel_generation_current(generation)
        && control_state() != DownloadControlState::Offline)
        .then_some(DownloadTicket {
            generation,
            task_id,
        })
}

/// Wait at a safe checkpoint. Returns false when Cancel All invalidated the
/// ticket; otherwise returns once downloads are allowed to continue.
pub fn checkpoint(ticket: DownloadTicket) -> bool {
    DOWNLOAD_CONTROL.checkpoint(ticket)
}

pub(crate) fn checkpoint_cancellable(ticket: DownloadTicket, canceled: &dyn Fn() -> bool) -> bool {
    DOWNLOAD_CONTROL.checkpoint_cancellable(ticket, canceled)
}

/// Lock-free; cheap enough to call per frame or per map tile.
pub fn control_state() -> DownloadControlState {
    DOWNLOAD_CONTROL.state()
}

/// The current Cancel All generation; `cancel_all` is the action that advances it.
/// Capture it when queuing work and compare with `is_cancel_generation_current` before starting.
pub fn cancel_all_generation() -> u64 {
    DOWNLOAD_CONTROL.generation()
}

/// Preserve the acquisition generation scoped by the preparation worker.
/// A follow-on builder must not recapture a newer generation after Cancel All.
pub fn current_download_generation() -> u64 {
    CURRENT_DOWNLOAD_GENERATION
        .with(|current| current.get())
        .unwrap_or_else(cancel_all_generation)
}

pub fn is_cancel_generation_current(generation: u64) -> bool {
    DOWNLOAD_CONTROL.is_generation_current(generation)
}

pub fn pause_all() {
    DOWNLOAD_CONTROL.pause();
    set_in_progress_status(DownloadStatus::Paused);
}

pub fn resume_all() {
    DOWNLOAD_CONTROL.resume();
    set_in_progress_status(DownloadStatus::Running);
}

pub fn set_offline(offline: bool) {
    DOWNLOAD_CONTROL.set_offline(offline);
    set_in_progress_status(if offline {
        DownloadStatus::Paused
    } else {
        DownloadStatus::Running
    });
}

/// An offline fixture must share the same lock as native-surface/catalog and
/// download-control tests. Restore state while that lock is still held, also
/// when an assertion unwinds the fixture.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub struct TestOfflineScope {
    previous: DownloadControlState,
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(any(test, feature = "test-support"))]
impl TestOfflineScope {
    pub fn new() -> Self {
        let guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous = control_state();
        set_offline(true);
        Self {
            previous,
            _guard: guard,
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Default for TestOfflineScope {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for TestOfflineScope {
    fn drop(&mut self) {
        set_offline(self.previous == DownloadControlState::Offline);
        if self.previous == DownloadControlState::Paused {
            pause_all();
        }
    }
}

/// Cancels all outstanding and queued downloads and drops their tracker rows, keeping failed
/// ones so the user can still see and retry them. Does not change pause/offline.
pub fn cancel_all() {
    DOWNLOAD_CONTROL.cancel();

    DOWNLOAD_TRACKER
        .write()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|_, download| download.status == DownloadStatus::Failed);
}

/// Mirrors a global pause/resume onto every tracked download that has not failed.
fn set_in_progress_status(status: DownloadStatus) {
    for download in DOWNLOAD_TRACKER
        .write()
        .unwrap_or_else(|error| error.into_inner())
        .values_mut()
    {
        if download.status != DownloadStatus::Failed {
            download.status = status;
        }
    }
}

/// One row of the Downloads window. `bytes_downloaded` is exact; the rate fields are smoothed
/// estimates maintained by `update_download_progress`.
#[derive(Clone, Debug)]
pub struct ActiveDownload {
    pub id: String,
    pub download_type: String,
    pub trigger: DownloadTrigger,
    pub request_context: Option<DownloadContext>,
    pub bounds: RasterBounds,
    pub resolution: String,
    pub bytes_downloaded: usize,
    pub total_bytes: Option<usize>,
    pub start_time: Instant,
    pub status: DownloadStatus,
    pub uri: Option<String>,
    pub last_update_time: Instant,
    pub last_bytes_downloaded: usize,
    /// Smoothed transfer rate in bytes per second; 0 until the first sample.
    pub current_rate_bps: f64,
    /// Latest worker activity, including local processing and provider waits.
    pub activity: Option<String>,
    pub work: Option<DownloadWork>,
    pub recovery: DownloadRecovery,
    pub failure_detail: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct DownloadWork {
    pub completed_label: &'static str,
    pub ready: usize,
    pub unavailable: usize,
    pub total: usize,
}

impl DownloadWork {
    pub fn pending(self) -> usize {
        self.total.saturating_sub(self.ready + self.unavailable)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadRecovery {
    Terrain(&'static str),
    LandCover,
    Amateur,
    Population,
    Water,
    Lidar,
    OriginalWorkflow,
}

impl DownloadRecovery {
    fn for_type(download_type: &str) -> Self {
        match download_type {
            "3DEP" => Self::Terrain("3DEP"),
            "3DEP-10m" => Self::Terrain("3DEP-10m"),
            "GEDTM-30" => Self::Terrain("GEDTM-30"),
            "GLO-30" => Self::Terrain("GLO-30"),
            "SRTM" => Self::Terrain("SRTM"),
            "LandCover" => Self::LandCover,
            "FCC amateur license database" => Self::Amateur,
            "Population" => Self::Population,
            "Regional vector water" => Self::Water,
            name if name.starts_with("LiDAR") => Self::Lidar,
            _ => Self::OriginalWorkflow,
        }
    }

    pub fn supports_direct_retry(self) -> bool {
        matches!(self, Self::Terrain(_) | Self::LandCover)
    }

    pub fn enabled(self, config: &crate::engine::terrain::TerrainManagerConfig) -> bool {
        match self {
            Self::Terrain("3DEP") => config.enable_3dep,
            Self::Terrain("3DEP-10m") => config.enable_3dep_s3_mirror,
            Self::Terrain("GEDTM-30") => config.enable_gedtm30,
            Self::Terrain("GLO-30") => config.enable_glo30,
            Self::Terrain("SRTM") => config.enable_legacy_skadi_fallback,
            Self::LandCover => true,
            _ => false,
        }
    }
}

#[cfg(test)]
#[test]
fn direct_retry_is_available_only_for_terrain_and_nlcd() {
    for source in [
        "3DEP",
        "3DEP-10m",
        "GEDTM-30",
        "GLO-30",
        "SRTM",
        "LandCover",
    ] {
        assert!(DownloadRecovery::for_type(source).supports_direct_retry());
    }
    for source in [
        "FCC amateur license database",
        "Population",
        "Regional vector water",
        "LiDAR point cloud",
    ] {
        assert!(!DownloadRecovery::for_type(source).supports_direct_retry());
    }
}

impl ActiveDownload {
    /// Transfer rate in MiB/s. 0 when not running or when no
    /// progress arrived for 1.5 s, so a stalled transfer does not show a stale speed.
    pub fn rate_mib_per_s(&self) -> f64 {
        if self.status != DownloadStatus::Running {
            return 0.0;
        }
        let elapsed_since_update = self.last_update_time.elapsed().as_secs_f64();
        if elapsed_since_update > 1.5 {
            return 0.0;
        }
        let bps = if self.current_rate_bps > 0.0 {
            self.current_rate_bps
        } else {
            let total_elapsed = self.start_time.elapsed().as_secs_f64();
            if total_elapsed > 0.05 && self.bytes_downloaded > 0 {
                self.bytes_downloaded as f64 / total_elapsed
            } else {
                0.0
            }
        };
        bps / (1024.0 * 1024.0)
    }

    /// Time remaining at the average rate since the download started. `None` when failed, too
    /// early to estimate, or the total size is unknown.
    pub fn eta(&self) -> Option<std::time::Duration> {
        if self.status == DownloadStatus::Failed {
            return None;
        }
        let elapsed = self.start_time.elapsed().as_secs_f64();
        if elapsed > 0.5 && self.bytes_downloaded > 0 {
            let speed = self.bytes_downloaded as f64 / elapsed;
            if let Some(total) = self.total_bytes
                && total >= self.bytes_downloaded
            {
                let remaining = total - self.bytes_downloaded;
                return Some(std::time::Duration::from_secs_f64(remaining as f64 / speed));
            }
        }
        None
    }

    pub fn upper_left_point(&self) -> (f64, f64) {
        // Upper left is (north, west)
        (self.bounds.north, self.bounds.west)
    }

    /// Fraction in 0..=1, or `None` when failed or the total size is unknown.
    pub fn percent_complete(&self) -> Option<f32> {
        if self.status == DownloadStatus::Failed {
            return None;
        }
        if let Some(work) = self.work {
            return Some(if work.total > 0 {
                1.0 - work.pending() as f32 / work.total as f32
            } else {
                1.0
            });
        }
        self.total_bytes.map(|total| {
            if total > 0 {
                (self.bytes_downloaded as f32 / total as f32).clamp(0.0, 1.0)
            } else {
                1.0
            }
        })
    }
}

/// Process-wide table of in-flight and failed downloads, read by the UI every frame. Writers
/// should hold the lock briefly; poisoning is ignored since the data is display-only.
pub static DOWNLOAD_TRACKER: LazyLock<RwLock<HashMap<String, ActiveDownload>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Adds a row for a transfer, stamping it with the calling thread's trigger and request
/// context. It starts `Paused` if downloads are currently paused or offline.
pub fn register_download(
    id: String,
    download_type: String,
    bounds: RasterBounds,
    resolution: String,
    total_bytes: Option<usize>,
    uri: Option<String>,
) {
    let mut tracker = DOWNLOAD_TRACKER
        .write()
        .unwrap_or_else(|error| error.into_inner());
    let now = Instant::now();
    let recovery = DownloadRecovery::for_type(&download_type);
    tracker.insert(
        id.clone(),
        ActiveDownload {
            id,
            download_type,
            trigger: current_trigger(),
            request_context: current_request_context(),
            bounds,
            resolution,
            bytes_downloaded: 0,
            total_bytes,
            start_time: now,
            status: match control_state() {
                DownloadControlState::Running => DownloadStatus::Running,
                DownloadControlState::Paused | DownloadControlState::Offline => {
                    DownloadStatus::Paused
                }
            },
            uri,
            last_update_time: now,
            last_bytes_downloaded: 0,
            current_rate_bps: 0.0,
            activity: None,
            work: None,
            recovery,
            failure_detail: None,
        },
    );
}

pub(crate) fn set_download_work(id: &str, work: Option<DownloadWork>) {
    let mut tracker = DOWNLOAD_TRACKER
        .write()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(download) = tracker.get_mut(id) {
        download.work = work;
    }
}

pub fn set_download_uri(id: &str, uri: impl Into<String>) {
    let mut tracker = DOWNLOAD_TRACKER
        .write()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(dl) = tracker.get_mut(id) {
        dl.uri = Some(uri.into());
    }
}

pub fn set_download_activity(id: &str, activity: String) {
    let mut tracker = DOWNLOAD_TRACKER
        .write()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(download) = tracker.get_mut(id) {
        download.activity = Some(activity);
    }
}

pub fn update_download_progress(id: &str, bytes_downloaded: usize) {
    let mut tracker = DOWNLOAD_TRACKER
        .write()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(dl) = tracker.get_mut(id) {
        let now = Instant::now();
        let elapsed = now.duration_since(dl.last_update_time).as_secs_f64();
        // Rate samples closer than 50 ms are too noisy; the byte count below still updates.
        if elapsed >= 0.05 {
            let delta_bytes = bytes_downloaded.saturating_sub(dl.last_bytes_downloaded) as f64;
            let instant_rate = delta_bytes / elapsed;
            // Exponential moving average weighted toward the newest sample.
            if dl.current_rate_bps == 0.0 {
                dl.current_rate_bps = instant_rate;
            } else {
                dl.current_rate_bps = dl.current_rate_bps * 0.4 + instant_rate * 0.6;
            }
            dl.last_bytes_downloaded = bytes_downloaded;
            dl.last_update_time = now;
        }
        dl.bytes_downloaded = bytes_downloaded;
    }
}

pub fn update_download_total_bytes(id: &str, total_bytes: usize) {
    let mut tracker = DOWNLOAD_TRACKER
        .write()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(dl) = tracker.get_mut(id) {
        dl.total_bytes = Some(total_bytes);
    }
}

/// Keeps the row visible as `Failed` instead of removing it, so it survives Cancel All and can be retried.
pub fn mark_download_failed(id: &str) {
    mark_download_failed_with_detail(id, "The provider did not complete the transfer.");
}

pub(crate) fn mark_download_failed_with_detail(id: &str, detail: impl Into<String>) {
    let mut tracker = DOWNLOAD_TRACKER
        .write()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(dl) = tracker.get_mut(id) {
        dl.status = DownloadStatus::Failed;
        dl.failure_detail = Some(detail.into());
    }
}

pub fn unregister_download(id: &str) {
    let mut tracker = DOWNLOAD_TRACKER
        .write()
        .unwrap_or_else(|error| error.into_inner());
    tracker.remove(id);
}

/// Snapshot clone of every tracked download, in arbitrary order.
pub fn get_active_downloads() -> Vec<ActiveDownload> {
    let tracker = DOWNLOAD_TRACKER
        .read()
        .unwrap_or_else(|error| error.into_inner());
    tracker.values().cloned().collect()
}

/// How often a download's read loop checks for pause/cancel and republishes
/// its byte count.
const REPORT_INTERVAL: Duration = Duration::from_millis(50);

/// Throttles the pause/cancel checkpoint and the progress publish inside a
/// download's read loop.
///
/// Both of those take process-wide locks, and `update_download_progress` takes
/// `DOWNLOAD_TRACKER` for *writing* while the UI reads it every frame. Called
/// per network chunk they run tens of thousands of times a second per worker,
/// which starves the UI thread's reader for the length of the transfer — the
/// window stops repainting whenever tiles are downloading. Reporting at 20 Hz
/// costs nothing and still lands a pause or cancel within a frame or two.
pub struct ProgressReporter {
    ticket: DownloadTicket,
    id: String,
    last_report: Instant,
}

impl ProgressReporter {
    pub fn new(ticket: DownloadTicket, id: impl Into<String>) -> Self {
        Self {
            ticket,
            id: id.into(),
            last_report: Instant::now(),
        }
    }

    /// Call after each chunk. Returns false when the download was canceled,
    /// and blocks while downloads are paused. Most calls do nothing.
    #[must_use]
    pub fn tick(&mut self, bytes_downloaded: usize) -> bool {
        self.tick_cancellable(bytes_downloaded, &|| false)
    }

    pub(crate) fn tick_cancellable(
        &mut self,
        bytes_downloaded: usize,
        canceled: &dyn Fn() -> bool,
    ) -> bool {
        if self.last_report.elapsed() < REPORT_INTERVAL {
            return true;
        }
        self.last_report = Instant::now();
        if !checkpoint_cancellable(self.ticket, canceled) {
            return false;
        }
        update_download_progress(&self.id, bytes_downloaded);
        true
    }

    /// Publish the final byte count, ignoring the interval, so a transfer that
    /// finishes between ticks still reads as complete.
    pub fn finish(self, bytes_downloaded: usize) {
        update_download_progress(&self.id, bytes_downloaded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn local_cancel_interrupts_paused_admission_and_checkpoint() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let gate = Arc::new(DownloadGate::new());
        let ticket = gate.begin().unwrap();
        gate.pause();
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        for admission in [true, false] {
            let gate = gate.clone();
            let cancel = cancel.clone();
            let tx = tx.clone();
            let ready_tx = ready_tx.clone();
            std::thread::spawn(move || {
                let reported = AtomicBool::new(false);
                let canceled = || {
                    if !reported.swap(true, Ordering::Relaxed) {
                        let _ = ready_tx.send(());
                    }
                    cancel.load(Ordering::Relaxed)
                };
                let stopped = if admission {
                    gate.begin_for_generation_cancellable(ticket.generation, &canceled)
                        .is_none()
                } else {
                    !gate.checkpoint_cancellable(ticket, &canceled)
                };
                tx.send(stopped).unwrap();
            });
        }
        ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        cancel.store(true, Ordering::Relaxed);
        assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap());
        assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap());
    }

    /// The map asks whether downloads are blocked once per basemap tile per
    /// frame. If that query takes the control mutex, the UI thread queues
    /// behind every download worker contending for it and the window stops
    /// repainting for the length of the transfer.
    #[test]
    fn control_state_queries_never_take_the_control_lock() {
        let gate = Arc::new(DownloadGate::new());
        gate.set_offline(true);
        gate.cancel();
        let expected_generation = gate.generation();

        let held = gate.control.lock().unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let reader_gate = gate.clone();
        let reader = std::thread::spawn(move || {
            tx.send((
                reader_gate.state(),
                reader_gate.generation(),
                reader_gate.is_generation_current(expected_generation),
            ))
            .unwrap();
        });

        let (state, generation, current) = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("state queries blocked on the control lock");
        assert_eq!(state, DownloadControlState::Offline);
        assert_eq!(generation, expected_generation);
        assert!(current);

        drop(held);
        reader.join().unwrap();
    }

    #[test]
    fn polling_admission_never_waits_for_a_control_lock_or_pause() {
        let gate = Arc::new(DownloadGate::new());
        let generation = gate.generation();
        let held = gate.control.lock().unwrap();
        let reader_gate = gate.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            sender.send(reader_gate.poll(generation, false, 0)).unwrap()
        });
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
            DownloadAdmission::Wait
        ));
        drop(held);
        reader.join().unwrap();
        let DownloadAdmission::Ready(ticket) = gate.poll(generation, false, 0) else {
            panic!("running admission")
        };
        gate.pause();
        assert!(matches!(
            gate.poll(generation, false, 0),
            DownloadAdmission::Wait
        ));
        gate.set_offline(true);
        assert!(matches!(
            gate.poll(generation, false, 0),
            DownloadAdmission::Offline
        ));
        assert!(matches!(
            gate.poll(ticket.generation(), true, ticket.task_id),
            DownloadAdmission::Wait
        ));
        gate.cancel();
        assert!(matches!(
            gate.poll(generation, false, 0),
            DownloadAdmission::Canceled
        ));
        assert!(matches!(
            gate.poll(ticket.generation(), true, ticket.task_id),
            DownloadAdmission::Canceled
        ));
    }

    /// Checkpointing and publishing progress per network chunk takes two
    /// process-wide locks tens of thousands of times a second, one of them for
    /// writing against a map the UI reads every frame.
    #[test]
    fn progress_reporting_is_rate_limited_between_chunks() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let id = format!("progress-throttle-test-{}", std::process::id());
        let ticket = begin_download().expect("a fresh gate issues tickets");
        register_download(
            id.clone(),
            "test".to_string(),
            RasterBounds {
                west: 0.0,
                south: 0.0,
                east: 1.0,
                north: 1.0,
            },
            "30m".to_string(),
            Some(1_000_000),
            Some("https://example.com/test.tif".to_string()),
        );

        let mut reporter = ProgressReporter::new(ticket, id.clone());
        // A burst of chunks well inside one report interval.
        for chunk in 1..=1_000 {
            assert!(reporter.tick(chunk * 64 * 1024));
        }

        let published = |id: &str| {
            get_active_downloads()
                .into_iter()
                .find(|download| download.id == id)
                .map(|download| download.bytes_downloaded)
        };
        assert_eq!(
            published(&id),
            Some(0),
            "a burst of chunks inside one interval must not write to the tracker"
        );

        reporter.finish(1_000 * 64 * 1024);
        assert_eq!(
            published(&id),
            Some(1_000 * 64 * 1024),
            "the final byte count must be published regardless of the interval"
        );

        unregister_download(&id);
    }

    #[test]
    fn pause_blocks_new_downloads_until_resume() {
        let gate = Arc::new(DownloadGate::new());
        gate.pause();
        assert_eq!(gate.state(), DownloadControlState::Paused);

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let worker_gate = gate.clone();
        let worker = std::thread::spawn(move || {
            ready_tx.send(()).unwrap();
            result_tx.send(worker_gate.begin().is_some()).unwrap();
        });

        ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(
            result_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "a paused gate allowed a new download to start"
        );

        gate.resume();
        assert_eq!(gate.state(), DownloadControlState::Running);
        assert!(
            result_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "resume did not release the waiting download"
        );
        worker.join().unwrap();
    }

    #[test]
    fn offline_refuses_new_downloads_and_holds_existing_ones() {
        let gate = Arc::new(DownloadGate::new());
        let active_ticket = gate.begin().unwrap();
        gate.set_offline(true);
        assert_eq!(gate.state(), DownloadControlState::Offline);
        assert!(
            gate.begin().is_none(),
            "offline mode issued a ticket to a future download"
        );

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let worker_gate = gate.clone();
        let worker = std::thread::spawn(move || {
            ready_tx.send(()).unwrap();
            result_tx
                .send(worker_gate.checkpoint(active_ticket))
                .unwrap();
        });

        ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(
            result_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "an existing download continued through offline mode"
        );

        gate.set_offline(false);
        assert_eq!(gate.state(), DownloadControlState::Running);
        assert!(
            result_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "leaving offline mode did not resume the existing download"
        );
        worker.join().unwrap();
    }

    #[test]
    fn cancel_invalidates_active_and_queued_downloads() {
        let gate = DownloadGate::new();
        let active_ticket = gate.begin().unwrap();
        let queued_generation = gate.generation();

        gate.pause();
        gate.cancel();

        assert!(
            !gate.checkpoint(active_ticket),
            "cancel did not invalidate an active download"
        );
        assert!(
            gate.begin_for_generation(queued_generation).is_none(),
            "cancel did not invalidate queued work from the prior generation"
        );
        assert!(
            !gate.is_generation_current(queued_generation),
            "cancel did not advance the queue generation"
        );

        // Cancel does not silently change the user's pause preference.
        assert_eq!(gate.state(), DownloadControlState::Paused);
        gate.resume();
        assert!(
            gate.begin().is_some(),
            "new work could not start after an explicit resume"
        );
    }

    #[test]
    fn download_trigger_scope_is_recorded_and_restored() {
        let bounds = RasterBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        };
        let scoped_id = "test-trigger-scoped";
        let restored_id = "test-trigger-restored";

        let context = DownloadContext::NodeCoverage {
            node: 5,
            name: "Ridge".to_string(),
        };

        with_download_context(context.clone(), || {
            with_download_trigger(DownloadTrigger::UserRequestedArea, || {
                register_download(
                    scoped_id.to_string(),
                    "test".to_string(),
                    bounds,
                    "test".to_string(),
                    None,
                    Some("https://example.com/scoped.tif".to_string()),
                );
            });
        });
        register_download(
            restored_id.to_string(),
            "test".to_string(),
            bounds,
            "test".to_string(),
            None,
            None,
        );

        let downloads = get_active_downloads();
        let scoped = downloads
            .iter()
            .find(|download| download.id == scoped_id)
            .expect("scoped download registered");
        assert_eq!(scoped.trigger, DownloadTrigger::UserRequestedArea);
        assert_eq!(scoped.request_context, Some(context));
        assert_eq!(
            scoped.request_context.as_ref().map(DownloadContext::label),
            Some("coverage for Ridge".to_string())
        );
        assert_eq!(
            scoped.uri.as_deref(),
            Some("https://example.com/scoped.tif")
        );

        let restored = downloads
            .iter()
            .find(|download| download.id == restored_id)
            .expect("restored download registered");
        assert_eq!(restored.trigger, DownloadTrigger::OnDemand);
        assert_eq!(restored.request_context, None);
        assert_eq!(restored.uri, None);

        unregister_download(scoped_id);
        unregister_download(restored_id);
    }

    #[test]
    fn lidar_trigger_and_context_distinction() {
        let node_a = 1;
        let node_b = 2;
        let blob_context = DownloadContext::ProximityBlob {
            node: node_a,
            name: "Site Alpha".to_string(),
        };
        let link_context = DownloadContext::LinkCorridor {
            a: node_a,
            b: node_b,
            a_name: "Site Alpha".to_string(),
            b_name: "Site Beta".to_string(),
        };

        assert_eq!(blob_context.label(), "proximity blob for Site Alpha");
        assert_eq!(
            link_context.label(),
            "link corridor for Site Alpha <-> Site Beta"
        );
        assert_eq!(
            DownloadTrigger::LidarLinkCorridor.label(),
            "LiDAR surface for link corridor"
        );
        assert_eq!(
            DownloadTrigger::LidarProximityBlob.label(),
            "LiDAR surface for proximity blob"
        );

        let dl_type_corridor = with_download_trigger(DownloadTrigger::LidarLinkCorridor, || {
            crate::engine::lidar::surface::lidar_download_type(None)
        });
        assert_eq!(dl_type_corridor, "LiDAR point cloud (link corridor)");

        let dl_type_blob = with_download_trigger(DownloadTrigger::LidarProximityBlob, || {
            crate::engine::lidar::surface::lidar_download_type(Some("prefetch"))
        });
        assert_eq!(dl_type_blob, "LiDAR point cloud (proximity blob prefetch)");

        let dl_type_context_corridor = with_download_context(link_context, || {
            crate::engine::lidar::surface::lidar_download_type(None)
        });
        assert_eq!(
            dl_type_context_corridor,
            "LiDAR point cloud (link corridor)"
        );

        let dl_type_context_blob = with_download_context(blob_context, || {
            crate::engine::lidar::surface::lidar_download_type(Some("batch"))
        });
        assert_eq!(
            dl_type_context_blob,
            "LiDAR point cloud (proximity blob batch)"
        );
    }

    #[test]
    fn download_rate_calculation_and_uri_updates() {
        let id = "test-download-rate";
        let bounds = RasterBounds {
            west: 0.0,
            south: 0.0,
            east: 1.0,
            north: 1.0,
        };
        register_download(
            id.to_string(),
            "test".to_string(),
            bounds,
            "10m".to_string(),
            Some(10_000_000),
            None,
        );

        set_download_uri(id, "https://example.com/data.bin");

        let downloads = get_active_downloads();
        let dl = downloads
            .iter()
            .find(|d| d.id == id)
            .expect("download found");
        assert_eq!(dl.uri.as_deref(), Some("https://example.com/data.bin"));

        update_download_progress(id, 1_048_576);

        let dl = get_active_downloads()
            .into_iter()
            .find(|d| d.id == id)
            .expect("download found");
        assert!(dl.rate_mib_per_s() >= 0.0);

        mark_download_failed(id);
        let dl = get_active_downloads()
            .into_iter()
            .find(|d| d.id == id)
            .expect("download found");
        assert_eq!(dl.rate_mib_per_s(), 0.0);

        unregister_download(id);
    }
}

#[cfg(test)]
mod task_cancel_tests {
    use super::*;

    /// Poll until admission settles, the way the async download worker does.
    ///
    /// [`DownloadGate::poll`] reports `Wait` whenever it cannot `try_lock` the
    /// task registry or the control mutex. That is not a property of the call
    /// under test: a sibling test's background worker polling the same
    /// process-wide gate at the same moment produces it, which made the
    /// assertions below fail roughly one run in eight. Production treats `Wait`
    /// as "retry shortly" rather than a failure — see the download worker in
    /// `engine::lidar::net` — so a test that wants the settled outcome has to
    /// do the same instead of panicking on a transient. Every other admission
    /// is returned unchanged, so a real `Offline` or `Canceled` still fails the
    /// assertion it was written for.
    fn settled(mut poll: impl FnMut() -> DownloadAdmission) -> DownloadAdmission {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match poll() {
                DownloadAdmission::Wait if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                settled => return settled,
            }
        }
    }

    #[test]
    fn effective_generation_inherits_nested_scopes_and_restores_them() {
        let _offline = TestOfflineScope::new();
        let generation = cancel_all_generation();
        let old = generation.wrapping_sub(1);
        assert_eq!(current_download_generation(), generation);
        with_download_generation(old, || {
            assert_eq!(current_download_generation(), old);
            with_download_generation(generation, || {
                assert_eq!(current_download_generation(), generation);
            });
            assert_eq!(current_download_generation(), old);
        });
        assert_eq!(current_download_generation(), generation);
    }
    #[test]
    fn rayon_surface_workers_inherit_and_restore_acquisition_rules() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let gate = DownloadGate::new();
        with_cached_downloads_only(|| {
            let policy = current_download_policy();
            assert!(pool.install(|| with_download_policy(policy, || gate.begin().is_none())));
        });
        assert!(pool.install(|| gate.begin().is_some()));
        with_download_generation(gate.generation(), || {
            let policy = current_download_policy();
            gate.cancel();
            assert!(pool.install(|| with_download_policy(policy, || gate.begin().is_none())));
        });
        assert!(pool.install(|| gate.begin().is_some()));
    }
    #[test]
    fn calculation_cannot_start_downloads_even_when_the_queue_is_paused() {
        let gate = DownloadGate::new();
        gate.pause();
        with_cached_downloads_only(|| {
            assert!(gate.begin().is_none());
            assert!(gate.begin_for_generation(gate.generation()).is_none());
        });
        gate.resume();
        assert!(
            gate.begin().is_some(),
            "the download worker can still acquire data"
        );
    }
    #[test]
    fn cancel_all_refuses_follow_on_work_from_the_same_calculation() {
        let gate = DownloadGate::new();
        let generation = gate.generation();
        with_download_generation(generation, || {
            assert!(gate.begin().is_some());
            gate.cancel();
            assert!(gate.begin().is_none());
        });
        assert!(
            gate.begin().is_some(),
            "a newly requested task can still download"
        );
    }
    #[test]
    fn joint_polling_preserves_originating_task_cancellation_across_threads() {
        let _offline = TestOfflineScope::new();
        set_offline(false);
        let flag = std::sync::Arc::new(AtomicU64::new(1));
        let generation = cancel_all_generation();
        let DownloadAdmission::Ready(unrelated) = settled(|| poll_download_start(generation))
        else {
            panic!("unrelated admission");
        };
        with_task_cancellation(flag.clone(), || {
            let DownloadAdmission::Ready(ticket) = settled(|| poll_download_start(generation))
            else {
                panic!("task admission");
            };
            assert_ne!(ticket.task_id, 0);
            let DownloadAdmission::Ready(continued) = settled(|| {
                std::thread::spawn(move || poll_download_checkpoint(ticket))
                    .join()
                    .unwrap()
            }) else {
                panic!("active task continuation");
            };
            assert_eq!(
                continued.task_id, ticket.task_id,
                "polling recaptured the unrelated runtime thread's task"
            );
            // Polling must never park an async worker on the task registry.
            let held = TASK_CANCEL_FLAGS.lock().unwrap();
            let (sender, receiver) = std::sync::mpsc::channel();
            let waiter =
                std::thread::spawn(move || sender.send(poll_download_checkpoint(ticket)).unwrap());
            assert!(matches!(
                receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
                DownloadAdmission::Wait
            ));
            drop(held);
            waiter.join().unwrap();
            assert!(matches!(
                settled(|| poll_download_checkpoint(ticket)),
                DownloadAdmission::Ready(_)
            ));
            flag.store(0, Ordering::Relaxed);
            assert_eq!(
                cancel_all_generation(),
                generation,
                "task cancellation must not require Cancel All"
            );
            assert!(matches!(
                settled(|| poll_download_start(generation)),
                DownloadAdmission::Canceled
            ));
            assert!(matches!(
                settled(
                    || std::thread::spawn(move || poll_download_checkpoint(ticket))
                        .join()
                        .unwrap()
                ),
                DownloadAdmission::Canceled
            ));
        });
        assert!(matches!(
            settled(|| poll_download_checkpoint(unrelated)),
            DownloadAdmission::Ready(_)
        ));
    }

    #[test]
    fn task_cancel_does_not_invalidate_unrelated_tickets() {
        let state = DownloadGate::new();
        let other = state.begin().unwrap();
        let flag = std::sync::Arc::new(AtomicU64::new(1));
        with_task_cancellation(flag.clone(), || {
            let ticket = state.begin().unwrap();
            assert!(state.checkpoint(ticket));
            flag.store(0, Ordering::Relaxed);
            assert!(!state.checkpoint(ticket));
            assert!(state.begin().is_none());
        });
        assert!(state.checkpoint(other));
    }

    #[test]
    fn replacing_a_scan_version_cancels_its_queued_and_active_transfers() {
        let state = DownloadGate::new();
        let flag = std::sync::Arc::new(AtomicU64::new(42));
        with_task_cancellation_at_version(flag.clone(), 42, || {
            let ticket = state.begin().unwrap();
            assert!(state.checkpoint(ticket));
            assert!(matches!(
                state.poll(ticket.generation, true, ticket.task_id),
                DownloadAdmission::Ready(_)
            ));
            flag.store(43, Ordering::Relaxed);
            assert!(state.begin().is_none());
            assert!(!state.checkpoint(ticket));
            assert!(matches!(
                state.poll(ticket.generation, true, ticket.task_id),
                DownloadAdmission::Canceled
            ));
        });
    }
}
