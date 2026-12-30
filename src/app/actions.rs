//! State transitions and background workflows owned by `RidgeCastApp`.
//!
//! Rendering lives under `app::ui`; this module handles persistence,
//! propagation scheduling, coverage jobs, and their result channels.

mod calculations;
mod coverage;
mod files;
mod history;
mod messages;
mod profiles;
mod recent;
mod settings;
mod startup;
mod viewport;

use eframe::egui;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use walkers::Position;

use crate::app::amateur_ui::AmateurUiState;
use crate::app::{
    CalcMessage, CoverageAlgorithm, CoverageMergeMode, CoverageMode, CoverageUpdate, HexCell,
    LinkSortMode, LinkViewMode, NetworkCommand, NodeIconView, NodeNameView, NodeSortMode,
    RidgeCastApp, ViewMode, WindowConfig,
};
use crate::coverage_run::{
    BEST_UNIT_PALETTE, CoverageRunPolicy, Rgba, assign_best_unit_colors_from_adjacency,
};
use crate::engine::terrain::TerrainManager;
use crate::graph::models::{DirectedLink, NodeProfile, ResolvedNodeProfile};
use crate::graph::routing::MeshNetwork;
use crate::graph::site_list::resolve_ids as resolve_legacy_import_ids;
use crate::map::tiles::MapManager;

/// Bounds channel work per paint frame; remaining messages stay queued in FIFO order.
const CALC_MESSAGES_PER_FRAME: usize = 8;

/// Cancellation for both link computation and the downloads it waits on.
pub(crate) struct LinkCalculationCancel {
    solve: Arc<AtomicBool>,
    downloads: Arc<AtomicU64>,
}

impl LinkCalculationCancel {
    fn new() -> Self {
        Self {
            solve: Arc::new(AtomicBool::new(false)),
            downloads: Arc::new(AtomicU64::new(1)),
        }
    }

    pub(crate) fn cancel(&self) {
        self.solve.store(true, Ordering::Release);
        self.downloads.store(0, Ordering::Release);
    }
}

impl Drop for LinkCalculationCancel {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn defer_population_prefetch_bounds(
    coverage: Arc<Vec<HexCell>>,
    source: crate::graph::routing::NodeListSource,
) -> impl FnOnce() -> Option<crate::engine::terrain::RasterBounds> + Send {
    move || {
        let mesh = source.into_mesh();
        population_prefetch_bounds(&coverage, &mesh)
    }
}

fn population_prefetch_bounds(
    coverage: &[HexCell],
    mesh: &MeshNetwork,
) -> Option<crate::engine::terrain::RasterBounds> {
    let mut min_lat = f64::MAX;
    let mut max_lat = f64::MIN;
    let mut min_lon = f64::MAX;
    let mut max_lon = f64::MIN;
    for cell in coverage {
        if !cell.polygon.is_empty() {
            let (lat, lon) = cell.center();
            min_lat = min_lat.min(lat);
            max_lat = max_lat.max(lat);
            min_lon = min_lon.min(lon);
            max_lon = max_lon.max(lon);
        }
    }
    if min_lat <= max_lat {
        Some(crate::engine::terrain::RasterBounds {
            west: min_lon,
            east: max_lon,
            south: min_lat,
            north: max_lat,
        })
    } else {
        let mut bounds: Option<crate::engine::terrain::RasterBounds> = None;
        for node in mesh.nodes() {
            let extent = bounds.get_or_insert(crate::engine::terrain::RasterBounds {
                west: node.lon,
                east: node.lon,
                south: node.lat,
                north: node.lat,
            });
            extent.west = extent.west.min(node.lon);
            extent.east = extent.east.max(node.lon);
            extent.south = extent.south.min(node.lat);
            extent.north = extent.north.max(node.lat);
        }
        bounds
    }
}

struct CalcFrameMessages {
    messages: Vec<CalcMessage>,
    disconnected: bool,
    budget_exhausted: bool,
}

fn calc_frame_messages(rx: &std::sync::mpsc::Receiver<CalcMessage>) -> CalcFrameMessages {
    let mut frame = CalcFrameMessages {
        messages: Vec::with_capacity(CALC_MESSAGES_PER_FRAME),
        disconnected: false,
        budget_exhausted: false,
    };
    for _ in 0..CALC_MESSAGES_PER_FRAME {
        match rx.try_recv() {
            Ok(message) => frame.messages.push(message),
            Err(std::sync::mpsc::TryRecvError::Empty) => return frame,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                frame.disconnected = true;
                return frame;
            }
        }
    }
    // Do not peek: consuming another item could separate Finished from the links before it.
    // An extra repaint is harmless when exactly one budget's worth was queued.
    frame.budget_exhausted = true;
    frame
}

/// Source of the ordering tokens handed to network save workers; see `next_network_write_id`.
static NEXT_NETWORK_WRITE_ID: AtomicU64 = AtomicU64::new(1);
/// Highest write id that reached disk per network path, so a delayed worker can tell it has
/// been superseded. Guarded by its own mutex and only touched under `NETWORK_SAVE_LOCK`.
static NETWORK_LAST_WRITES: std::sync::LazyLock<
    Mutex<std::collections::HashMap<std::path::PathBuf, u64>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Allocates a token, taken when a save is requested (not when its worker runs), that orders
/// competing saves of the same file.
pub(super) fn next_network_write_id() -> u64 {
    NEXT_NETWORK_WRITE_ID.fetch_add(1, Ordering::SeqCst)
}

/// Called with NETWORK_SAVE_LOCK held. A delayed worker must never replace a
/// newer successful save, including a Save and Continue in another worker.
///
/// Returns the revision published to disk or the reason the snapshot could not land.
fn write_network_contents_ordered(
    path: &std::path::Path,
    content: &[u8],
    write_id: u64,
    expected: Option<crate::network_file::DiskRevision>,
) -> Result<crate::network_file::NetworkRevision, super::document_save::SaveError> {
    let identity = path
        .canonicalize()
        .unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
    let mut writes = NETWORK_LAST_WRITES
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if writes
        .get(&identity)
        .is_some_and(|latest| *latest > write_id)
    {
        return Err("A newer save superseded this operation. Please save again."
            .to_string()
            .into());
    }
    let revision =
        crate::network_file::write_project_bytes(path, content, expected)?.map_err(|observed| {
            super::document_save::SaveError::Changed {
                path: path.to_path_buf(),
                observed,
            }
        })?;
    writes.insert(identity, write_id);
    // New files acquire a canonical identity only after they are written.
    // Record both forms under the write lock so delayed workers find it too.
    if let Ok(canonical) = path.canonicalize() {
        writes.insert(canonical, write_id);
    }
    Ok(revision)
}

/// Serializes and atomically writes explicit saves in worker order.
///
/// Blocking disk I/O: call from a worker, never the UI thread.
pub(super) fn write_network_snapshot_ordered(
    path: &std::path::Path,
    state: &crate::graph::routing::MeshState,
    write_id: u64,
    expected: Option<crate::network_file::DiskRevision>,
) -> Result<crate::network_file::NetworkRevision, super::document_save::SaveError> {
    let _writer = NETWORK_SAVE_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let content = crate::network_file::serialize_network_state(
        &crate::network_file::state_for_project_path(state, path),
        crate::network_file::path_is_json(path),
    )?;
    write_network_contents_ordered(path, content.as_bytes(), write_id, expected)
}
/// Recovery uses the debounced network worker, without touching project files.
pub(super) fn schedule_network_recovery(save: impl FnOnce() + Send + 'static) {
    NETWORK_AUTOSAVE.schedule(save);
}

/// Called only on the shutdown worker while the event loop remains responsive.
pub(super) fn flush_persistence_queues() {
    for queue in [
        &NETWORK_AUTOSAVE,
        &LOCAL_SOURCES_SAVE,
        &TERRAIN_CONFIG_SAVE,
        &MAP_SETTINGS_SAVE,
        &SITE_FINDER_SETTINGS_SAVE,
        &LINK_PROFILE_SETTINGS_SAVE,
        &POPULATION_SOURCES_SAVE,
        &CACHE_BUDGETS_SAVE,
        &CACHE_DIRECTORY_SAVE,
        &BEST_UNIT_PALETTE_SAVE,
        &NODE_SOURCES_SAVE,
        &PROPAGATION_SETTINGS_SAVE,
        &RECENT_NETWORKS_SAVE,
        &UNIT_SYSTEM_SAVE,
        &INTERFACE_PREFERENCES_SAVE,
        &WINDOW_CONFIG_SAVE,
    ] {
        queue.flush_pending();
    }
}

/// Which way a [`NetworkCommand`] is being replayed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CommandDirection {
    Undo,
    Redo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum HistoryPermission {
    Workspace,
    Nodes,
    Catalog,
    LocalProject,
}

fn history_permission(command: &NetworkCommand) -> HistoryPermission {
    match command {
        NetworkCommand::Compound(commands) => commands
            .iter()
            .map(history_permission)
            .max()
            .unwrap_or(HistoryPermission::Workspace),
        NetworkCommand::CoverageWorkspaceChanged { .. }
        | NetworkCommand::NodeCoverageRangesReset(_)
        | NetworkCommand::VectorLayersChanged { .. } => HistoryPermission::Workspace,
        NetworkCommand::SettingsChanged { before, after }
            if before.frequency_mhz == after.frequency_mhz =>
        {
            HistoryPermission::Workspace
        }
        NetworkCommand::SettingsChanged { .. }
        | NetworkCommand::SystemsChanged { .. }
        | NetworkCommand::GroupsChanged { .. } => HistoryPermission::Catalog,
        NetworkCommand::AlternativesChanged { .. }
        | NetworkCommand::NetworkReplaced { .. }
        | NetworkCommand::MultipleNodesImported(_) => HistoryPermission::LocalProject,
        NetworkCommand::NodeAdded(_)
        | NetworkCommand::MultipleNodesAdded(_)
        | NetworkCommand::NodeRemoved { .. }
        | NetworkCommand::NodeEdited { .. }
        | NetworkCommand::NodeMoved { .. }
        | NetworkCommand::MultipleNodesRemoved(_)
        | NetworkCommand::MultipleNodesEdited(_) => HistoryPermission::Nodes,
    }
}

/// How much of the network a replayed command invalidates.
enum RecalcScope {
    /// Nothing changed that the solver cares about.
    None,
    /// Only coverage layers are stale; link solutions are unchanged.
    Coverage,
    /// Only links touching this node need re-solving.
    Node(crate::graph::models::NodeId),
    /// The whole network has to be re-solved.
    All,
}

/// Bound on queued coverage updates, so a fast worker blocks instead of piling up results.
const COVERAGE_CHANNEL_CAPACITY: usize = 16;
/// Hex-bearing or terminal updates applied per UI frame, so a burst of results cannot stall a frame.
const COVERAGE_UPDATES_PER_FRAME: usize = 4;
/// Progress-only updates drained per UI frame so cached preflight/fold updates never bottleneck behind the frame rate.
const COVERAGE_PROGRESS_UPDATES_PER_FRAME: usize = 256;

pub(crate) type CoverageOwnerColors = std::collections::HashMap<crate::graph::models::NodeId, Rgba>;

pub(crate) struct CoverageVisualResult {
    processed: Arc<Vec<HexCell>>,
    recolored: Option<Arc<Vec<HexCell>>>,
}

fn recolor_coverage(
    cells: &[HexCell],
    colors: &CoverageOwnerColors,
    cancel: &AtomicBool,
) -> Option<Vec<HexCell>> {
    let mut recolored = Vec::with_capacity(cells.len());
    for (index, cell) in cells.iter().enumerate() {
        if index.is_multiple_of(1024) && cancel.load(Ordering::Relaxed) {
            return None;
        }
        let mut cell = cell.clone();
        if cell.color_rgba.3 > 0
            && !cell.unavailable_offline
            && let Some(details) = &cell.best_unit
            && let Some(owner) = details.nodes.get(details.winner_index as usize)
            && let Some(&color) = colors.get(&owner.id)
        {
            cell.color_rgba = color;
        }
        recolored.push(cell);
    }
    Some(recolored)
}

/// Worker message for per-node Site Finder score updates:
/// `(generation, use_population, node_id, node_signature, score_breakdown)`.
pub(crate) type SiteScoreMessage = (
    u64,
    bool,
    crate::graph::models::NodeId,
    u64,
    crate::engine::site_finder::SiteScoreBreakdown,
);

/// Per-node Site Finder score caches retained separately for Area and Population
/// views so toggling node view modes (or deselecting nodes) never wipes cached scores.
#[derive(Default)]
pub(crate) struct NodeSiteScoreCaches {
    area_settings: Option<u64>,
    population_settings: Option<u64>,
    area: std::collections::HashMap<
        crate::graph::models::NodeId,
        (u64, crate::engine::site_finder::SiteScoreBreakdown),
    >,
    population: std::collections::HashMap<
        crate::graph::models::NodeId,
        (u64, crate::engine::site_finder::SiteScoreBreakdown),
    >,
    generation: u64,
    pub(crate) active_worker_population: Option<bool>,
    /// When the per-node signatures were last compared with the cache. Resolving every node to
    /// do that is too much work to repeat every frame on a large network.
    last_scan: Option<std::time::Instant>,
}

impl NodeSiteScoreCaches {
    /// How often unchanged settings re-check node signatures. Edits show up within this delay.
    const RESCAN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

    /// `Some(wait)` when the signatures were compared so recently that another comparison would
    /// only repeat the same work. Changed scoring settings are never delayed.
    fn rescan_wait(
        &self,
        use_population: bool,
        settings_hash: u64,
        now: std::time::Instant,
    ) -> Option<std::time::Duration> {
        let slot = if use_population {
            self.population_settings
        } else {
            self.area_settings
        };
        if slot != Some(settings_hash) {
            return None;
        }
        let elapsed = now.saturating_duration_since(self.last_scan?);
        (elapsed < Self::RESCAN_INTERVAL).then(|| Self::RESCAN_INTERVAL - elapsed)
    }

    fn bucket(
        &self,
        use_population: bool,
    ) -> &std::collections::HashMap<
        crate::graph::models::NodeId,
        (u64, crate::engine::site_finder::SiteScoreBreakdown),
    > {
        if use_population {
            &self.population
        } else {
            &self.area
        }
    }

    fn bucket_mut(
        &mut self,
        use_population: bool,
    ) -> &mut std::collections::HashMap<
        crate::graph::models::NodeId,
        (u64, crate::engine::site_finder::SiteScoreBreakdown),
    > {
        if use_population {
            &mut self.population
        } else {
            &mut self.area
        }
    }

    pub(crate) fn get(
        &self,
        use_population: bool,
        id: crate::graph::models::NodeId,
    ) -> Option<&crate::engine::site_finder::SiteScoreBreakdown> {
        self.bucket(use_population).get(&id).map(|(_, score)| score)
    }

    pub(crate) fn clear(&mut self) {
        self.area.clear();
        self.population.clear();
        self.area_settings = None;
        self.population_settings = None;
        self.generation = self.generation.wrapping_add(1);
        self.active_worker_population = None;
    }

    /// Clears only `use_population`'s bucket when its scoring settings change.
    pub(crate) fn sync_settings(&mut self, use_population: bool, settings_hash: u64) {
        let slot = if use_population {
            &mut self.population_settings
        } else {
            &mut self.area_settings
        };
        if *slot != Some(settings_hash) {
            *slot = Some(settings_hash);
            self.bucket_mut(use_population).clear();
            if self.active_worker_population == Some(use_population) {
                self.generation = self.generation.wrapping_add(1);
                self.active_worker_population = None;
            }
        }
    }

    pub(crate) fn retain_signatures(
        &mut self,
        use_population: bool,
        valid_signatures: &std::collections::HashMap<crate::graph::models::NodeId, u64>,
    ) {
        self.bucket_mut(use_population)
            .retain(|id, (sig, _)| valid_signatures.get(id) == Some(sig));
    }

    pub(crate) fn has_current(
        &self,
        use_population: bool,
        id: crate::graph::models::NodeId,
        signature: u64,
    ) -> bool {
        self.bucket(use_population)
            .get(&id)
            .is_some_and(|(cached_sig, _)| *cached_sig == signature)
    }

    pub(crate) fn insert_if_current(
        &mut self,
        generation: u64,
        use_population: bool,
        id: crate::graph::models::NodeId,
        signature: u64,
        breakdown: crate::engine::site_finder::SiteScoreBreakdown,
    ) {
        if generation != self.generation {
            return;
        }
        self.bucket_mut(use_population)
            .insert(id, (signature, breakdown));
    }
}

fn node_site_score_signature(resolved: &ResolvedNodeProfile) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    resolved.lat.to_bits().hash(&mut h);
    resolved.lon.to_bits().hash(&mut h);
    resolved.antenna_height_agl.to_bits().hash(&mut h);
    resolved.eirp().to_bits().hash(&mut h);
    resolved.antenna_gain_dbi.to_bits().hash(&mut h);
    resolved.system_loss_db.to_bits().hash(&mut h);
    resolved.coverage_range_m.map(f64::to_bits).hash(&mut h);
    h.finish()
}

/// How many network commands the history keeps. Deep enough that an editing
/// session is never silently truncated, shallow enough that the snapshots the
/// bulk commands carry stay a bounded cost.
const MAX_UNDO_DEPTH: usize = 200;

/// The smallest scope that covers both `a` and `b`; two different nodes widen to `All`.
fn combined_scope(a: RecalcScope, b: RecalcScope) -> RecalcScope {
    match (a, b) {
        (RecalcScope::All, _) | (_, RecalcScope::All) => RecalcScope::All,
        (RecalcScope::Node(a), RecalcScope::Node(b)) if a != b => RecalcScope::All,
        (RecalcScope::Node(id), _) | (_, RecalcScope::Node(id)) => RecalcScope::Node(id),
        (RecalcScope::Coverage, _) | (_, RecalcScope::Coverage) => RecalcScope::Coverage,
        _ => RecalcScope::None,
    }
}

fn node_edit_recalc_scope(before: &NodeProfile, after: &NodeProfile) -> RecalcScope {
    if before.rf_properties_changed(after) {
        RecalcScope::Node(after.id)
    } else {
        RecalcScope::None
    }
}

/// Everything a height-study worker needs, captured when it is queued.
pub(crate) struct HeightStudyRun {
    pub output: std::sync::mpsc::SyncSender<CoverageUpdate>,
    /// Generation counter; the worker stops once it no longer matches the value it started with.
    pub cancel: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub budget: std::sync::mpsc::Sender<crate::engine::terrain::CoverageCacheEstimate>,
    pub budget_confirmed: bool,
    pub receiver: ResolvedNodeProfile,
    /// Compute the weaker of both directions instead of transmitter to receiver.
    pub two_way: bool,
    pub snr_threshold_db: f64,
    pub snr_palette: [f64; 3],
    pub ambient_noise: crate::engine::ambient_noise::AmbientNoiseConfig,
    pub settings: HeightStudySettings,
}

/// Coverage settings a height study was started with. Compared for equality to decide whether
/// existing results are still valid.
#[derive(Clone, PartialEq)]
pub(crate) struct HeightStudySettings {
    pub angular_resolution_deg: f64,
    pub hex_resolution_m: f64,
    pub range_m: f64,
    pub frequency_mhz: f64,
    pub algorithm: CoverageAlgorithm,
    pub land_cover: crate::engine::landcover::LandCoverConfig,
    pub propagation: crate::engine::propagation::PropagationSettings,
    pub gpu_acceleration: bool,
}

pub(crate) use crate::jobs::BestUnitAdjacency;

/// A deferred write of one configuration file.
type ConfigSaveTask = Box<dyn FnOnce() + Send + 'static>;

struct LatestConfigSaveState {
    generation: u64,
    pending: Option<(u64, ConfigSaveTask)>,
    worker_running: bool,
    last_request: Option<std::time::Instant>,
}

/// Coalescing save queue for one configuration file: only the most recently scheduled write
/// runs, on a lazily started background thread after `debounce` of quiet. `write_lock` keeps
/// writes (and `flush_pending`) from overlapping; `state` is never held while a save runs.
struct LatestConfigSave {
    state: Mutex<LatestConfigSaveState>,
    write_lock: Mutex<()>,
    debounce: std::time::Duration,
}

impl LatestConfigSave {
    const fn new(debounce_ms: u64) -> Self {
        Self {
            state: Mutex::new(LatestConfigSaveState {
                generation: 0,
                pending: None,
                worker_running: false,
                last_request: None,
            }),
            write_lock: Mutex::new(()),
            debounce: std::time::Duration::from_millis(debounce_ms),
        }
    }

    /// Replaces any pending save with `save`. Never blocks on disk I/O, so it is safe on the UI
    /// thread; starts the worker if none is running.
    fn schedule<F>(&'static self, save: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let start_worker = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.generation = state.generation.wrapping_add(1);
            let generation = state.generation;
            state.pending = Some((generation, Box::new(save)));
            state.last_request = Some(std::time::Instant::now());
            if state.worker_running {
                false
            } else {
                state.worker_running = true;
                true
            }
        };
        if start_worker {
            std::thread::spawn(move || self.run());
        }
    }

    /// Worker loop: waits out the debounce, then runs the newest pending save, and exits when
    /// the queue is empty. A save whose generation was superseded or flushed meanwhile is skipped.
    fn run(&'static self) {
        loop {
            let wait = {
                let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                match state.last_request {
                    Some(last_request) => self.debounce.saturating_sub(last_request.elapsed()),
                    None => std::time::Duration::ZERO,
                }
            };
            if !wait.is_zero() {
                std::thread::sleep(wait);
                continue;
            }

            let _writer = self
                .write_lock
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let Some((generation, save)) = ({
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                let pending = state.pending.take();
                state.last_request = None;
                if pending.is_none() {
                    state.worker_running = false;
                }
                pending
            }) else {
                return;
            };

            let is_current = self
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .generation
                == generation;
            if is_current {
                save();
            }
        }
    }

    /// Runs the pending save now, on the calling thread, waiting for any write in progress.
    /// Bumping the generation stops the worker from also running it.
    fn flush_pending(&self) {
        let _writer = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let pending = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.generation = state.generation.wrapping_add(1);
            state.pending.take()
        };
        if let Some((_, save)) = pending {
            save();
        }
    }
}

// Each file keeps its own coalescing queue, so an unrelated slow write does
// not delay it. Frequent slider edits share one debounced worker.
static NETWORK_AUTOSAVE: LatestConfigSave = LatestConfigSave::new(150);
static LOCAL_SOURCES_SAVE: LatestConfigSave = LatestConfigSave::new(0);
static TERRAIN_CONFIG_SAVE: LatestConfigSave = LatestConfigSave::new(150);
static MAP_SETTINGS_SAVE: LatestConfigSave = LatestConfigSave::new(0);
static SITE_FINDER_SETTINGS_SAVE: LatestConfigSave = LatestConfigSave::new(0);
static LINK_PROFILE_SETTINGS_SAVE: LatestConfigSave = LatestConfigSave::new(0);
static POPULATION_SOURCES_SAVE: LatestConfigSave = LatestConfigSave::new(0);
static CACHE_BUDGETS_SAVE: LatestConfigSave = LatestConfigSave::new(0);
static CACHE_DIRECTORY_SAVE: LatestConfigSave = LatestConfigSave::new(0);
static BEST_UNIT_PALETTE_SAVE: LatestConfigSave = LatestConfigSave::new(150);
static NODE_SOURCES_SAVE: LatestConfigSave = LatestConfigSave::new(0);
static PROPAGATION_SETTINGS_SAVE: LatestConfigSave = LatestConfigSave::new(0);
static RECENT_NETWORKS_SAVE: LatestConfigSave = LatestConfigSave::new(0);
static WINDOW_CONFIG_SAVE: LatestConfigSave = LatestConfigSave::new(0);
static UNIT_SYSTEM_SAVE: LatestConfigSave = LatestConfigSave::new(0);
static INTERFACE_PREFERENCES_SAVE: LatestConfigSave = LatestConfigSave::new(0);
static NETWORK_SAVE_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod recent_network_save_tests {
    use super::{LatestConfigSave, RECENT_NETWORKS_SAVE};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    #[test]
    fn slow_write_does_not_block_new_request_or_replace_newer_state() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first_writes = writes.clone();
        let first_request = std::thread::spawn(move || {
            RECENT_NETWORKS_SAVE.schedule(move || {
                started_tx.send(()).expect("first write should start");
                release_rx.recv().expect("first write should be released");
                first_writes.lock().unwrap().push("old");
            });
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first write should start");

        let (scheduled_tx, scheduled_rx) = mpsc::channel();
        let (saved_tx, saved_rx) = mpsc::channel();
        let intermediate_writes = writes.clone();
        let latest_writes = writes.clone();
        let latest_request = std::thread::spawn(move || {
            RECENT_NETWORKS_SAVE.schedule(move || {
                intermediate_writes.lock().unwrap().push("intermediate");
            });
            RECENT_NETWORKS_SAVE.schedule(move || {
                latest_writes.lock().unwrap().push("latest");
                saved_tx
                    .send(())
                    .expect("latest write should signal completion");
            });
            scheduled_tx
                .send(())
                .expect("request should signal completion");
        });
        let scheduled_while_storage_is_slow =
            scheduled_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        release_tx.send(()).expect("first write should be released");
        first_request.join().expect("first request should return");
        latest_request.join().expect("latest request should return");
        assert!(
            scheduled_while_storage_is_slow,
            "a slow write blocked the caller scheduling the next save"
        );
        saved_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("latest state should be saved");
        assert_eq!(*writes.lock().unwrap(), ["old", "latest"]);
    }

    #[test]
    fn shutdown_drain_waits_for_active_write_then_saves_pending_latest() {
        static EXIT_SAVE: LatestConfigSave = LatestConfigSave::new(0);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first_writes = writes.clone();
        EXIT_SAVE.schedule(move || {
            started_tx.send(()).expect("first write should start");
            release_rx.recv().expect("first write should be released");
            first_writes.lock().unwrap().push("old");
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first write should start");

        let latest_writes = writes.clone();
        EXIT_SAVE.schedule(move || {
            latest_writes.lock().unwrap().push("latest");
        });
        let (drain_started_tx, drain_started_rx) = mpsc::channel();
        let (drain_done_tx, drain_done_rx) = mpsc::channel();
        let drain = std::thread::spawn(move || {
            drain_started_tx.send(()).expect("drain should start");
            EXIT_SAVE.flush_pending();
            drain_done_tx.send(()).expect("drain should finish");
        });
        drain_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drain should start");
        let finished_before_release = drain_done_rx
            .recv_timeout(Duration::from_millis(50))
            .is_ok();
        release_tx.send(()).expect("first write should be released");
        if !finished_before_release {
            drain_done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("drain should finish after active write");
        }
        drain.join().expect("drain thread should return");
        assert!(
            !finished_before_release,
            "drain returned before active write finished"
        );
        assert_eq!(*writes.lock().unwrap(), ["old", "latest"]);
    }
}

pub use crate::link_path::evaluate_link_along_path;

/// Samples terrain elevation along the polyline `points` (lat, lon) at roughly 30 m spacing.
///
/// The total interval count is capped at 599 (but never below one per segment) and shared out
/// across segments in proportion to length, largest remainder first. Samples are
/// `(cumulative distance m, measured elevation m if available)`.
fn sample_ruler_profile(
    points: &[(f64, f64)],
    terrain_manager: &crate::engine::terrain::TerrainManager,
    cancel: &std::sync::atomic::AtomicBool,
) -> Option<crate::app::RulerProfile> {
    let segment_lengths: Vec<f64> = points
        .windows(2)
        .map(|segment| {
            crate::engine::terrain::haversine_distance_m(
                segment[0].0,
                segment[0].1,
                segment[1].0,
                segment[1].1,
            )
        })
        .collect();
    let total_distance_m: f64 = segment_lengths.iter().sum();
    let segment_count = segment_lengths.len();
    let target_intervals = ((total_distance_m / 30.0).ceil() as usize)
        .max(segment_count)
        .min(599usize.max(segment_count));
    let mut intervals = vec![1usize; segment_count];
    let remaining = target_intervals.saturating_sub(segment_count);
    let mut assigned = 0usize;
    let mut remainders = Vec::with_capacity(segment_count);
    for (index, length) in segment_lengths.iter().enumerate() {
        let share = if total_distance_m > 0.0 {
            remaining as f64 * length / total_distance_m
        } else {
            0.0
        };
        let extra = share.floor() as usize;
        intervals[index] += extra;
        assigned += extra;
        remainders.push((share.fract(), index));
    }
    remainders.sort_by(|left, right| right.0.total_cmp(&left.0));
    for (_, index) in remainders
        .into_iter()
        .take(remaining.saturating_sub(assigned))
    {
        intervals[index] += 1;
    }

    let mut samples = Vec::with_capacity(target_intervals + 1);
    let mut distance_before_segment = 0.0;
    for ((segment, length), interval_count) in points.windows(2).zip(segment_lengths).zip(intervals)
    {
        for step in 0..=interval_count {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return None;
            }
            if !samples.is_empty() && step == 0 {
                continue;
            }
            let fraction = step as f64 / interval_count as f64;
            let latitude = segment[0].0 + (segment[1].0 - segment[0].0) * fraction;
            let longitude = segment[0].1 + (segment[1].1 - segment[0].1) * fraction;
            let sample = terrain_manager.get_elevation_sample_blocking(latitude, longitude);
            let measured = (sample.source != crate::engine::terrain::ElevationSource::Fallback)
                .then_some(sample.elevation_m);
            samples.push((distance_before_segment + length * fraction, measured));
        }
        distance_before_segment += length;
    }

    Some(crate::app::RulerProfile {
        samples,
        total_distance_m,
    })
}

impl RidgeCastApp {
    /// First-frame window setup: with no saved window size, resizes to 60% of the monitor and
    /// saves it; then applies the pending initial fit once the content rect has a usable size.
    pub(crate) fn apply_initial_window_size(&mut self, ui: &mut egui::Ui) {
        if self.window.needs_initial_resize {
            self.window.needs_initial_resize = false;
            let monitor_size = ui.ctx().input(|i| i.viewport().monitor_size);
            if let Some(mon_size) = monitor_size {
                let width = mon_size.x * 0.6;
                let height = mon_size.y * 0.6;
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(width, height)));
                self.window.last_window_width = width;
                self.window.last_window_height = height;
                self.window.last_window_maximized = false;
                let cfg = WindowConfig {
                    width,
                    height,
                    maximized: false,
                };
                self.queue_window_config_save(cfg);
            }
        }

        if let Some((min_lon, max_lon, min_lat, max_lat)) = self.window.needs_initial_fit.take() {
            let width = ui.ctx().content_rect().width();
            let height = ui.ctx().content_rect().height();
            if width > 10.0 && height > 10.0 {
                self.window.last_window_width = width;
                self.window.last_window_height = height;
                self.fit_bounds(min_lon, max_lon, min_lat, max_lat);
            } else {
                // If the screen rect isn't ready yet, put it back for the next frame
                self.window.needs_initial_fit = Some((min_lon, max_lon, min_lat, max_lat));
            }
        }
    }

    /// Kick a background terrain prefetch for tiles within coverage range of
    /// every visible node. Cheap to call every frame: the tile-set check runs
    /// at most once per 2s here, and the terrain manager additionally skips
    /// passes whose disc set hasn't changed.
    pub(crate) fn maybe_prefetch_coverage_tiles(&mut self) {
        if !self.downloads.prefetch_coverage_terrain || self.link_run.is_calculating {
            return;
        }
        // Don't churn the prefetcher mid-drag; it runs once the drag ends.
        if self.dragging_node.is_some() {
            return;
        }
        let now = std::time::Instant::now();
        if let Some(last) = self.downloads.last_prefetch_poll
            && now.duration_since(last) < std::time::Duration::from_secs(2)
        {
            return;
        }
        self.downloads.last_prefetch_poll = Some(now);

        let global_range_m = self.coverage_settings.range_m;
        let points: Vec<(f64, f64, f64)> = self
            .mesh
            .nodes()
            .filter(|n| !n.hidden)
            .map(|n| {
                let range_m = n.coverage_range_m.unwrap_or(global_range_m);
                (n.lat, n.lon, range_m)
            })
            .filter(|(_, _, r)| *r > 0.0)
            .collect();
        self.terrain_manager.prefetch_coverage_tiles(&points);
        self.land_cover_manager.prefetch_coverage_tiles(&points);
    }

    /// Terrain tiles arrive seconds after the UI first sampled an area, so
    /// anything rendered from early low-detail data goes stale silently: the
    /// SRTM color overlay caches rendered tiles, and the selected-link terrain
    /// path is computed once on click. Watch the terrain data version and,
    /// once loads settle for a couple of seconds, refresh those consumers so
    /// the highest-detail data actually ends up on screen.
    pub(crate) fn refresh_ui_on_new_terrain(&mut self, ctx: &egui::Context) {
        let version = self.terrain_manager.terrain_data_version();
        if version != self.downloads.last_terrain_data_version {
            self.downloads.last_terrain_data_version = version;
            self.downloads.terrain_refresh_pending_since = Some(std::time::Instant::now());
        }

        let Some(pending_since) = self.downloads.terrain_refresh_pending_since else {
            return;
        };
        if pending_since.elapsed() < std::time::Duration::from_secs(2) {
            // Keep frames coming so the debounce window can elapse even when
            // the user isn't interacting.
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
            return;
        }
        self.downloads.terrain_refresh_pending_since = None;

        if self.layers.show_srtm_options
            && let Some(srtm) = self.map_manager.srtm_tiles.as_mut()
        {
            srtm.clear_cache();
        }

        if self.link_inspection.selected_link_eval.is_some()
            && let Some((src_id, dst_id)) = self.link_inspection.selected_link
            && let (Some(n_src), Some(n_dst)) = (
                self.mesh.resolve_node(src_id),
                self.mesh.resolve_node(dst_id),
            )
        {
            self.link_inspection.selected_link_eval = None;
            self.request_link_path(
                crate::app::LinkPathKind::SelectedOverlay,
                src_id,
                dst_id,
                [(n_src.lat, n_src.lon), (n_dst.lat, n_dst.lon)],
            );
        }

        ctx.request_repaint();
    }

    /// Sums the population under the current coverage cells, per signal band, on the rayon pool.
    /// The reply carries the coverage version and the population data revision it was computed
    /// from, so the UI can drop a stale result and re-run when new population tiles load.
    fn start_coverage_population_calculation(&mut self, ctx: &egui::Context) {
        let Some(source) = self.current_full_coverage() else {
            return;
        };
        let hex_res_m = source.grid_resolution_m.max(1.0);
        let colors = source.facts.colors;
        let version = source.version;
        let (tx, rx) = std::sync::mpsc::channel();
        self.coverage_display.population_rx = Some(rx);

        let coverage_cache = self.coverage_display.cache.clone();
        let free_space_centers = self.coverage_display.free_space_centers.clone();
        let population_manager = self.population_manager.clone();
        let data_revision = population_manager.data_revision();
        let wake = crate::app::repaint_wake(ctx);

        rayon::spawn(move || {
            use crate::coverage_bands::{SignalBand, signal_band};
            use crate::engine::population::PopulationManager;
            let tiles = population_manager.loaded_tiles();
            let mut centers = Vec::with_capacity(coverage_cache.len());
            let mut bands = Vec::with_capacity(coverage_cache.len());
            for cell in coverage_cache.iter() {
                if cell.polygon.is_empty() || cell.unavailable_offline || cell.color_rgba.3 == 0 {
                    continue;
                }
                centers.push(cell.center());
                bands.push(
                    match signal_band(cell.snr_db, colors.good, colors.fair, colors.marginal) {
                        SignalBand::Good => 0,
                        SignalBand::Fair => 1,
                        SignalBand::Marginal => 2,
                        SignalBand::Poor => 3,
                    },
                );
            }

            let mut population = crate::app::CoveragePopulation::default();
            let mut band_totals = [0.0; 4];
            for (sample, band) in
                PopulationManager::coverage_hex_populations(&tiles, &centers, hex_res_m)
                    .into_iter()
                    .zip(bands)
            {
                if let Some(value) = sample {
                    band_totals[band] += value;
                    population.band_sampled[band] += 1;
                } else {
                    population.band_missing[band] += 1;
                }
            }
            [
                population.good,
                population.fair,
                population.marginal,
                population.poor,
            ] = band_totals;
            population.total = band_totals.iter().sum();
            for sample in
                PopulationManager::coverage_hex_populations(&tiles, &free_space_centers, hex_res_m)
            {
                if let Some(value) = sample {
                    population.free_space += value;
                    population.free_space_sampled += 1;
                } else {
                    population.free_space_missing += 1;
                }
            }
            let _ = tx.send((version, data_revision, population));
            wake.notify();
        });
    }

    /// Moves a node-import error posted by the fetch worker into the error dialog. Uses
    /// `try_lock` so a busy worker never blocks the UI thread; it just retries next frame.
    pub(crate) fn handle_fetch_errors(&mut self) {
        let mut fetch_error_msg = None;
        if let Ok(mut lock) = self.node_import.fetch_error.try_lock()
            && let Some(err) = lock.take()
        {
            fetch_error_msg = Some(err);
        }
        if let Some(err) = fetch_error_msg {
            self.error_dialog = Some(err);
        }
    }

    /// Starts a coverage run when the node or ham selection changed, and commits a pending
    /// coverage-settings edit as one undo entry once the pointer is released.
    pub(crate) fn handle_selection_change(&mut self, ui: &mut egui::Ui) {
        let selected_hams = self
            .amateur
            .selected
            .keys()
            .copied()
            .collect::<std::collections::HashSet<_>>();
        if self.selection.prev_selected_nodes != self.selection.selected_nodes
            || self.selection.prev_selected_hams != selected_hams
        {
            record_selection_recency(
                &mut self.selection.selected_node_recency,
                &self.selection.selected_nodes,
                &self.selection.prev_selected_nodes,
            );
            self.selection.prev_selected_nodes = self.selection.selected_nodes.clone();
            self.selection.prev_selected_hams = selected_hams;
            self.packet_delivery.hide_probability_overlay();
            self.trigger_coverage_for_selection(ui.ctx(), false);
        }
        if self.coverage_settings.workspace_ready {
            self.observe_coverage_edit(ui);
        }
        if self.coverage_settings.edit_baseline.is_some()
            && !ui.ctx().input(|input| input.pointer.any_down())
        {
            self.flush_coverage_edit();
        }
    }

    /// Tracks the window size and maximized state and saves them once they have been stable for
    /// 500 ms, so dragging a window edge does not write a file on every frame.
    pub(crate) fn save_window_config(&mut self, ui: &mut egui::Ui) {
        let viewport_info = ui.ctx().input(|i| i.viewport().clone());
        if let (Some(inner_rect), Some(maximized)) =
            (viewport_info.inner_rect, viewport_info.maximized)
        {
            let current_size = inner_rect.size();
            let mut changed = false;

            if maximized {
                if !self.window.last_window_maximized {
                    self.window.last_window_maximized = true;
                    changed = true;
                }
            } else {
                if self.window.last_window_maximized
                    || (self.window.last_window_width - current_size.x).abs() > 1.0
                    || (self.window.last_window_height - current_size.y).abs() > 1.0
                {
                    self.window.last_window_maximized = false;
                    self.window.last_window_width = current_size.x;
                    self.window.last_window_height = current_size.y;
                    changed = true;
                }
            }

            if changed {
                self.window.window_config_dirty_time = Some(std::time::Instant::now());
            }
        }

        if let Some(dirty_time) = self.window.window_config_dirty_time
            && dirty_time.elapsed() > std::time::Duration::from_millis(500)
        {
            let cfg = WindowConfig {
                width: self.window.last_window_width,
                height: self.window.last_window_height,
                maximized: self.window.last_window_maximized,
            };
            self.queue_window_config_save(cfg);
            self.window.window_config_dirty_time = None;
        }
    }

    /// Starts the cluster-removal and blur pass over the finished coverage on a worker; the
    /// result arrives on `coverage_visual_rx`. Does nothing while coverage is still streaming in.
    pub(crate) fn trigger_visual_processing(&mut self, ctx: &egui::Context) {
        // Sharing a partial cache would make the next streamed append deep-copy
        // its cells on the UI thread. The finishing update applies the latest
        // visual controls once the snapshot is no longer being assembled.
        if !self.coverage_display.cache_complete {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.coverage_display.visual_rx = Some(rx);
        // A superseded pass (for example while a blur slider is dragged) has nobody left to
        // read its result, so stop it rather than let several run at once.
        if !self
            .coverage_display
            .rf_3d_publication
            .tracks_visual(&self.coverage_display.visual_cancel)
        {
            self.coverage_display
                .visual_cancel
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.coverage_display.visual_cancel = cancel.clone();
        let publish_rf = if self.coverage_run.display_preview {
            None
        } else {
            self.coverage_display
                .rf_3d_publication
                .begin_visual(self.network_document.epoch, cancel.clone())
        };
        self.coverage_display.processed_coverage_cache = None;
        self.coverage_display.mesh_cache.invalidate();

        let hexes = self.coverage_display.cache.clone();
        let owner_colors = self.coverage_display.visual_owner_colors.clone();
        let wake = crate::app::repaint_wake(ctx);
        let min_cluster = self.coverage_settings.min_cluster_size;
        let blur_radius = self.coverage_settings.blur_radius;
        let style = self.coverage_display.visual_style.unwrap_or(
            super::coverage_visual::CoverageVisualStyle {
                resolution_m: self.coverage_settings.hex_resolution_m,
                color_scale: None,
            },
        );

        std::thread::spawn(move || {
            let recolored = if let Some(owners) = owner_colors {
                let Some(cells) = recolor_coverage(&hexes, &owners, &cancel) else {
                    return;
                };
                Some(Arc::new(cells))
            } else {
                None
            };
            let Some(processed) = super::coverage_visual::process_coverage_hexes_cancellable(
                recolored.as_deref().unwrap_or(&hexes),
                super::coverage_visual::CoverageVisualSettings {
                    min_cluster_size: min_cluster,
                    blur_radius,
                    style,
                },
                publish_rf.is_some(),
                &cancel,
            ) else {
                return;
            };
            let solved_margins = processed.solved_margins;
            let processed = Arc::new(processed.cells);
            let published_rf = publish_rf.is_some_and(|sender| {
                sender
                    .send(super::ui::map_3d::coverage::RfVisualResult {
                        cells: processed.clone(),
                        solved_margins,
                    })
                    .is_ok()
            });
            if tx
                .send(CoverageVisualResult {
                    processed,
                    recolored,
                })
                .is_ok()
                || published_rf
            {
                wake.notify();
            }
        });
    }
}

/// Keeps `recency` as the selected nodes in the order they were selected.
///
/// Restoring a saved workspace clears `previous` so the restored selection
/// still triggers coverage, which makes every restored node look newly
/// selected. Appending those again duplicated the saved order, so undoing back
/// to the saved selection still differed from the saved network.
fn record_selection_recency(
    recency: &mut Vec<crate::graph::models::NodeId>,
    selected: &std::collections::HashSet<crate::graph::models::NodeId>,
    previous: &std::collections::HashSet<crate::graph::models::NodeId>,
) {
    recency.retain(|id| selected.contains(id));
    let mut added: Vec<_> = selected
        .difference(previous)
        .filter(|id| !recency.contains(id))
        .copied()
        .collect();
    // Nodes selected together have no order of their own; keep it stable.
    added.sort_unstable();
    recency.extend(added);
}

/// Capture by outgoing edge ownership so parallel edges are kept exactly once.
pub(crate) fn capture_removed_nodes(
    mesh: &MeshNetwork,
    ids: &[crate::graph::models::NodeId],
) -> Vec<(NodeProfile, Vec<DirectedLink>)> {
    let selected: std::collections::HashSet<_> = ids.iter().copied().collect();
    ids.iter()
        .filter_map(|id| {
            let removed = mesh.get_node(*id)?.clone();
            let (incoming, mut outgoing) = mesh.get_node_links(*id);
            outgoing.extend(
                incoming
                    .into_iter()
                    .filter(|link| !selected.contains(&link.source_id)),
            );
            Some((removed, outgoing))
        })
        .collect()
}

/// Adds the entire batch before restoring the captured links between its nodes.
pub(crate) fn restore_removed_nodes(
    mesh: &mut MeshNetwork,
    removed_items: &[(NodeProfile, Vec<DirectedLink>)],
) {
    for (node, _) in removed_items {
        mesh.add_node(node.clone());
    }
    for (_, links) in removed_items {
        for link in links {
            mesh.add_link(link.clone());
        }
    }
}

/// Re-removes a batch of nodes that an undo had restored. Removing a node also
/// drops its links, so the link half of the batch needs no separate handling.
pub(crate) fn remove_nodes_again(
    mesh: &mut MeshNetwork,
    removed_items: &[(NodeProfile, Vec<DirectedLink>)],
) {
    for (node, _) in removed_items {
        mesh.remove_node(node.id);
    }
}

/// Moves a batch of imported nodes to one side of the import.
///
/// `forward` writes the imported profiles (redo). Undoing restores the profile
/// the import overwrote, or removes the node outright when the import created
/// it. Each entry records the mesh as it stood immediately before that one
/// write, so an undo has to walk the batch backwards: a file that names the
/// same node twice would otherwise have its first write undone before its
/// second, leaving a node the import created still in the network.
pub(crate) fn apply_imported_nodes(
    mesh: &mut MeshNetwork,
    entries: &[(Option<NodeProfile>, NodeProfile)],
    forward: bool,
) {
    if forward {
        for (_, imported) in entries {
            mesh.add_node(imported.clone());
        }
        return;
    }
    for (replaced, imported) in entries.iter().rev() {
        match replaced {
            Some(node) => mesh.add_node(node.clone()),
            None => mesh.remove_node(imported.id),
        }
    }
}

/// Moves a batch of edited nodes to one side of their `(before, after)` pairs:
/// `forward` writes the `after` state (redo), otherwise the `before` state
/// (undo). Bulk edits never rename a node, so the id is stable in both
/// directions and an in-place update is enough.
pub(crate) fn apply_edited_nodes(
    mesh: &mut MeshNetwork,
    pairs: &[(NodeProfile, NodeProfile)],
    forward: bool,
) {
    for (before, after) in pairs {
        let target = if forward { after } else { before };
        mesh.update_node(target.id, target.clone());
    }
}

/// State transition used by the map's Show Link Profile action.
pub(crate) fn select_link_profile(
    selected: &mut Option<(
        crate::graph::models::NodeId,
        crate::graph::models::NodeId,
        Option<std::sync::Arc<crate::engine::parallel::LinkEvaluation>>,
    )>,
    source_id: crate::graph::models::NodeId,
    target_id: crate::graph::models::NodeId,
) {
    if selected
        .as_ref()
        .is_none_or(|(source, target, _)| *source != source_id || *target != target_id)
    {
        *selected = Some((source_id, target_id, None));
    }
}

#[cfg(test)]
mod profile_selection_tests {
    #[test]
    fn show_completed_link_profile_again_preserves_the_displayed_result() {
        let (_scratch, input, terrain, land_cover) = crate::link_eval::preparation_tests::fixture();
        let evaluation = crate::link_eval::evaluate_link_profile(
            &input.source,
            &input.target,
            input.frequency_mhz,
            &terrain,
            &land_cover,
            &input.land_cover,
        )
        .unwrap();
        let expected_loss = evaluation.path_loss_db;
        let mut selected = Some((
            input.source.id,
            input.target.id,
            Some(std::sync::Arc::new(evaluation)),
        ));
        super::select_link_profile(&mut selected, input.source.id, input.target.id);
        assert_eq!(
            selected
                .as_ref()
                .unwrap()
                .2
                .as_ref()
                .expect("completed profile remains visible")
                .path_loss_db,
            expected_loss
        );
        super::select_link_profile(&mut selected, input.target.id, input.source.id);
        assert!(
            selected.unwrap().2.is_none(),
            "a different direction starts a new request"
        );
    }
}

#[cfg(test)]
mod bulk_command_tests;

#[cfg(test)]
mod coverage_population_tests;

#[cfg(test)]
mod viewport_fit_tests;

#[cfg(test)]
mod selection_recency_tests {
    use super::record_selection_recency;
    use std::collections::HashSet;

    #[test]
    fn a_restored_selection_keeps_its_saved_order() {
        let mut recency = vec![3, 1];
        let selected = HashSet::from([1, 3]);
        record_selection_recency(&mut recency, &selected, &HashSet::new());
        assert_eq!(recency, [3, 1]);
    }

    #[test]
    fn new_selections_append_and_deselected_nodes_drop_out() {
        let mut recency = vec![3, 1];
        let previous = HashSet::from([1, 3]);
        let selected = HashSet::from([1, 5, 4]);
        record_selection_recency(&mut recency, &selected, &previous);
        assert_eq!(recency, [1, 4, 5]);
    }
}

#[cfg(test)]
mod calc_frame_tests;
