//! State transitions and background workflows owned by `RidgeCastApp`.
//!
//! Rendering lives under `app::ui`; this module handles persistence,
//! propagation scheduling, coverage jobs, and their result channels.

use eframe::egui;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use walkers::Position;

use crate::app::amateur_ui::AmateurUiState;
use crate::app::{
    CalcMessage, CoverageAlgorithm, CoverageMergeMode, CoverageMode, CoverageUpdate, HexCell,
    LinkSortMode, LinkViewMode, NetworkCommand, NodeIconView, NodeNameView, NodeSortMode,
    NodeSource, NodeSourceType, RidgeCastApp, ViewMode, WindowConfig,
};
use crate::coverage_run::{
    BEST_UNIT_PALETTE, CoverageRunPolicy, Rgba, assign_best_unit_colors_from_adjacency,
};
use crate::engine::terrain::TerrainManager;
use crate::graph::models::{DirectedLink, NodeProfile, ResolvedNodeProfile};
use crate::graph::routing::MeshNetwork;
use crate::map::tiles::MapManager;

/// Assigns IDs for legacy rows whose name hash was zero, before the import edits the mesh.
fn resolve_legacy_import_ids(
    mesh: &mut MeshNetwork,
    nodes: &mut [NodeProfile],
) -> Result<(), String> {
    use std::collections::{HashMap, HashSet};

    let mut assigned: HashMap<_, _> = nodes
        .iter()
        .filter(|node| node.id == 0)
        .map(|node| (node.name.clone(), None))
        .collect();
    if assigned.is_empty() {
        return Ok(());
    }
    let mut missing = assigned.len();
    for node in mesh.nodes() {
        if let Some(id) = assigned.get_mut(&node.name)
            && id.is_none()
        {
            *id = Some(node.id);
            missing -= 1;
            if missing == 0 {
                break;
            }
        }
    }
    let original_next_id = mesh.next_node_id;
    let mut ids = mesh.reserve_node_ids(missing)?;
    if !ids.is_empty() {
        // Non-placeholder rows keep their hashed IDs. Reserve around them even when they
        // do not exist in the live graph yet.
        let fixed_ids: HashSet<_> = nodes
            .iter()
            .filter(|node| node.id != 0)
            .map(|node| node.id)
            .collect();
        for id in &mut ids {
            while fixed_ids.contains(id) {
                match mesh.try_generate_node_id() {
                    Ok(next) => *id = next,
                    Err(error) => {
                        mesh.next_node_id = original_next_id;
                        return Err(error);
                    }
                }
            }
        }
    }
    let mut ids = ids.into_iter();
    for node in nodes.iter_mut().filter(|node| node.id == 0) {
        let assigned = assigned
            .get_mut(&node.name)
            .expect("every placeholder was collected");
        node.id =
            *assigned.get_or_insert_with(|| ids.next().expect("ID reserved for each missing name"));
    }
    Ok(())
}

#[cfg(test)]
mod legacy_site_id_tests {
    use super::*;

    #[test]
    fn an_exhausted_legacy_batch_leaves_every_row_and_existing_node_intact() {
        for has_id_zero in [false, true] {
            let mut mesh = MeshNetwork::new();
            if has_id_zero {
                mesh.add_node(NodeProfile {
                    id: 0,
                    name: "Original".into(),
                    ..Default::default()
                });
            }
            mesh.next_node_id = u32::MAX - 1;
            let mut rows = [
                NodeProfile {
                    name: "New site".into(),
                    ..Default::default()
                },
                NodeProfile {
                    name: "Other site".into(),
                    ..Default::default()
                },
            ];
            let initial = rows.clone();
            assert!(resolve_legacy_import_ids(&mut mesh, &mut rows).is_err());
            assert_eq!(rows, initial);
            assert_eq!(mesh.next_node_id, u32::MAX - 1);
            assert_eq!(mesh.get_node(0).is_some(), has_id_zero);

            mesh.compact_node_ids();
            resolve_legacy_import_ids(&mut mesh, &mut rows).unwrap();
            assert_ne!(rows[0].id, rows[1].id);
            assert!(
                rows.iter()
                    .all(|node| node.id != 0 && mesh.get_node(node.id).is_none())
            );
        }
    }
}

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
/// Returns `Ok(true)` if the file was written and `Ok(false)` if a newer write id already
/// landed, in which case nothing is written.
fn write_network_contents_ordered(
    path: &std::path::Path,
    content: &[u8],
    write_id: u64,
) -> Result<bool, String> {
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
        return Ok(false);
    }
    crate::config::write_settings_atomically(path, content)
        .map_err(|error| format!("Could not write {}: {error}", path.display()))?;
    writes.insert(identity, write_id);
    // New files acquire a canonical identity only after they are written.
    // Record both forms under the write lock so delayed workers find it too.
    if let Ok(canonical) = path.canonicalize() {
        writes.insert(canonical, write_id);
    }
    Ok(true)
}

/// Serializes and atomically writes explicit saves in worker order.
///
/// Blocking disk I/O: call from a worker, never the UI thread. `Ok(false)` means a newer save
/// of the same path had already been written, so this one was dropped.
pub(super) fn write_network_snapshot_ordered(
    path: &std::path::Path,
    state: &crate::graph::routing::MeshState,
    write_id: u64,
) -> Result<bool, String> {
    let _writer = NETWORK_SAVE_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let content = crate::network_file::serialize_network_state(
        &crate::network_file::state_for_project_path(state, path),
        crate::network_file::path_is_json(path),
    )?;
    write_network_contents_ordered(path, content.as_bytes(), write_id)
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
        NetworkCommand::NetworkReplaced { .. } | NetworkCommand::MultipleNodesImported(_) => {
            HistoryPermission::LocalProject
        }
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

/// Evaluates path loss along the path between two resolved nodes.
/// Produces SNR values using the settings captured when this worker was queued.
///
/// Returns `(position, SNR dB)` for each sample after the source, up to `dst` (the source
/// itself is excluded). Blocking terrain and land-cover reads: run on a worker thread.
pub fn evaluate_link_along_path(
    mesh: &MeshNetwork,
    terrain: &TerrainManager,
    lcm: &crate::engine::landcover::LandCoverManager,
    lcc: &crate::engine::landcover::LandCoverConfig,
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    propagation: &crate::engine::propagation::PropagationSettings,
) -> Vec<(Position, f64)> {
    let _download_trigger = crate::engine::download_tracker::set_download_trigger(
        crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
    );
    let mut results = Vec::new();
    let distance_m =
        crate::engine::terrain::haversine_distance_m(src.lat, src.lon, dst.lat, dst.lon);
    // Sample at ~30m intervals (matching SRTM1 native resolution) so narrow hilltops are not
    // smoothed away by under-sampling. Bound the background worker to 300 points.
    let num_points = ((distance_m / 30.0).ceil() as usize).clamp(10, 300);
    let profile = terrain.generate_profile(src.lat, src.lon, dst.lat, dst.lon, num_points, None, 0);
    let (src_site, dst_site) = (
        crate::engine::itm_dsm::Site::new(src),
        crate::engine::itm_dsm::Site::new(dst),
    );
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let plan = crate::engine::itm_dsm::SurfacePlan::cached(
        &[src_site.clone(), dst_site.clone()],
        &[crate::engine::itm_dsm::PlannedLink {
            a: src_site,
            b: dst_site,
            obstructable_spans: vec![(0.0, 1.0)],
        }],
        lcm,
        propagation,
        &cancel,
    );
    let context = plan.prepare(&cancel, false);
    // Cached blob planning can decode a local land-cover tile. Sample only
    // after preparation so cold and warm paths use the same categorical data.
    let mut classes = vec![0; profile.len()];
    let mut clutter = vec![0.0; profile.len()];
    if lcc.enabled && !profile.is_empty() {
        classes =
            lcm.generate_class_profile(src.lat, src.lon, dst.lat, dst.lon, profile.len(), None, 0);
        if classes.len() == profile.len() {
            clutter = classes
                .iter()
                .map(|&class| lcc.clutter_height(class))
                .collect();
        }
    }
    let overlays = context
        .as_ref()
        .map(|context| context.overlays_for_path((src.lat, src.lon), (dst.lat, dst.lon)))
        .unwrap_or_default();
    clutter = crate::engine::itm_dsm::compose_clutter_profile_with_policy(
        &clutter,
        &classes,
        (src.lat, src.lon),
        (dst.lat, dst.lon),
        &overlays,
        propagation.itm_dsm.ground_policy,
    );
    // Bare earth stays bare: measured clutter is charged as traversal loss.
    let step_m = distance_m / (num_points as f64 - 1.0);

    // Use fully-resolved RF parameters (system defaults already merged).
    // Directional antennas are evaluated along the end-to-end bearing; the
    // great-circle heading barely moves across a link of this length, so the
    // intermediate points reuse it.
    let tx_bearing = crate::graph::models::bearing_deg(src.lat, src.lon, dst.lat, dst.lon);
    let rx_bearing = crate::graph::models::bearing_deg(dst.lat, dst.lon, src.lat, src.lon);
    let rx_gain = dst.gain_toward_dbi(rx_bearing);
    let freq_mhz = mesh.frequency_mhz;
    let tx_power = src.tx_power_dbm;
    let tx_gain = src.gain_toward_dbi(tx_bearing);
    let tx_sys_loss = src.system_loss_db;
    let rx_sens = mesh
        .links()
        .find(|link| link.source_id == src.id && link.target_id == dst.id)
        .and_then(|link| link.receiver_noise.as_ref())
        .map_or(dst.rx_sensitivity_dbm, |noise| {
            noise.effective_noise_floor_dbm
        });

    for i in 1..num_points {
        // Evaluate path loss from TX to this intermediate point using the partial elevation profile.
        // Requires at least 2 points for ITM to produce a valid result.
        let partial_profile = &profile[0..=i];
        let tx_clutter = clutter.first().copied().unwrap_or(0.0);
        let rx_clutter = clutter.get(i).copied().unwrap_or(0.0);
        let tx_h = src.height_agl_over(tx_clutter);
        let rx_h = dst.height_agl_over(rx_clutter);
        let loss =
            crate::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
                propagation,
                freq_mhz,
                tx_h,
                rx_h,
                step_m,
                partial_profile,
                crate::engine::propagation::TerminalContext {
                    receiver_at_start: false,
                    endpoints: Some([
                        (src.lat, src.lon),
                        (
                            src.lat + (dst.lat - src.lat) * i as f64 / (num_points - 1) as f64,
                            src.lon + (dst.lon - src.lon) * i as f64 / (num_points - 1) as f64,
                        ),
                    ]),
                    clutter_profile: if propagation.model
                        == crate::engine::propagation::PropagationModel::ItuRP1812Complete
                        && lcc.enabled
                        && classes[..=i].contains(&0)
                    {
                        None
                    } else {
                        Some(&clutter[..=i])
                    },
                    tx_height_agl_m: tx_h,
                    rx_height_agl_m: rx_h,
                    tx_clutter_m: tx_clutter,
                    rx_clutter_m: rx_clutter,
                },
            );
        let foliage = if propagation.uses_legacy_clutter_penalty() {
            crate::engine::itm_dsm::clutter_excess_db_with_settings(
                propagation,
                loss.path_loss_db,
                partial_profile,
                &clutter[0..=i],
                &classes[0..=i],
                crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
                tx_h,
                rx_h,
                step_m,
                freq_mhz,
                lcc,
            )
        } else {
            0.0
        };
        let snr =
            tx_power + tx_gain - tx_sys_loss - loss.path_loss_db - foliage + rx_gain - rx_sens;
        let ratio = i as f64 / (num_points as f64 - 1.0);
        let lat = src.lat + (dst.lat - src.lat) * ratio;
        let lon = src.lon + (dst.lon - src.lon) * ratio;
        results.push((Position::new(lon, lat), snr));
    }

    results
}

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
    /// Initializes a new instance of the `RidgeCastApp`.
    /// Loads the small settings files (cache directory, map, units, terrain, window, sources)
    /// synchronously on the UI thread during startup. The network file and cache budgets are
    /// loaded afterwards through the I/O channel so they never delay the first frame.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // The small settings files below are read here, before the first frame, because the
        // managers and window layout are built from them; deferring them would visibly change
        // the window after it opens. Anything slow (the network file, tile preloads, GPU setup)
        // goes to a worker instead.
        crate::app::ui::fonts::install(&cc.egui_ctx);
        crate::engine::terrain::register_main_thread();
        // Load the custom cache directory from the stable per-user config
        // location (migrating the old working-directory file when present).
        let start_time_cache = std::time::Instant::now();
        let custom_cache_dir = match crate::app::config::load_cache_directory() {
            Ok(Some(value)) => value,
            Ok(None) => String::new(),
            Err(err) => {
                eprintln!("Failed to load cache directory setting: {}", err);
                String::new()
            }
        };
        if !custom_cache_dir.trim().is_empty() {
            println!(
                "[Timing] Loaded cache directory setting from disk (took {} ms)",
                start_time_cache.elapsed().as_millis()
            );
        }
        let cache_override = if custom_cache_dir.trim().is_empty() {
            None
        } else {
            Some(std::path::PathBuf::from(custom_cache_dir.trim()))
        };
        let cache_layout = crate::app::config::CacheLayout::resolve(cache_override.as_deref());
        let cache_startup_error = cache_layout
            .prepare_directories()
            .map(|()| {
                // Budget settings load on the I/O worker. Keep eviction off
                // until that result confirms the user's saved limits.
                cache_layout.activate_with_budgets(Default::default());
            })
            .err()
            .map(|error| {
                format!(
                    "Could not prepare cache directory {}: {error}",
                    cache_layout.root.display()
                )
            });
        println!("Using cache root {}", cache_layout.root.display());
        let mut amateur = AmateurUiState::new(Some(&cache_layout.root));
        amateur.start_bundled_import_if_needed(&cc.egui_ctx);

        if let Some(render_state) = &cc.wgpu_render_state {
            super::gpu_diagnostics::install(render_state);
            crate::map::blend::install(render_state);
        }
        let map_settings = match crate::app::config::load_map_settings() {
            Ok(Some(settings)) => settings,
            Ok(None) => crate::app::config::MapSettings::default(),
            Err(err) => {
                eprintln!("Failed to load map settings: {}", err);
                crate::app::config::MapSettings::default()
            }
        };
        let has_existing_data = crate::app::config::has_existing_application_data();
        let (unit_system, show_first_launch_units) = match crate::app::config::load_unit_system() {
            Ok(Some(units)) => (units, false),
            Ok(None) => (crate::app::units::UnitSystem::Metric, !has_existing_data),
            Err(error) => {
                eprintln!("Failed to load display units: {error}");
                (crate::app::units::UnitSystem::Metric, false)
            }
        };
        let (interface_preferences, show_basic_mode_notice) =
            crate::app::config::resolve_startup_interface_preferences(
                crate::app::config::load_interface_preferences(),
                has_existing_data,
            );
        amateur.show_overlay = map_settings.show_amateur_overlay;
        amateur.color_mode = map_settings.amateur_color_mode;
        amateur.show_callsigns = map_settings.show_amateur_callsigns;
        let mut map_manager = MapManager::new(
            cc.egui_ctx.clone(),
            Some(cache_layout.map_tiles.clone()),
            map_settings.base_map,
        );

        // The startup network is loaded after construction through the I/O
        // channel, keeping file reads and YAML parsing out of the first frame.
        let mesh = MeshNetwork::new();

        let recent_networks = match crate::app::config::load_recent_networks() {
            Ok(Some(networks)) => networks,
            Ok(None) => Vec::new(),
            Err(err) => {
                eprintln!("Failed to load recent networks: {err}");
                Vec::new()
            }
        };

        let site_finder_settings = match crate::app::config::load_site_finder_settings() {
            Ok(Some(settings)) => settings,
            Ok(None) => crate::app::config::SiteFinderSettings::default(),
            Err(err) => {
                eprintln!("Failed to load Site Finder settings: {}", err);
                crate::app::config::SiteFinderSettings::default()
            }
        };

        let propagation_settings = match crate::app::config::load_propagation_settings() {
            Ok(Some(settings)) => settings,
            Ok(None) => crate::engine::propagation::PropagationSettings::default(),
            Err(err) => {
                eprintln!("Failed to load propagation settings: {err}");
                crate::engine::propagation::PropagationSettings::default()
            }
        };
        let (propagation_settings, p1812_recovery) = propagation_settings.restored_for_desktop();
        let p1812_draft = propagation_settings.p1812_complete.clone();
        crate::engine::propagation::configure(propagation_settings.clone());

        // A saved palette that somehow ended up empty falls back to the built-in one; the
        // coloring pass requires at least one entry.
        let best_unit_palette = match crate::app::config::load_best_unit_palette() {
            Ok(Some(palette)) if !palette.is_empty() => palette,
            Ok(_) => BEST_UNIT_PALETTE.to_vec(),
            Err(err) => {
                eprintln!("Failed to load Best Unit palette: {}", err);
                BEST_UNIT_PALETTE.to_vec()
            }
        };

        let (cov_tx, cov_rx) = std::sync::mpsc::sync_channel(COVERAGE_CHANNEL_CAPACITY);
        let (site_tx, site_rx) = crate::site_results::latest_channel();
        // Restore the terrain source selection from the last run; fall back to
        // defaults (10m S3 mirror) on first run or an unreadable file.
        let terrain_config = std::fs::read_to_string("terrain_config.json")
            .ok()
            .and_then(|c| {
                serde_json::from_str::<crate::engine::terrain::TerrainManagerConfig>(&c).ok()
            });
        let terrain_manager = Arc::new(match terrain_config {
            Some(cfg) => {
                println!("[Timing] Loaded terrain_config.json from disk");
                TerrainManager::with_config(Some(cache_layout.terrain.clone()), cfg)
            }
            None => TerrainManager::new(Some(cache_layout.terrain.clone())),
        });

        let land_cover_manager = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
            cache_layout.land_cover.clone(),
        )));
        land_cover_manager.preload_cached_tiles();

        let population_sources = match crate::app::config::load_population_sources() {
            Ok(Some(sources)) => sources,
            Ok(None) => crate::engine::geodata_sources::default_population_sources(),
            Err(error) => {
                eprintln!("Failed to load population source preferences: {error}");
                crate::engine::geodata_sources::default_population_sources()
            }
        };
        let population_manager =
            Arc::new(crate::engine::population::PopulationManager::with_sources(
                Some(cache_layout.population.clone()),
                population_sources,
            ));
        population_manager.preload_cached_tiles();

        let water_vector = Arc::new(crate::map::water_vector::WaterVectorService::new(
            cache_layout.root.clone(),
            cc.egui_ctx.clone(),
        ));
        map_manager.srtm_tiles = Some(
            crate::map::srtm::SrtmTiles::new(terrain_manager.clone(), cc.egui_ctx.clone())
                .with_land_cover(land_cover_manager.clone())
                .with_water(water_vector.clone()),
        );
        map_manager.land_cover_tiles = Some(crate::map::landcover::LandCoverTiles::new(
            land_cover_manager.clone(),
            cc.egui_ctx.clone(),
        ));
        map_manager.dsm_tiles = Some(crate::map::dsm::DsmTiles::new(cc.egui_ctx.clone()));

        let (gpu_tx, gpu_rx) = std::sync::mpsc::channel();
        crate::engine::gpu::GpuEngine::spawn_initialization(gpu_tx);

        let start_time_win = std::time::Instant::now();
        let mut win_config = None;
        if let Ok(content) = std::fs::read_to_string("window_config.json")
            && let Ok(cfg) = serde_json::from_str::<WindowConfig>(&content)
        {
            win_config = Some(cfg);
            println!(
                "[Timing] Loaded window_config.json from disk (took {} ms)",
                start_time_win.elapsed().as_millis()
            );
        }

        let (io_tx, io_rx) = std::sync::mpsc::channel();
        let (link_eval_tx, link_eval_rx) = std::sync::mpsc::channel();
        let coverage_hex_resolution_m = mesh.config.coverage_hex_resolution_m;
        let coverage_range_m = mesh.config.coverage_range_m;

        let mut app = Self {
            map_manager,
            terrain_manager,
            mesh,
            amateur,
            population_manager,
            coverage_population: None,
            coverage_population_rx: None,
            coverage_population_data_revision: 0,
            ambient_noise_population_data_revision: 0,
            coverage_free_space_centers: Default::default(),
            shortname: crate::graph::models::ShortnameSettings {
                // The slider's range; a hand-edited file cannot go outside it.
                max_len: map_settings.shortname_max_len.clamp(2, 20),
                fallback: map_settings.shortname_fallback,
                region: map_settings.shortname_region.clone(),
            },
            selected_nodes: std::collections::HashSet::new(),
            prev_selected_nodes: std::collections::HashSet::new(),
            selected_node_recency: Vec::new(),
            prev_selected_hams: std::collections::HashSet::new(),
            evaluate_link: None,
            editing_node: None,
            bulk_editing_nodes: None,
            hovered_link: None,
            hovered_link_is_preview: false,
            selected_link: None,
            selected_link_eval: None,
            link_profile_job: None,
            link_profile_status: String::new(),
            link_profile_snapshot: None,
            link_profile_generation: 0,
            link_profile_accepted_token: None,
            link_profile_ui: Default::default(),
            link_profile_settings: crate::config::load_link_profile_settings()
                .unwrap_or_else(|error| {
                    eprintln!("Could not load Link Profile settings: {error}");
                    None
                })
                .unwrap_or_default(),
            link_profile_export_rx: None,
            link_profile_export_status: String::new(),
            preview_link_eval: None,
            link_eval_rx: Some(link_eval_rx),
            link_eval_tx,
            link_eval_pending: std::collections::HashMap::new(),
            link_profile_identity: None,
            link_profile_failed: false,
            solve_height_identity: None,
            height_solve_request: None,
            height_proposal: None,
            height_proposal_rx: None,
            ruler_points: Vec::new(),
            map_terrain_queries: Default::default(),
            fit_coverage_job: None,
            ruler_anchor_press: None,
            ruler_profile: None,
            ruler_profile_rx: None,
            ruler_profile_cancel: None,
            ruler_profile_revision: 0,
            ruler_profile_pending_revision: None,
            ruler_profile_visible: false,
            solve_height_state: crate::app::solve_height::SolveHeightState::default(),
            selected_link_details: None,
            updates: crate::app::updates::UpdaterUi::default(),
            selected_link_details_rx: None,
            selected_link_details_pending: None,
            view_mode: ViewMode::Global,
            node_icon_view: NodeIconView::ConnectivityHealth,
            neighbor_filter: None,
            centrality_cache: std::collections::HashMap::new(),
            site_score_cache: NodeSiteScoreCaches::default(),
            independent_paths: Default::default(),
            show_independent_paths: map_settings.show_independent_paths,
            hop_distance_cache: Default::default(),
            graph_color_cache: Default::default(),
            connectivity_cache: Default::default(),
            node_rows: Default::default(),
            node_sort_scores: Default::default(),
            range_ring_cache: Default::default(),
            show_settings_window: false,
            unit_system,
            show_first_launch_units,
            interface_preferences,
            show_basic_mode_notice,
            current_network_path: None,
            last_window_title: crate::app::window_title(None),
            network_document: Default::default(),
            document_save: Default::default(),
            online_networks: Default::default(),
            menu_files: Default::default(),
            node_health: Default::default(),
            prewarm_gate: Default::default(),
            network_close_rx: None,
            show_terrain_settings_window: false,
            show_layers_drawer: map_settings.show_layers_drawer,
            layers_drawer_pinned: map_settings.layers_drawer_pinned,
            source_tests: super::source_tests::SourceTests::default(),
            show_gis_export_dialog: false,
            geojson_link_dialog: None,
            gis_export_options: crate::app::gis_export::GisExportOptions::default(),
            gis_export_rx: None,
            gis_export_status: None,
            gis_export_control: Default::default(),
            web_map_export: Default::default(),
            vector_overlays: Vec::new(),
            vector_import: Default::default(),
            vector_render: Default::default(),
            azimuth_targets: Default::default(),
            clipboard_tasks: Default::default(),
            coverage_edit_baseline: None,
            project_bundle: Default::default(),
            local_data: Default::default(),
            task_readiness: Default::default(),
            propagation_settings,
            p1812_draft,
            p1812_recovery,

            node_name_view: NodeNameView::FullNames,
            link_view_mode: LinkViewMode::FadeMargin,
            link_display: Default::default(),
            custom_cache_dir: custom_cache_dir.trim().to_string(),
            active_cache_root: cache_layout.root.clone(),
            water_vector,
            site_finder_water_snapshot: Default::default(),
            global_snr_threshold: 0.0,
            link_sort_mode: LinkSortMode::Distance,
            node_sort_mode: NodeSortMode::Alphabetical,
            recent_networks,

            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            node_edit_baseline: None,
            node_attribute_edit: None,
            systems_edit_baseline: None,
            calc_rx: None,
            calc_cancel: None,
            ambient_noise_results: std::collections::HashMap::new(),
            site_score_rx: None,
            coverage_tx: cov_tx,
            height_study: Default::default(),
            coverage_rx: cov_rx,
            coverage_cancel_flag: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            coverage_cache: std::sync::Arc::new(Vec::new()),
            coverage_visual_style: None,
            pending_coverage_visual_style: None,
            coverage_cache_mgr: std::sync::Arc::new(std::sync::Mutex::new(
                crate::engine::coverage_cache::CoverageCache::new(&cache_layout.root),
            )),
            coverage_filter_points: std::sync::Arc::new(Vec::new()),
            coverage_filter_revision: 0,
            best_unit_node_colors: std::collections::HashMap::new(),
            best_unit_adjacency: std::collections::HashMap::new(),
            best_unit_palette,
            show_best_unit_palette_window: false,
            coverage_mesh_cache: Default::default(),
            coverage_hover: Default::default(),
            pending_coverage_update: None,
            coverage_palette_pending: false,
            previous_coverage_cache: std::sync::Arc::new(Vec::new()),
            processed_coverage_cache: None,
            coverage_visual_rx: None,
            coverage_visual_cancel: Default::default(),
            previous_coverage_mesh_cache: Default::default(),
            coverage_cache_complete: true,
            active_coverage_version: 0,
            coverage_algorithm: CoverageAlgorithm::VertexGrid,
            coverage_all_sites: false,
            coverage_request_preview: false,
            coverage_display_preview: false,
            coverage_canceled: false,
            coverage_backend: Default::default(),
            coverage_run_algorithm: CoverageAlgorithm::RadialSweep,
            coverage_eta: Default::default(),
            coverage_node_progress: (0, 0),
            coverage_start_time: None,
            is_calculating_coverage: false,
            node_work: Default::default(),
            coverage_phases: Default::default(),
            link_phases: Default::default(),
            is_calculating: false,
            links_superseded: false,
            calc_progress: 0.0,
            calc_start_time: None,
            calc_status: String::new(),
            link_lidar_storage: std::sync::Arc::new(std::sync::Mutex::new(None)),
            coverage_lidar_storage: std::sync::Arc::new(std::sync::Mutex::new(None)),
            show_calculation_dialog: false,
            calculations_stopped: false,
            io_tx: Some(io_tx),
            io_rx: Some(io_rx),
            coverage_workspace_ready: false,
            test_node: crate::coverage_workspace::default_coverage_test_node(),
            coverage_mode: CoverageMode::TxCoverage,
            coverage_hex_resolution_m,
            coverage_range_m,
            coverage_merge_mode: CoverageMergeMode::MaxFadeMargin,
            coverage_opacity: map_settings.coverage_opacity,
            coverage_blend_mode: map_settings.coverage_blend_mode,
            show_fade_margin_window: false,
            show_network_frequency_window: false,
            frequency_draft: None,
            show_ambient_noise_window: false,
            coverage_angular_resolution_deg: 1.0,
            coverage_blur_radius: 1,
            coverage_use_patterns: false,
            coverage_min_cluster_size: 1,
            dragging_node: None,
            lasso_points: None,
            show_new_network_confirm: false,
            show_delete_nodes_confirm: None,
            compaction_warning_dismissed: false,
            show_systems_manager: false,
            show_node_groups_window: false,
            groups_edit_baseline: None,
            new_group_name_draft: String::new(),
            node_group_editor: Default::default(),
            node_editor_new_group_draft: String::new(),
            new_group_color_enabled: true,
            new_group_color_draft: crate::graph::models::NodeGroup::DEFAULT_COLORS[0],
            node_group_filter: crate::app::NodeGroupFilter::All,
            node_list_group_by_group: false,
            bulk_add_group_target: Default::default(),
            file_import_group_target: Default::default(),
            online_import_group_target: Default::default(),
            node_import_report: None,
            show_rm_warnings: None,
            rm_import_collisions: None,
            rm_import_no_changes: None,
            network_merge_report: None,
            migration_warning: None,
            error_dialog: cache_startup_error,
            settings_save_state: Default::default(),
            cache_budget_state: crate::app::CacheBudgetState {
                loading: true,
                ..Default::default()
            },
            use_gpu_acceleration: false, // Initially false until loaded
            gpu_engine: None,
            gpu_engine_rx: Some(gpu_rx),
            has_received_first_chunk_for_version: true,

            context_menu_target_node: None,
            context_menu_target_link: None,
            context_menu_target_link_is_preview: false,
            context_menu_target_result: None,
            context_menu_site_pending: false,
            context_menu_pointer_pos: None,
            context_menu_location: None,
            context_menu_hovered_coverage: Default::default(),

            performance: crate::performance::PerformanceService::new(crate::app::repaint_wake(
                &cc.egui_ctx,
            )),
            show_performance_window: false,
            show_site_finder_window: false,
            site_workbench: Default::default(),
            site_finder_exclude_fully_water: site_finder_settings.exclude_fully_water,
            site_finder_guide_auto_show: site_finder_settings.guide_auto_show,
            visible_bounds: None,
            map_viewport_size: None,
            map_guide: crate::app::ui::companion_guide::CompanionGuide::new("map", "guide"),
            map_guide_auto_show: map_settings.guide_auto_show,
            node_guide: crate::app::ui::companion_guide::CompanionGuide::new("node", "guide"),
            node_guide_auto_show: map_settings.node_guide_auto_show,
            tool_guides: Default::default(),
            tool_guide_auto_show: map_settings.tool_guide_auto_show,
            site_finder_suppression_work: Default::default(),
            site_finder_display_suppression: None,
            site_finder_radio: site_finder_settings.radio.clone(),
            site_finder_scan_coverage: None,
            site_finder_scan_assumptions: None,
            site_finder_completed_assumptions: None,
            site_finder_results_revision: 0,
            site_finder_top_sites: Default::default(),
            site_finder_hover_index: Default::default(),
            site_finder_results: std::sync::Arc::new(Default::default()),
            site_finder_overlay_results: std::sync::Arc::new(Default::default()),
            site_finder_overlay_baseline: 0,
            site_finder_scan_is_overlay: false,
            site_finder_scan_uses_gpu: false,
            site_finder_scan_range_m: 0.0,
            site_finder_scan_resolution_m: site_finder_settings.resolution_m,
            site_finder_perf_cpu: None,
            site_finder_perf_gpu: None,
            site_finder_terrain_estimate: None,
            site_finder_terrain_estimate_rx: None,
            site_finder_terrain_estimate_generation: Arc::new(AtomicU64::new(0)),
            site_finder_terrain_estimate_version: 0,
            site_finder_export_rx: None,
            site_finder_export_control: Default::default(),
            site_finder_export_status: None,
            site_finder_import_epoch: 0,
            site_finder_import_rx: None,
            highlighted_site: None,
            site_finder_progress: 0.0,
            site_finder_status: "Ready".to_string(),
            site_finder_population_ui: Default::default(),
            site_finder_start_time: None,
            site_finder_resolution_m: site_finder_settings.resolution_m,
            site_finder_show_resolution_preview: true,
            site_finder_recursion: site_finder_settings.recursion,
            site_finder_current_recursion: 0,
            site_finder_tx: site_tx,
            site_finder_rx: site_rx,
            site_finder_version: 0,
            site_finder_opacity: site_finder_settings.opacity,
            site_finder_blend_mode: site_finder_settings.blend_mode,
            site_finder_cancel_flag: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            site_finder_raster: None,
            site_finder_raster_multiply_pixels: None,
            site_finder_raster_size: [0, 0],
            site_finder_raster_bounds: None,
            site_finder_vector_cache: None,
            site_finder_vector_work: Default::default(),
            site_finder_raster_work: Default::default(),
            site_finder_render_revision: 0,
            site_finder_skip_existing_coverage: site_finder_settings.skip_existing_coverage,
            site_finder_existing_coverage_threshold: site_finder_settings
                .existing_coverage_threshold,
            site_finder_jealousy: site_finder_settings.jealousy,
            site_finder_show_results_overlay: true,
            site_finder_use_land_cover: site_finder_settings.use_land_cover,
            site_finder_grade_by_population: site_finder_settings.grade_by_population,
            site_finder_factor_in_ambient_noise: site_finder_settings.factor_in_ambient_noise,
            site_finder_water_weight: site_finder_settings.water_weight,
            site_finder_coastline_attenuation: site_finder_settings.coastline_attenuation,
            site_finder_water_coastline_distance_km: site_finder_settings
                .water_coastline_distance_km,
            site_finder_cluster_radius: site_finder_settings.cluster_radius,
            site_finder_sample_mode: site_finder_settings.sample_mode,
            terrain_blend_mode: map_settings.terrain_blend_mode,
            terrain_opacity: map_settings.terrain_opacity,
            show_srtm_options: map_settings.show_terrain_overlay,
            srtm_options: crate::map::srtm::SrtmRenderOptions::default(),
            show_terrain_status_overlay: true,
            tile_manager: crate::app::ui::tile_manager::TileManagerState::default(),
            prefetch_coverage_terrain: true,
            show_download_area_confirm: None,
            show_land_cover_download_area_confirm: None,
            pending_coverage_request: None,
            pending_coverage_terrain: None,
            download_area_count_rx: None,
            land_cover_download_area_count_rx: None,
            offline_area: crate::app::offline_area::OfflineArea::default(),
            last_prefetch_poll: None,
            last_terrain_data_version: 0,
            terrain_refresh_pending_since: None,
            land_cover_manager: land_cover_manager.clone(),
            land_cover_config: crate::engine::landcover::LandCoverConfig::default(),
            clutter_height_draft: None,
            show_land_cover_settings: false,
            show_land_cover_overlay: map_settings.show_land_cover_overlay,
            land_cover_blend_mode: map_settings.land_cover_blend_mode,
            land_cover_opacity: map_settings.land_cover_opacity,
            show_dsm_overlay: map_settings.show_dsm_overlay,
            dsm_blend_mode: map_settings.dsm_blend_mode,
            dsm_overlay_opacity: map_settings.dsm_overlay_opacity,
            dsm_draw_mode: map_settings.dsm_draw_mode,

            show_add_node_dialog: false,
            add_node_lat: String::new(),
            add_node_lon: String::new(),
            show_bulk_add_nodes_dialog: false,
            bulk_add_mode: crate::app::bulk_parse::BulkAddMode::TagPattern,
            bulk_add_pattern: "$lat, $long".to_string(),
            bulk_add_regex: r"(?<lat>[-+]?\d+(?:\.\d+)?)\s*,\s*(?<lon>[-+]?\d+(?:\.\d+)?)"
                .to_string(),
            bulk_add_regex_options: Default::default(),
            bulk_add_text: String::new(),
            bulk_add_tag_filter: String::new(),
            bulk_add_caret: None,
            bulk_add_regex_caret: None,
            bulk_add_table: Default::default(),
            bulk_add_columns_source: None,
            bulk_add_manager: crate::app::bulk_parse::BulkParseManager::new("$lat, $long"),
            bulk_add_submit: None,
            flash_test_node_until: None,

            node_sources: {
                let default_sources = vec![
                    NodeSource {
                        name: "LetsMesh".to_string(),
                        url: "https://api.letsmesh.net/api/nodes".to_string(),
                        source_type: NodeSourceType::LetsMeshApi,
                        enabled: true,
                    },
                    NodeSource {
                        name: "Cascadia Mesh".to_string(),
                        url: "https://analyzer.cascadiamesh.org/api/nodes?limit=5000".to_string(),
                        source_type: NodeSourceType::CoreScopeApi,
                        enabled: true,
                    },
                ];
                let start_time_src = std::time::Instant::now();
                if let Ok(data) = std::fs::read_to_string("node_sources.json") {
                    let res = serde_json::from_str(&data).unwrap_or(default_sources);
                    println!(
                        "[Timing] Loaded node_sources.json from disk (took {} ms)",
                        start_time_src.elapsed().as_millis()
                    );
                    res
                } else {
                    default_sources
                }
            },
            show_node_sources_window: false,
            analysis: crate::app::ui::analysis_panel::AnalysisUiState::default(),
            coverage_reports: Default::default(),
            packet_delivery: Default::default(),
            repeater_path: Default::default(),
            show_about_window: false,
            show_downloads_dialog: false,
            selected_download_id: None,
            selected_download_bounds: None,
            import_filter_regions: String::from("PNW"),
            import_filter_viewport: false,
            import_filter_distance: true,
            import_filter_distance_km: 500.0,
            import_role_system_repeater: "".to_string(),
            import_role_system_room: "IGNORE".to_string(),
            import_role_system_companion: "IGNORE".to_string(),
            import_role_system_sensor: "IGNORE".to_string(),
            import_keep_regionless: false,
            importing_nodes: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            import_cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fetched_nodes: std::sync::Arc::new(std::sync::Mutex::new(None)),
            fetch_error: std::sync::Arc::new(std::sync::Mutex::new(None)),
            import_status_logs: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            needs_initial_resize: win_config.is_none(),
            last_window_width: win_config.as_ref().map(|c| c.width).unwrap_or(1024.0),
            last_window_height: win_config.as_ref().map(|c| c.height).unwrap_or(768.0),
            last_window_maximized: win_config.as_ref().map(|c| c.maximized).unwrap_or(false),
            window_config_dirty_time: None,
            needs_initial_fit: None,
        };

        if let Some((min_lon, max_lon, min_lat, max_lat)) = app.active_nodes_bounds() {
            app.fit_bounds(min_lon, max_lon, min_lat, max_lat);
            app.needs_initial_fit = Some((min_lon, max_lon, min_lat, max_lat));
        } else {
            app.map_manager
                .memory
                .center_at(super::default_map_center());
            let _ = app.map_manager.memory.set_zoom(11.0);
        }

        app.trigger_recalculation(&cc.egui_ctx, None);
        app.reset_network_document();
        app.load_startup_network_async();
        app.load_cache_budgets_async(&cc.egui_ctx);

        app
    }

    /// Queues `write` on `queue`, where a newer request for the same file replaces an older
    /// pending one. `write` runs on the save worker, not the UI thread; its outcome comes back as
    /// `IoMessage::SettingsSaveFinished`, tagged with a generation so stale results are ignorable.
    fn queue_settings_save<F>(
        &mut self,
        kind: crate::app::SettingsSaveKind,
        queue: &'static LatestConfigSave,
        write: F,
    ) where
        F: FnOnce() -> std::io::Result<()> + Send + 'static,
    {
        let generation = self.settings_save_state.begin(kind);
        let tx = self.io_tx.clone();
        queue.schedule(move || {
            let result = write().map_err(|error| crate::save_diagnostics::diagnose(&error));
            if let Err(error) = &result {
                eprintln!("Failed to save {}: {error}", kind.label());
            }
            if let Some(tx) = tx {
                let _ = tx.send(crate::app::IoMessage::SettingsSaveFinished(
                    kind, generation, result,
                ));
            }
        });
    }

    fn queue_window_config_save(&mut self, cfg: WindowConfig) {
        self.queue_settings_save(
            crate::app::SettingsSaveKind::WindowConfig,
            &WINDOW_CONFIG_SAVE,
            move || {
                let content = serde_json::to_vec(&cfg)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                crate::app::config::write_settings_atomically(
                    std::path::Path::new("window_config.json"),
                    &content,
                )
            },
        );
    }

    pub(crate) fn save_local_sources(&mut self) {
        self.invalidate_link_profile_sources();
        self.amateur.land_cover_revision = self.amateur.land_cover_revision.wrapping_add(1);
        let sources = self.land_cover_config.clone();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::LocalSources,
            &LOCAL_SOURCES_SAVE,
            move || {
                let content = serde_json::to_vec_pretty(&sources).map_err(std::io::Error::other)?;
                crate::app::config::write_settings_atomically(
                    std::path::Path::new("landcover_sources.json"),
                    &content,
                )
            },
        );
    }

    pub(crate) fn refresh_propagation_results(&mut self, ctx: &egui::Context) {
        self.preview_link_eval = None;
        self.selected_link_eval = None;
        self.selected_link_details = None;
        self.invalidate_site_rankings();
        self.site_finder_suppression_work.cancel();
        self.site_finder_vector_work.cancel();
        self.site_finder_raster_work.cancel();
        if self.site_finder_start_time.take().is_some() {
            self.site_finder_version = self.site_finder_version.wrapping_add(1);
            self.site_finder_cancel_flag.store(
                self.site_finder_version,
                std::sync::atomic::Ordering::SeqCst,
            );
            (self.site_finder_tx, self.site_finder_rx) = crate::site_results::latest_channel();
        }
        self.site_finder_status = "Propagation inputs changed. Run a new scan.".into();
        self.site_finder_results = Arc::new(Default::default());
        self.site_finder_overlay_results = Arc::new(Default::default());
        self.site_finder_completed_assumptions = None;
        self.site_workbench.shortlist.clear();
        self.highlighted_site = None;
        self.trigger_recalculation(ctx, None);
        self.trigger_coverage_for_selection(ctx, false);
    }
    pub(crate) fn set_work_offline(&mut self, offline: bool) {
        self.terrain_manager.set_downloads_offline(offline);
        self.save_terrain_config();
    }

    pub(crate) fn save_terrain_config(&mut self) {
        self.invalidate_link_profile_sources();
        let config = self.terrain_manager.config();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::Terrain,
            &TERRAIN_CONFIG_SAVE,
            move || {
                let json = serde_json::to_vec_pretty(&config)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                crate::app::config::write_settings_atomically(
                    std::path::Path::new("terrain_config.json"),
                    &json,
                )
            },
        );
    }

    pub(crate) fn save_map_settings(&mut self) {
        let settings = crate::app::config::MapSettings {
            show_layers_drawer: self.show_layers_drawer,
            layers_drawer_pinned: self.layers_drawer_pinned,
            base_map: self.map_manager.base_map,
            terrain_blend_mode: self.terrain_blend_mode,
            terrain_opacity: self.terrain_opacity,
            show_terrain_overlay: self.show_srtm_options,
            land_cover_blend_mode: self.land_cover_blend_mode,
            land_cover_opacity: self.land_cover_opacity,
            show_land_cover_overlay: self.show_land_cover_overlay,
            coverage_blend_mode: self.coverage_blend_mode,
            coverage_opacity: self.coverage_opacity,
            dsm_blend_mode: self.dsm_blend_mode,
            dsm_overlay_opacity: self.dsm_overlay_opacity,
            dsm_draw_mode: self.dsm_draw_mode,
            show_dsm_overlay: self.show_dsm_overlay,

            show_amateur_overlay: self.amateur.show_overlay,
            amateur_color_mode: self.amateur.color_mode,
            show_amateur_callsigns: self.amateur.show_callsigns,
            shortname_max_len: self.shortname.max_len,
            shortname_fallback: self.shortname.fallback,
            shortname_region: self.shortname.region.clone(),
            guide_auto_show: self.map_guide_auto_show,
            node_guide_auto_show: self.node_guide_auto_show,
            tool_guide_auto_show: self.tool_guide_auto_show.clone(),
            show_independent_paths: self.show_independent_paths,
        };
        self.queue_settings_save(
            crate::app::SettingsSaveKind::Map,
            &MAP_SETTINGS_SAVE,
            move || crate::app::config::save_map_settings(settings),
        );
    }

    pub(crate) fn save_unit_system(&mut self) {
        let units = self.unit_system;
        self.queue_settings_save(
            crate::app::SettingsSaveKind::Units,
            &UNIT_SYSTEM_SAVE,
            move || crate::app::config::save_unit_system(units),
        );
    }

    pub(crate) fn save_interface_preferences(&mut self) {
        let prefs = self.interface_preferences.clone();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::InterfacePreferences,
            &INTERFACE_PREFERENCES_SAVE,
            move || crate::app::config::save_interface_preferences(&prefs),
        );
    }

    /// Switches the active interface mode while preserving saved project data and closing
    /// advanced-only windows or transient overlays when entering a simpler surface level.
    pub(crate) fn set_interface_mode(
        &mut self,
        mode: crate::app::InterfaceMode,
        ctx: &egui::Context,
    ) {
        let mut preferences = self.interface_preferences.clone();
        preferences.set_mode(mode);
        self.apply_interface_preferences(preferences, ctx);
    }

    pub(crate) fn apply_interface_preferences(
        &mut self,
        preferences: crate::app::config::InterfacePreferences,
        ctx: &egui::Context,
    ) {
        let previous_coverage_question = self.effective_coverage_merge_mode();
        self.interface_preferences = preferences;
        self.show_basic_mode_notice = false;
        self.save_interface_preferences();

        if !self
            .surface_level(crate::app::UiSurface::MenuBar)
            .allows(crate::app::InterfaceLevel::Advanced)
        {
            self.show_performance_window = false;
            self.show_terrain_settings_window = false;
            self.show_land_cover_settings = false;
            self.show_ambient_noise_window = false;
            self.show_best_unit_palette_window = false;
            self.link_display.window_open = false;
            self.show_node_sources_window = false;
            self.amateur.show_window = false;
            self.repeater_path.open = false;
            self.offline_area.open = false;
            self.local_data.open = false;
            self.task_readiness.open = false;
            self.height_study.show_impact = false;
            if self.tile_manager.active {
                self.set_tile_manager_mode(false, ctx);
            }
        }

        if !self
            .surface_level(crate::app::UiSurface::MapViewport)
            .allows(crate::app::InterfaceLevel::Advanced)
        {
            self.neighbor_filter = None;
            self.amateur.selected.clear();
            self.amateur.candidate_links.clear();
        }

        if !self
            .surface_level(crate::app::UiSurface::CoveragePanel)
            .allows(crate::app::InterfaceLevel::Advanced)
        {
            self.flash_test_node_until = None;
        }
        if self.effective_coverage_merge_mode() != previous_coverage_question
            && (!self.coverage_cache.is_empty() || !self.selected_nodes.is_empty())
        {
            self.trigger_coverage_for_selection(ctx, false);
        }

        ctx.request_repaint();
    }

    /// Changes the display preference. Distance and height controls convert on edit.
    pub(crate) fn apply_unit_system(&mut self, units: crate::app::units::UnitSystem) {
        let was_first_launch = self.show_first_launch_units;
        if self.unit_system == units && !was_first_launch {
            return;
        }
        self.unit_system = units;
        self.show_first_launch_units = false;
        self.save_unit_system();
        if was_first_launch {
            self.save_interface_preferences();
        }
    }

    pub(crate) fn site_finder_settings(&self) -> crate::app::config::SiteFinderSettings {
        crate::app::config::SiteFinderSettings {
            radio: self.site_finder_radio.clone(),
            exclude_fully_water: self.site_finder_exclude_fully_water,
            guide_auto_show: self.site_finder_guide_auto_show,
            resolution_m: self.site_finder_resolution_m,
            recursion: self.site_finder_recursion,
            opacity: self.site_finder_opacity,
            blend_mode: self.site_finder_blend_mode,
            jealousy: self.site_finder_jealousy,
            cluster_radius: self.site_finder_cluster_radius,
            use_land_cover: self.site_finder_use_land_cover,
            grade_by_population: self.site_finder_grade_by_population,
            factor_in_ambient_noise: self.site_finder_factor_in_ambient_noise,
            water_weight: self.site_finder_water_weight,
            coastline_attenuation: self.site_finder_coastline_attenuation,
            water_coastline_distance_km: self.site_finder_water_coastline_distance_km,
            sample_mode: self.site_finder_sample_mode,
            skip_existing_coverage: self.site_finder_skip_existing_coverage,
            existing_coverage_threshold: self.site_finder_existing_coverage_threshold,
        }
    }

    /// The SNR at or above which Site Finder treats a point as already served,
    /// or `None` when scans should not filter against existing coverage.
    pub(crate) fn site_finder_coverage_cutoff(&self) -> Option<f64> {
        self.site_finder_skip_existing_coverage.then(|| {
            self.site_finder_existing_coverage_threshold.cutoff_db(
                self.mesh.config.snr_color_good,
                self.mesh.config.snr_color_fair,
                self.mesh.config.snr_color_marginal,
            )
        })
    }

    /// Existing coverage for a Site Finder scan to filter against. Only the
    /// shared point list is cloned here; binning happens on the scan worker.
    pub(crate) fn site_finder_existing_coverage(
        &self,
    ) -> Option<crate::engine::site_finder::ExistingCoverageSource> {
        let cutoff_db = self.site_finder_coverage_cutoff()?;
        let source = self.current_full_coverage()?;
        Some(crate::engine::site_finder::ExistingCoverageSource {
            points: self.coverage_filter_points.clone(),
            resolution_m: source.grid_resolution_m.max(10.0),
            cutoff_db,
        })
    }

    pub(crate) fn save_site_finder_settings(&mut self) {
        let settings = self.site_finder_settings();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::SiteFinder,
            &SITE_FINDER_SETTINGS_SAVE,
            move || crate::app::config::save_site_finder_settings(settings),
        );
    }

    pub(crate) fn save_population_sources(&mut self) {
        self.invalidate_link_profile_sources();
        let sources = self.population_manager.sources();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::PopulationSources,
            &POPULATION_SOURCES_SAVE,
            move || crate::app::config::save_population_sources(&sources),
        );
    }

    pub(crate) fn save_cache_budgets(&mut self, budgets: crate::engine::disk_cache::CacheBudgets) {
        self.cache_budget_state.pending_budgets = Some(budgets);
        self.queue_settings_save(
            crate::app::SettingsSaveKind::CacheBudgets,
            &CACHE_BUDGETS_SAVE,
            move || crate::app::config::save_cache_budgets(budgets),
        );
    }

    /// Reads the saved cache budgets on a worker and reports them via `CacheBudgetsLoaded`.
    /// Until that arrives, `new` leaves cache eviction off so default limits cannot evict data.
    fn load_cache_budgets_async(&mut self, ctx: &egui::Context) {
        let Some(tx) = self.io_tx.clone() else {
            return;
        };
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let activation = crate::app::config::load_cache_budget_activation();
            if let Some(warning) = &activation.warning {
                eprintln!("Failed to load geodata cache budgets: {warning}");
            }
            let _ = tx.send(crate::app::IoMessage::CacheBudgetsLoaded(activation));
            ctx.request_repaint();
        });
    }

    pub(crate) fn cache_directory_pending(&self) -> bool {
        self.settings_save_state
            .pending
            .contains(&crate::app::SettingsSaveKind::CacheDirectory)
    }

    fn cache_source_revisions(&self) -> (u64, u64) {
        (
            self.terrain_manager.local_source_store().revision(),
            self.land_cover_manager.worldcover_configuration_revision(),
        )
    }

    /// Prepares the target and its registered rasters before changing the active layout.
    pub(crate) fn prepare_cache_directory(&mut self) {
        if self.cache_directory_pending() || !self.local_data.ready_for_cache_change() {
            return;
        }
        let value = self.custom_cache_dir.clone();
        let source_revisions = self.cache_source_revisions();
        let terrain_config = self.terrain_manager.config();
        let terrain = self.terrain_manager.clone();
        let land_cover = self.land_cover_manager.clone();
        let worldcover_sources = self.land_cover_config.worldcover_sources.clone();
        let population_sources = self.population_manager.sources();
        let generation = self
            .settings_save_state
            .begin(crate::app::SettingsSaveKind::CacheDirectory);
        let tx = self.io_tx.clone();
        CACHE_DIRECTORY_SAVE.schedule(move || {
            let cache_override = if value.trim().is_empty() {
                None
            } else {
                Some(std::path::PathBuf::from(value.trim()))
            };
            let layout = crate::app::config::CacheLayout::resolve(cache_override.as_deref());
            let result = (|| {
                layout
                    .prepare_directories()
                    .map_err(|error| crate::save_diagnostics::diagnose(&error))?;
                let terrain_manager = Arc::new(
                    terrain
                        .prepare_cache_replacement(layout.terrain.clone(), terrain_config)
                        .map_err(|error| format!("Registered elevation sources: {error}"))?,
                );
                let land_cover_manager = Arc::new(
                    land_cover
                        .prepare_cache_replacement(layout.land_cover.clone(), &worldcover_sources)
                        .map_err(|error| format!("Registered WorldCover sources: {error}"))?,
                );
                let population_manager =
                    Arc::new(crate::engine::population::PopulationManager::with_sources(
                        Some(layout.population.clone()),
                        population_sources,
                    ));
                Ok(crate::app::PreparedCacheLayout {
                    layout,
                    target: value,
                    source_revisions,
                    terrain_manager,
                    land_cover_manager,
                    population_manager,
                })
            })();
            if let Err(error) = &result {
                eprintln!("Failed to apply cache directory: {error}");
            }
            if let Some(tx) = tx {
                let _ = tx.send(crate::app::IoMessage::CacheDirectoryPrepared(
                    generation, result,
                ));
            }
        });
    }

    /// Re-queues the save for `kind` after a failure, rebuilding it from current app state.
    pub(crate) fn retry_settings_save(&mut self, kind: crate::app::SettingsSaveKind) {
        match kind {
            crate::app::SettingsSaveKind::Map => self.save_map_settings(),
            crate::app::SettingsSaveKind::Units => self.save_unit_system(),
            crate::app::SettingsSaveKind::InterfacePreferences => self.save_interface_preferences(),
            crate::app::SettingsSaveKind::SiteFinder => self.save_site_finder_settings(),
            crate::app::SettingsSaveKind::LinkProfile => self.save_link_profile_settings(),
            crate::app::SettingsSaveKind::Terrain => self.save_terrain_config(),
            crate::app::SettingsSaveKind::PopulationSources => self.save_population_sources(),
            crate::app::SettingsSaveKind::CacheBudgets => self.save_cache_budgets(
                self.cache_budget_state
                    .repair_budgets
                    .unwrap_or_else(crate::engine::disk_cache::budgets),
            ),
            crate::app::SettingsSaveKind::CacheDirectory => self.prepare_cache_directory(),
            crate::app::SettingsSaveKind::Propagation => self.save_propagation_settings(),
            crate::app::SettingsSaveKind::BestUnitPalette => self.save_best_unit_palette(),
            crate::app::SettingsSaveKind::NodeSources => self.save_node_sources(),
            crate::app::SettingsSaveKind::WindowConfig => {
                self.queue_window_config_save(WindowConfig {
                    width: self.last_window_width,
                    height: self.last_window_height,
                    maximized: self.last_window_maximized,
                })
            }
            crate::app::SettingsSaveKind::RecentNetworks => self.save_recent_networks(),
            crate::app::SettingsSaveKind::LocalSources => self.save_local_sources(),
        }
    }

    /// The Best Unit palette to color with, guaranteed non-empty.
    ///
    /// The editor keeps at least one entry, so the fallback only covers a hand-edited config.
    pub(crate) fn active_best_unit_palette(&self) -> Vec<Rgba> {
        if self.best_unit_palette.is_empty() {
            BEST_UNIT_PALETTE.to_vec()
        } else {
            self.best_unit_palette.clone()
        }
    }

    pub(crate) fn save_best_unit_palette(&mut self) {
        let palette = self.best_unit_palette.clone();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::BestUnitPalette,
            &BEST_UNIT_PALETTE_SAVE,
            move || crate::app::config::save_best_unit_palette(&palette),
        );
    }

    pub(crate) fn save_node_sources(&mut self) {
        let sources = self.node_sources.clone();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::NodeSources,
            &NODE_SOURCES_SAVE,
            move || {
                let content = serde_json::to_vec_pretty(&sources)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                crate::app::config::write_settings_atomically(
                    std::path::Path::new("node_sources.json"),
                    &content,
                )
            },
        );
    }

    pub(crate) fn save_propagation_settings(&mut self) {
        let settings = self.propagation_settings.clone();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::Propagation,
            &PROPAGATION_SETTINGS_SAVE,
            move || crate::app::config::save_propagation_settings(&settings),
        );
    }

    /// Re-colors the coverage already on the map with the current palette.
    ///
    /// Owner assignments come from the boundary graph the last Best Unit run left behind, so the
    /// result matches what a recalculation would produce without re-running propagation. Coverage
    /// restored from a saved file has no boundary graph; those hexes keep the colors they were
    /// saved with until the next calculation.
    pub(crate) fn apply_best_unit_palette(&mut self, ctx: &egui::Context) {
        self.coverage_palette_pending = false;
        if !self
            .coverage_hover
            .prepare_write(&[&self.coverage_cache, &self.previous_coverage_cache])
        {
            self.coverage_palette_pending = true;
            if self.coverage_hover.needs_publication_frame() {
                ctx.request_repaint();
            }
            return;
        }
        self.coverage_hover.finish_write();
        if self.best_unit_palette.is_empty() {
            self.best_unit_palette = BEST_UNIT_PALETTE.to_vec();
        }
        // Owner colors only exist while a coloring run's results are on the map, so their
        // presence — not the current merge mode — decides whether there is anything to re-color.
        if self.best_unit_node_colors.is_empty() {
            return;
        }

        // Every owner the last run colored is a key here, including those the boundary graph
        // omits because their coverage never touches another owner's.
        let owner_ids: Vec<crate::graph::models::NodeId> =
            self.best_unit_node_colors.keys().cloned().collect();
        let palette = self.active_best_unit_palette();
        let recolored =
            assign_best_unit_colors_from_adjacency(owner_ids, &self.best_unit_adjacency, &palette);

        self.best_unit_node_colors.clear();
        for (node_id, rgba) in &recolored {
            self.best_unit_node_colors.insert(
                *node_id,
                egui::Color32::from_rgba_unmultiplied(rgba.0, rgba.1, rgba.2, rgba.3),
            );
        }

        for cell in std::sync::Arc::make_mut(&mut self.coverage_cache)
            .iter_mut()
            .chain(std::sync::Arc::make_mut(&mut self.previous_coverage_cache).iter_mut())
        {
            if cell.color_rgba.3 == 0 {
                continue;
            }
            let Some(best_unit) = &cell.best_unit else {
                continue;
            };
            let Some(owner) = best_unit.nodes.get(best_unit.winner_index as usize) else {
                continue;
            };
            if let Some(&rgba) = recolored.get(&owner.id) {
                cell.color_rgba = rgba;
            }
        }

        // The hex meshes bake in the old colors, so they have to be rebuilt.
        self.coverage_mesh_cache.invalidate();
        self.previous_coverage_mesh_cache.invalidate();
        ctx.request_repaint();
    }

    /// Reads and parses a network file on a worker, reporting `NetworkLoaded` or
    /// `NetworkLoadFailed`. Each call supersedes earlier loads: `begin_load` issues the request
    /// token the UI uses to ignore stale replies, and `load_cancel` lets the worker bail early.
    pub(crate) fn load_network_async(&mut self, path: std::path::PathBuf, remember: bool) {
        let Some(tx) = self.io_tx.clone() else {
            return;
        };
        let request = self.network_document.begin_load();
        let cancel = self.network_document.load_cancel.clone();
        std::thread::spawn(move || {
            let started_at = std::time::Instant::now();
            match crate::network_file::read_network_file_cancellable(&path, &cancel) {
                Ok((mesh, migrated)) => {
                    let baseline = super::network_document::loaded_document_baseline(&mesh);
                    let _ = tx.send(crate::app::IoMessage::NetworkLoaded(Box::new(
                        crate::app::LoadedNetwork {
                            duration: started_at.elapsed(),
                            path: crate::app::network_document::absolute_network_path(path),
                            mesh,
                            baseline,
                            remember,
                            migrated,
                            request,
                        },
                    )));
                }
                Err(error) => {
                    let _ = tx.send(crate::app::IoMessage::NetworkLoadFailed(request, error));
                }
            }
        });
    }

    /// Reopens whatever network the previous run had open.
    ///
    /// Selection, existence checks and parsing all happen on the worker: the
    /// remembered list can name files on slow or disconnected volumes.
    fn load_startup_network_async(&mut self) {
        let Some(tx) = self.io_tx.clone() else {
            return;
        };
        let request = self.network_document.begin_load();
        let cancel = self.network_document.load_cancel.clone();
        let recent: Vec<_> = self
            .recent_networks
            .iter()
            .map(|entry| entry.path().to_path_buf())
            .collect();
        std::thread::spawn(move || {
            let started_at = std::time::Instant::now();
            let legacy = [
                std::path::PathBuf::from("network.yaml"),
                std::path::PathBuf::from("network.json"),
            ];
            match super::legacy_network::load_startup(&recent, &legacy, &cancel) {
                Ok(Some((path, mesh, migrated))) => {
                    let baseline = super::network_document::loaded_document_baseline(&mesh);
                    let _ = tx.send(crate::app::IoMessage::NetworkLoaded(Box::new(
                        crate::app::LoadedNetwork {
                            duration: started_at.elapsed(),
                            path: crate::app::network_document::absolute_network_path(path),
                            mesh,
                            baseline,
                            remember: true,
                            migrated,
                            request,
                        },
                    )));
                    return;
                }
                Err(error) => {
                    let _ = tx.send(crate::app::IoMessage::NetworkLoadFailed(request, error));
                    return;
                }
                Ok(None) => {}
            }
            let _ = tx.send(crate::app::IoMessage::StartupNetworkLoadFinished(request));
        });
    }

    /// Merges another saved RidgeCast network into the one already open.
    ///
    /// Reading, parsing and merging all happen on a worker thread against a
    /// snapshot of the open network, so a large file cannot stall the UI. The
    /// UI thread only swaps the merged network in.
    pub(crate) fn import_network_file_async(
        &self,
        path: std::path::PathBuf,
        completion: super::file_commands::FileCommandCompletion,
    ) {
        if self.is_online_network() {
            return;
        }
        let Some(tx) = self.io_tx.clone() else {
            return;
        };
        let group_target = self.file_import_group_target.clone();
        let capture = self.capture_document();
        let revision = self.network_document.authored_revision();
        let epoch = self.network_document.epoch;
        std::thread::spawn(move || {
            let _completion = completion;
            let started_at = std::time::Instant::now();
            match crate::network_file::read_network_file(&path) {
                Ok((incoming, _migrated)) => {
                    let mut mesh = MeshNetwork::from_state((*capture.authored_state()).clone());
                    let result = match crate::graph::network_merge::merge_network(
                        &mut mesh,
                        incoming.to_state(),
                    ) {
                        Ok(result) => result,
                        Err(error) => {
                            let _ = tx.send(crate::app::IoMessage::ImportError(error));
                            return;
                        }
                    };
                    mesh.assign_import_groups(&result.added_node_ids, &group_target);
                    let _ = tx.send(crate::app::IoMessage::NetworkMerged(
                        started_at.elapsed(),
                        path,
                        mesh,
                        result,
                        epoch,
                        revision,
                    ));
                }
                Err(error) => {
                    let _ = tx.send(crate::app::IoMessage::ImportError(error));
                }
            }
        });
    }

    /// Imports a Radio Mobile export into a copy of the open network on a worker. The result
    /// carries the document epoch and revision it was based on so the UI can reject it if the
    /// network was edited meanwhile. `completion` releases the file-command busy gate on drop.
    pub(crate) fn import_rm_units_async(
        &self,
        path: std::path::PathBuf,
        groups: crate::app::FileImportGroups,
        completion: super::file_commands::FileCommandCompletion,
    ) {
        if self.is_online_network() {
            return;
        }
        let Some(tx) = self.io_tx.clone() else {
            return;
        };
        let capture = self.capture_document();
        let revision = self.network_document.authored_revision();
        let epoch = self.network_document.epoch;
        std::thread::spawn(move || {
            let _completion = completion;
            let started_at = std::time::Instant::now();
            let mut mesh = MeshNetwork::from_state((*capture.authored_state()).clone());
            match crate::graph::rm_import::import_rm_network(&path, &mut mesh) {
                Ok(result) => {
                    mesh.assign_import_groups(&result.added_node_ids, &groups.target);
                    let _ = tx.send(crate::app::IoMessage::RadioMobileImported(
                        started_at.elapsed(),
                        mesh,
                        result,
                        epoch,
                        revision,
                        groups,
                    ));
                }
                Err(error) => {
                    let _ = tx.send(crate::app::IoMessage::ImportError(format!(
                        "Could not import Radio Mobile export {}: {error}",
                        path.display()
                    )));
                }
            }
        });
    }

    /// Writes the current links to CSV on a worker, from a snapshot taken now. Failures are
    /// reported through `ImportError`, which the UI shows as a general error dialog.
    pub(crate) fn export_links_csv_async(
        &self,
        path: std::path::PathBuf,
        completion: super::file_commands::FileCommandCompletion,
    ) {
        let Some(tx) = self.io_tx.clone() else {
            return;
        };
        let mesh = self.mesh.analysis_source_snapshot();
        std::thread::spawn(move || {
            let _completion = completion;
            let outcome = crate::graph::link_csv::write_links_csv(&path, mesh.links());
            match outcome {
                Ok(_) => {
                    let _ = tx.send(crate::app::IoMessage::LinksExported(path));
                }
                Err(error) => {
                    let _ = tx.send(crate::app::IoMessage::ImportError(error));
                }
            }
        });
    }

    /// Starts a worker that samples SNR along one link for the map overlay. Skipped if an
    /// identical request (same endpoints and inputs) is already pending; the reply carries the
    /// identity so results for outdated inputs can be discarded.
    pub(crate) fn request_link_path(
        &mut self,
        kind: crate::app::LinkPathKind,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
        endpoints: [(f64, f64); 2],
    ) {
        let Some(identity) = self.link_evaluation_identity(source_id, target_id) else {
            return;
        };
        if self.link_eval_pending.get(&(kind, source_id, target_id)) == Some(&identity) {
            return;
        }
        let source = identity.source.clone();
        let target = identity.target.clone();
        self.link_eval_pending
            .insert((kind, source_id, target_id), identity.clone());
        let mesh_state = self.mesh.to_state();
        let terrain_manager = self.terrain_manager.clone();
        let land_cover_manager = self.land_cover_manager.clone();
        let land_cover_config = self.land_cover_config.clone();
        let tx = self.link_eval_tx.clone();
        let propagation = identity.propagation.clone();
        std::thread::spawn(move || {
            let _snapshot =
                crate::engine::propagation::enter_settings_snapshot(identity.propagation.clone());
            let mesh = MeshNetwork::from_state(mesh_state);
            let points = evaluate_link_along_path(
                &mesh,
                &terrain_manager,
                &land_cover_manager,
                &land_cover_config,
                &source,
                &target,
                &propagation,
            );
            let _ = tx.send(crate::app::LinkEvaluationMessage::Path {
                kind,
                source_id,
                target_id,
                endpoints,
                points,
                identity,
            });
        });
    }

    /// Captures every input a link evaluation depends on, for staleness checks. `None` if an
    /// endpoint no longer resolves or the inputs cannot be scheduled (invalid radio settings).
    pub(crate) fn link_evaluation_identity(
        &self,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
    ) -> Option<crate::app::LinkEvaluationIdentity> {
        let identity = crate::app::LinkEvaluationIdentity {
            document_epoch: self.network_document.epoch,
            authored_revision: self.network_document.revision,
            propagation: self.propagation_settings.clone(),
            land_cover: self.land_cover_config.clone(),
            frequency_mhz: self.mesh.frequency_mhz,
            ambient_noise: self.mesh.config.ambient_noise.clone(),
            source: self.mesh.resolve_node(source_id)?,
            target: self.mesh.resolve_node(target_id)?,
        };
        identity.has_schedulable_inputs().then_some(identity)
    }

    /// Starts (or refreshes) the Link Profile build for a pair. Does nothing if an identical
    /// job is already running. A refresh of the same pair keeps the prior result visible but
    /// read-only; a different pair clears it. Invalid inputs set a failed status instead.
    pub(crate) fn request_link_profile(
        &mut self,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
    ) {
        let Some(identity) = self.link_evaluation_identity(source_id, target_id) else {
            self.link_profile_job = None;
            self.link_profile_identity = None;
            self.evaluate_link = Some((source_id, target_id, None));
            self.link_profile_failed = true;
            self.link_profile_status =
                "Invalid profile inputs; correct endpoints or radio settings and refresh".into();
            self.cancel_height_proposal();
            return;
        };
        let input = crate::link_eval::ProfileInput {
            source: identity.source.clone(),
            target: identity.target.clone(),
            frequency_mhz: identity.frequency_mhz,
            land_cover: identity.land_cover.clone(),
            propagation: identity.propagation.clone(),
        };
        if self.link_profile_identity.as_ref() == Some(&identity)
            && self
                .link_profile_job
                .as_ref()
                .is_some_and(|job| job.matches(&input))
        {
            return;
        }
        let same_pair = self.link_profile_snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.input.source.id == source_id && snapshot.input.target.id == target_id
        }) && self
            .link_profile_accepted_token
            .as_ref()
            .is_some_and(|token| token.identity.document_epoch == identity.document_epoch);
        if !same_pair {
            self.link_profile_snapshot = None;
            self.link_profile_accepted_token = None;
            self.link_profile_ui.selected_sample = None;
        }
        self.link_profile_generation = self.link_profile_generation.wrapping_add(1);
        self.link_profile_identity = Some(identity.clone());
        self.link_profile_failed = false;
        self.cancel_height_proposal();
        self.evaluate_link = Some((
            source_id,
            target_id,
            self.link_profile_snapshot
                .as_ref()
                .map(|snapshot| snapshot.evaluation.clone()),
        ));
        self.link_profile_status = if same_pair {
            "Refreshing; prior result remains read-only".into()
        } else {
            "Preparing terrain and LiDAR".into()
        };
        let token = crate::app::link_profile_jobs::ProfileJobToken {
            identity,
            generation: self.link_profile_generation,
        };
        self.link_profile_job = Some(crate::app::link_profile_jobs::ProfileBuildJob::start(
            token,
            self.terrain_manager.clone(),
            self.land_cover_manager.clone(),
            self.population_manager.clone(),
        ));
    }

    /// Drops the in-flight profile job and any height proposal after a terrain, land-cover or
    /// population source changed, so results built from the old data are never accepted.
    pub(crate) fn invalidate_link_profile_sources(&mut self) {
        self.link_profile_generation = self.link_profile_generation.wrapping_add(1);
        self.link_profile_job = None;
        self.link_profile_identity = None;
        self.cancel_height_proposal();
        self.solve_height_identity = None;
        if self.evaluate_link.is_some() {
            self.link_profile_status =
                "Inputs changed; refresh profile to calculate current inputs".into();
        }
    }
    pub(crate) fn save_link_profile_settings(&mut self) {
        let settings = self.link_profile_settings;
        self.queue_settings_save(
            crate::app::SettingsSaveKind::LinkProfile,
            &LINK_PROFILE_SETTINGS_SAVE,
            move || crate::config::save_link_profile_settings(settings),
        );
    }
    /// Cancels the running profile build. Bumping the generation makes any late reply stale.
    pub(crate) fn cancel_link_profile(&mut self) {
        if let Some(job) = &mut self.link_profile_job {
            job.cancel();
        }
        self.link_profile_generation = self.link_profile_generation.wrapping_add(1);
        self.link_profile_status = "Preparation canceled; refresh to retry".into();
    }
    /// Per-frame check of the profile job. Accepts a result only if the link's current inputs
    /// still match the job's identity and generation; otherwise the prior snapshot stays
    /// read-only and the status asks for a refresh.
    fn poll_link_profile(&mut self) {
        let Some((source_id, target_id, _)) = self.evaluate_link.as_ref() else {
            self.link_profile_job = None;
            return;
        };
        let Some(identity) = self.link_evaluation_identity(*source_id, *target_id) else {
            self.link_profile_job = None;
            self.link_profile_status =
                "Invalid profile inputs; correct the endpoints or radio settings and refresh"
                    .into();
            return;
        };
        if self.link_profile_identity.as_ref() != Some(&identity) {
            self.link_profile_job = None;
            // Retained results are explicitly old, never silently replaced by
            // arrivals from a cache or a different document.
            if self.link_profile_snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.input.source.id == identity.source.id
                    && snapshot.input.target.id == identity.target.id
            }) {
                self.link_profile_status =
                    "Inputs changed; prior result is read-only. Refresh profile".into();
            }
            return;
        }
        let token = crate::app::link_profile_jobs::ProfileJobToken {
            identity,
            generation: self.link_profile_generation,
        };
        if let Some(job) = &mut self.link_profile_job
            && let Some(result) = job.poll(&token)
        {
            match result {
                Ok(snapshot) => {
                    self.link_profile_status =
                        crate::app::ui::link_profile::inputs::surface_summary(
                            &snapshot.evaluation.surface_status,
                        )
                        .text;
                    self.link_profile_failed = false;
                    self.evaluate_link = Some((
                        snapshot.input.source.id,
                        snapshot.input.target.id,
                        Some(snapshot.evaluation.clone()),
                    ));
                    self.link_profile_snapshot = Some(snapshot);
                    self.link_profile_accepted_token = Some(token.clone());
                }
                Err(error) => {
                    self.link_profile_failed = true;
                    self.link_profile_status = error;
                }
            }
        }
    }

    /// Solver parameters from the height-solve UI state. The noise reference comes from the
    /// forward direction's budget and falls back to 0 dBm when none exists.
    pub(crate) fn current_height_params(&self) -> crate::solve_height::SolveHeightParams {
        let reference = self
            .link_profile_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.budgets[0].as_ref().ok())
            .map(|direction| direction.budget.reference_level_dbm)
            .unwrap_or(0.);
        crate::solve_height::SolveHeightParams {
            endpoints: self.solve_height_state.endpoints,
            target: if self.solve_height_state.target_mode == 0 {
                crate::solve_height::SolveHeightTarget::Fresnel60
            } else {
                crate::solve_height::SolveHeightTarget::FadeMargin(
                    self.solve_height_state.target_fade_margin_db,
                )
            },
            max_height_m: self.solve_height_state.max_height_m,
            effective_noise_or_sens: reference,
        }
    }
    /// Cancels any running height solve and discards its proposal and request.
    pub(crate) fn cancel_height_proposal(&mut self) {
        self.solve_height_state.cancel();
        self.solve_height_state.search_status = None;
        self.solve_height_state.result = None;
        self.height_proposal = None;
        self.height_proposal_rx = None;
        self.height_solve_request = None;
        self.solve_height_identity = None;
    }
    /// Starts a height solve on a worker for the displayed profile. Silently does nothing
    /// unless that profile is current and fully built, and a fade-margin target also needs a
    /// valid forward budget.
    pub(crate) fn start_solve_height(
        &mut self,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
    ) {
        let Some(identity) = self.link_evaluation_identity(source_id, target_id) else {
            return;
        };
        if self.link_profile_identity.as_ref() != Some(&identity)
            || self
                .link_profile_job
                .as_ref()
                .is_some_and(|job| !job.is_finished())
        {
            return;
        }
        let token = crate::app::link_profile_jobs::ProfileJobToken {
            identity: identity.clone(),
            generation: self.link_profile_generation,
        };
        if self.link_profile_accepted_token.as_ref() != Some(&token) {
            return;
        }
        let Some(snapshot) = self.link_profile_snapshot.clone() else {
            return;
        };
        let params = self.current_height_params();
        if self.solve_height_state.target_mode != 0 && snapshot.budgets[0].is_err() {
            return;
        }
        self.cancel_height_proposal();
        let request = crate::app::link_profile_jobs::HeightSolveRequest {
            token: crate::app::link_profile_jobs::ProfileJobToken {
                identity: identity.clone(),
                generation: self.link_profile_generation,
            },
            snapshot,
            params,
        };
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let worker_request = request.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.height_solve_request = Some(request);
        self.solve_height_identity = Some(identity);
        self.height_proposal_rx = Some(rx);
        std::thread::spawn(move || {
            let result =
                crate::app::link_profile_jobs::build_height_proposal(worker_request, worker_cancel);
            let _ = tx.send(result);
        });
        self.solve_height_state.running = true;
        self.solve_height_state.applied = false;
        self.solve_height_state.cancel = cancel;
        self.solve_height_state.active_link = Some((source_id, target_id));
    }
    /// Cancels the height solve if the link inputs, profile generation or solver parameters
    /// changed since it was requested, and otherwise collects a finished solve's result. Call
    /// every frame.
    pub(crate) fn invalidate_stale_height_solve(&mut self) {
        let params = self.current_height_params();
        let stale = self.height_solve_request.as_ref().is_some_and(|request| {
            let Some(identity) = self.link_evaluation_identity(
                request.token.identity.source.id,
                request.token.identity.target.id,
            ) else {
                return true;
            };
            !crate::app::link_profile_jobs::solve_request_matches(
                request,
                &crate::app::link_profile_jobs::ProfileJobToken {
                    identity,
                    generation: self.link_profile_generation,
                },
                params,
            ) || self
                .link_profile_job
                .as_ref()
                .is_some_and(|job| !job.is_finished())
        });
        if stale {
            let was_searching = self.solve_height_state.running;
            self.cancel_height_proposal();
            if was_searching {
                self.solve_height_state.search_status =
                    Some("Height search canceled because its inputs changed.".into());
            }
        }
        let completion = self
            .height_proposal_rx
            .as_ref()
            .and_then(|rx| match rx.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(Err("Height search worker stopped".into()))
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
            });
        if let Some(result) = completion {
            self.height_proposal_rx = None;
            self.solve_height_state.running = false;
            match result {
                Ok(proposal) => {
                    self.solve_height_state.result = Some(proposal.result.clone());
                    self.height_proposal = Some(proposal);
                }
                Err(error) => {
                    self.solve_height_state.search_status =
                        Some(format!("Height search failed. {error}"));
                }
            }
        }
    }

    /// Applies the proposed antenna heights for this link to the network as one undo step, then
    /// recalculates. Does nothing if the proposal is stale, unsolved, or for another link. The
    /// height arguments are unused; the edits come from the stored proposal.
    pub(crate) fn apply_solved_heights(
        &mut self,
        ctx: &eframe::egui::Context,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
        _solved_tx_height: f64,
        _solved_rx_height: f64,
        _endpoints: crate::app::solve_height::SolveHeightEndpoints,
    ) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        self.invalidate_stale_height_solve();
        let Some(proposal) = self.height_proposal.as_ref() else {
            return;
        };
        if !proposal.result.solved
            || proposal.request.snapshot.input.source.id != source_id
            || proposal.request.snapshot.input.target.id != target_id
        {
            return;
        }
        let mut pairs = proposal.network_edits(&self.mesh);

        if pairs.is_empty() {
            return;
        }

        for (_, after) in &pairs {
            self.mesh.update_node(after.id, after.clone());
        }

        if pairs.len() == 1 {
            let (before, after) = pairs.remove(0);
            self.push_command(crate::app::NetworkCommand::NodeEdited { before, after });
        } else {
            self.push_command(crate::app::NetworkCommand::MultipleNodesEdited(pairs));
        }

        self.save_network();
        self.trigger_recalculation(ctx, None);
        self.trigger_coverage_for_selection(ctx, false);
        self.request_link_profile(source_id, target_id);
        self.solve_height_state.applied = true;
    }

    /// Restarts the ruler's elevation profile on a worker. The revision tags the reply so a
    /// profile for points the user has since moved is dropped. Needs at least two points.
    pub(crate) fn refresh_ruler_profile(&mut self, ctx: &egui::Context) {
        self.ruler_profile_revision = self.ruler_profile_revision.wrapping_add(1);
        self.ruler_profile = None;
        self.ruler_profile_pending_revision =
            (self.ruler_points.len() >= 2).then_some(self.ruler_profile_revision);
        if let Some(cancel) = self.ruler_profile_cancel.as_ref() {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.start_ruler_profile_if_ready(ctx);
    }

    fn start_ruler_profile_if_ready(&mut self, ctx: &egui::Context) {
        let Some(revision) = self.ruler_profile_pending_revision else {
            return;
        };
        if self.ruler_profile_rx.is_some() {
            return;
        }
        let points = self.ruler_points.clone();
        let terrain_manager = self.terrain_manager.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.ruler_profile_cancel = Some(cancel.clone());
        self.ruler_profile_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let profile = sample_ruler_profile(&points, &terrain_manager, &cancel);
            let _ = tx.send((revision, profile));
            ctx.request_repaint();
        });
    }

    /// Starts a worker computing the details panel's extras for the selected link (ray angle,
    /// terrain source summary, land-cover loss). Skipped while one is pending for the same pair
    /// or the current result already matches the inputs. No reply is sent if the profile fails.
    pub(crate) fn request_selected_link_details(
        &mut self,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
    ) {
        if self.selected_link_details_pending == Some((source_id, target_id))
            || self.selected_link_details.as_ref().is_some_and(|details| {
                details.source_id == source_id
                    && details.target_id == target_id
                    && details.propagation == self.propagation_settings
                    && details.document_epoch == self.network_document.epoch
                    && details.authored_revision == self.network_document.revision
            })
        {
            return;
        }
        let Some(source) = self.mesh.resolve_node(source_id) else {
            return;
        };
        let Some(target) = self.mesh.resolve_node(target_id) else {
            return;
        };
        let frequency_mhz = self.mesh.frequency_mhz;
        let terrain_manager = self.terrain_manager.clone();
        let land_cover_manager = self.land_cover_manager.clone();
        let land_cover_config = self.land_cover_config.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.selected_link_details_pending = Some((source_id, target_id));
        self.selected_link_details_rx = Some(rx);
        let propagation = self.propagation_settings.clone();
        let document_epoch = self.network_document.epoch;
        let authored_revision = self.network_document.revision;
        std::thread::spawn(move || {
            if let Some(evaluation) = crate::link_eval::evaluate_link_profile_with_settings(
                &source,
                &target,
                frequency_mhz,
                &terrain_manager,
                &land_cover_manager,
                &land_cover_config,
                &propagation,
            ) {
                let _ = tx.send(crate::app::SelectedLinkDetails {
                    geometric_ray_elevation_deg: evaluation.geometric_ray_elevation_deg(),
                    propagation,
                    document_epoch,
                    authored_revision,
                    source_id,
                    target_id,
                    terrain_source_summary: evaluation.terrain_source_summary,
                    land_cover_loss_db: evaluation.landcover_loss_db,
                });
            }
        });
    }

    pub(crate) fn add_recent_network<P: AsRef<std::path::Path>>(&mut self, path: P) {
        let path = path.as_ref();
        let recent = self
            .recent_networks
            .iter()
            .find(|entry| entry.path() == path)
            .cloned()
            .unwrap_or_else(|| crate::config::RecentNetwork::Path(path.to_path_buf()));
        self.record_recent_network(recent);
    }

    pub(crate) fn record_recent_network(&mut self, recent: crate::config::RecentNetwork) {
        if self.recent_networks.first() == Some(&recent) {
            return;
        }
        self.recent_networks
            .retain(|entry| entry.path() != recent.path());
        self.recent_networks.insert(0, recent);
        // Most-recent-first list, capped at 15 entries.
        self.recent_networks.truncate(15);
        self.save_recent_networks();
    }

    fn save_recent_networks(&mut self) {
        let recent_networks = self.recent_networks.clone();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::RecentNetworks,
            &RECENT_NETWORKS_SAVE,
            move || crate::app::config::save_recent_networks(&recent_networks),
        );
    }

    /// Marks an authored edit; the document observer captures recovery on a worker.
    /// Explicit Save is handled separately and never writes implicit defaults. Nothing is written
    /// here; it only marks the document changed and copies coverage settings into the config.
    pub(crate) fn save_network(&mut self) {
        self.network_document.changed();
        self.document_save.mark_changed();
        self.mesh.config.coverage_workspace = Some(self.coverage_workspace());
        self.mesh.config.coverage_range_m = self.coverage_range_m;
        self.mesh.config.coverage_hex_resolution_m = self.coverage_hex_resolution_m;
    }

    /// Imports node positions from a Radio Mobile coverage export on a worker.
    ///
    /// Reads comma-separated `name,lat,lon` lines and silently skips any line that does not
    /// parse or has out-of-range coordinates. Each node gets fixed default radio values (20 dBm,
    /// -90 dBm sensitivity, 5 dBi, 6 m AGL, 2 dB loss); the file's own RF fields are ignored.
    /// For full Radio Mobile network imports see `import_rm_units_async`.
    pub(crate) fn import_radio_mobile(
        &mut self,
        path: &std::path::Path,
        groups: crate::app::FileImportGroups,
        completion: super::file_commands::FileCommandCompletion,
    ) {
        if self.is_online_network() {
            return;
        }
        let tx = self.io_tx.clone();
        let path = path.to_path_buf();
        let epoch = self.network_document.epoch;

        std::thread::spawn(move || {
            let _completion = completion;
            let start_time = std::time::Instant::now();
            if let Ok(contents) = std::fs::read_to_string(&path) {
                let mut new_nodes = Vec::new();
                for line in contents.lines() {
                    let parts: Vec<&str> = line.split(',').collect();
                    if parts.len() >= 3 {
                        let name = parts[0].trim().to_string();
                        let node_id = crate::graph::models::deterministic_id(&name);
                        if let (Ok(lat), Ok(lon)) = (
                            parts[1].trim().parse::<f64>(),
                            parts[2].trim().parse::<f64>(),
                        ) && lat.is_finite()
                            && lon.is_finite()
                            && (-90.0..=90.0).contains(&lat)
                            && (-180.0..=180.0).contains(&lon)
                        {
                            new_nodes.push(NodeProfile {
                                id: node_id,
                                name,
                                lat,
                                lon,
                                tx_power_dbm: Some(20.0),
                                rx_sensitivity_dbm: Some(-90.0),
                                antenna_gain_dbi: Some(5.0),
                                antenna_height_agl: Some(6.0),
                                system_loss_db: Some(2.0),
                                coverage_resolution_m: 10.0,
                                ..NodeProfile::default()
                            });
                        }
                    }
                }

                if let Some(tx) = tx {
                    let _ = tx.send(crate::app::IoMessage::NodesImported(
                        start_time.elapsed(),
                        new_nodes,
                        epoch,
                        groups,
                    ));
                }
            } else {
                if let Some(tx) = tx {
                    let _ = tx.send(crate::app::IoMessage::ImportError(format!(
                        "Could not read {:?}",
                        path
                    )));
                }
            }
        });
    }

    /// Spawns a background thread to recalculate RF links between nodes.
    /// If `target_node` is provided, only links connected to that node are recalculated.
    pub(crate) fn trigger_recalculation(
        &mut self,
        ctx: &egui::Context,
        target_node: Option<crate::graph::models::NodeId>,
    ) {
        self.start_link_solve(ctx, target_node, None);
    }

    /// Solves the opened network's links, reusing the links saved with it when
    /// they were computed for exactly the inputs the network has now.
    pub(crate) fn recalculate_opened_network(&mut self, ctx: &egui::Context) {
        let saved = self
            .mesh
            .network_link_cache
            .as_ref()
            .map(|cache| crate::link_solve::SavedLinks {
                inputs: cache.inputs.clone(),
                links: Vec::new(),
                cache: Some(cache.clone()),
            })
            .or_else(|| {
                self.mesh
                    .links_inputs
                    .clone()
                    .map(|inputs| crate::link_solve::SavedLinks {
                        inputs,
                        links: self.mesh.links().cloned().collect(),
                        cache: None,
                    })
            });
        self.start_link_solve(ctx, None, saved);
    }

    /// Starts the link solver on a worker, canceling any run still in flight. With a
    /// `target_node` only that node's links are cleared and re-solved; otherwise all links are.
    /// `saved_links` lets the solver reuse stored links whose inputs are unchanged.
    fn start_link_solve(
        &mut self,
        ctx: &egui::Context,
        target_node: Option<crate::graph::models::NodeId>,
        saved_links: Option<crate::link_solve::SavedLinks>,
    ) {
        // A canceled run may have removed links that its replacement, scoped
        // to another node, never puts back. A whole-network run puts back all.
        self.links_superseded = target_node.is_some()
            && (self.links_superseded || self.is_calculating || self.mesh.links_inputs.is_none());
        // An RF edit may start link work while a calibration window is open.
        // Discard the contended measurement rather than publishing its rates.
        if self.performance.is_running() {
            self.performance.cancel();
        }
        self.invalidate_node_health();
        self.calculations_stopped = false;
        self.is_calculating = true;
        self.calc_progress = 0.0;
        self.calc_start_time = Some(std::time::Instant::now());
        self.calc_status = "Finding possible links...".to_string();
        self.link_lidar_storage = std::sync::Arc::new(std::sync::Mutex::new(None));
        self.link_phases = crate::app::calc_phases::PhaseTracker::links();
        self.node_work.retire_links();
        // RF parameter edits reach the preview link only through here; its own
        // key covers node moves but not changes to power, height or antenna.
        self.preview_link_eval = None;

        if let Some(ref t) = target_node {
            self.mesh.remove_links_for_node(*t);
        } else {
            self.mesh.clear_links();
        }

        let cancel = LinkCalculationCancel::new();
        let calc_cancel = cancel.solve.clone();
        let download_cancel = cancel.downloads.clone();
        self.calc_cancel = Some(cancel);

        let (tx, rx) = std::sync::mpsc::channel();
        self.calc_rx = Some(rx);
        let tm = self.terrain_manager.clone();
        let lcm = self.land_cover_manager.clone();
        let pop_mgr = self.population_manager.clone();
        let lcc = self.land_cover_config.clone();
        let link_lidar_storage = self.link_lidar_storage.clone();
        let snr_marginal = self.mesh.config.snr_color_marginal;
        let nodes: Vec<_> = self
            .mesh
            .nodes()
            .filter(|n| n.enabled)
            .filter_map(|n| self.mesh.resolve_node(n.id))
            .collect();
        let target = target_node;
        let global_freq = self.mesh.frequency_mhz;
        let ambient_noise_config = self.mesh.config.ambient_noise.clone();
        // Captured before sampling, not after: a tile that lands mid-pass may
        // have reached some nodes and missed others, and recording the later
        // revision would mark that mixed result as current.
        let population_data_revision = self.population_manager.data_revision();
        let propagation_status = format!(
            "Evaluating terrain and {} model...",
            self.propagation_settings.model.coverage_model().label()
        );

        let solve = crate::link_solve::LinkSolve {
            cache: Some(Arc::new(crate::engine::link_cache::LinkCache::new(
                &self.active_cache_root,
            ))),
            nodes,
            target,
            frequency_mhz: global_freq,
            snr_marginal_db: snr_marginal,
            ambient_noise: ambient_noise_config,
            propagation: self.propagation_settings.clone(),
            land_cover_config: lcc,
            terrain: tm,
            land_cover: lcm,
            population: pop_mgr,
            lidar_storage: link_lidar_storage,
            population_data_revision,
            propagation_status,
            cancel: Some(calc_cancel),
            saved_links,
        };
        let wake = crate::app::repaint_wake(ctx);
        std::thread::spawn(move || {
            crate::engine::download_tracker::with_task_cancellation(download_cancel, || {
                solve.run(tx, wake);
            });
        });
    }

    /// Schedules one versioned coverage run on a dedicated worker thread.
    ///
    /// The worker is the sole owner of propagation, terrain sampling, LiDAR
    /// planning, and result assembly. It publishes small batches through the
    /// bounded coverage channel; the UI consumes those batches incrementally.
    /// Starting a newer version cancels stale profile work directly. LiDAR
    /// acquisition deliberately continues: tiles are shared cache entries and
    /// a deselected node's download is useful to a later selection.
    ///
    /// `nodes` is a resolved snapshot so the worker never borrows mutable app
    /// state. Results from superseded versions are discarded both before
    /// publication and by the UI receiver.
    fn trigger_coverage_calculation(
        &mut self,
        ctx: &egui::Context,
        nodes: Vec<ResolvedNodeProfile>,
        is_preview: bool,
        target_nodes: Option<std::collections::HashSet<crate::graph::models::NodeId>>,
        policy: CoverageRunPolicy,
        study_output: Option<HeightStudyRun>,
    ) {
        if self.performance.is_running() {
            self.is_calculating_coverage = false;
            self.pending_coverage_request = None;
            self.error_dialog = Some(
                "Finish or cancel the application benchmark before calculating coverage.".into(),
            );
            return;
        }
        // A preview is fast and re-fired constantly while panning; marking
        // nodes busy for it would leave the map permanently spinning.
        let is_study = study_output.is_some();
        if !is_study {
            self.calculations_stopped = false;
            if is_preview {
                self.coverage_phases = Default::default();
            } else {
                self.coverage_phases = crate::app::calc_phases::PhaseTracker::coverage();
                self.coverage_lidar_storage = std::sync::Arc::new(std::sync::Mutex::new(None));
            }
        }
        let io_tx = if is_study { None } else { self.io_tx.clone() };
        let study_budget = study_output.as_ref().map(|study| study.budget.clone());
        let tx = study_output
            .as_ref()
            .map_or_else(|| self.coverage_tx.clone(), |study| study.output.clone());
        let tm = self.terrain_manager.clone();
        let lcm = self.land_cover_manager.clone();
        let lcc = study_output.as_ref().map_or_else(
            || self.land_cover_config.clone(),
            |study| study.settings.land_cover.clone(),
        );
        let coverage_lidar_storage = if is_study {
            std::sync::Arc::new(std::sync::Mutex::new(None))
        } else {
            self.coverage_lidar_storage.clone()
        };
        let cache_mgr = self.coverage_cache_mgr.clone();
        let angular_res = study_output
            .as_ref()
            .map_or(self.coverage_angular_resolution_deg, |study| {
                study.settings.angular_resolution_deg
            });
        let visible_bounds = self.visible_bounds;
        let test_node = study_output.as_ref().map_or_else(
            || self.test_node.resolve(None),
            |study| study.receiver.clone(),
        );
        let mode = if is_study {
            crate::app::CoverageMode::TxCoverage
        } else {
            self.coverage_mode
        };
        let freq_mhz = study_output
            .as_ref()
            .map_or(self.mesh.frequency_mhz, |study| {
                study.settings.frequency_mhz
            });
        let snr_threshold = study_output
            .as_ref()
            .map_or(self.global_snr_threshold, |study| study.snr_threshold_db);
        let study_palette = study_output.as_ref().map(|study| study.snr_palette);
        // A study has its own channel and cancel flag, so it sits outside the app's version
        // numbering and always uses 1.
        let version = if is_study {
            1
        } else {
            self.active_coverage_version
        };
        let propagation_settings = study_output
            .as_ref()
            .map_or_else(crate::engine::propagation::settings, |study| {
                study.settings.propagation.clone()
            });
        let gpu_enabled = study_output
            .as_ref()
            .map_or(self.use_gpu_acceleration, |study| {
                study.settings.gpu_acceleration
            });
        let cancel_flag = study_output.as_ref().map_or_else(
            || self.coverage_cancel_flag.clone(),
            |study| study.cancel.clone(),
        );
        let merge_mode = if is_study {
            CoverageMergeMode::MaxFadeMargin
        } else if self.coverage_all_sites {
            let authored = self.coverage_merge_mode;
            if nodes.len() >= 2
                && matches!(
                    authored,
                    CoverageMergeMode::BestUnit | CoverageMergeMode::Redundancy
                )
            {
                authored
            } else {
                CoverageMergeMode::MaxFadeMargin
            }
        } else {
            self.effective_coverage_merge_mode()
        };
        // Owned copy: the coloring pass runs on the worker thread and must not borrow app state.
        let best_unit_palette = self.active_best_unit_palette();
        let snr_good = study_palette.map_or(self.mesh.config.snr_color_good, |palette| palette[0]);
        let snr_fair = study_palette.map_or(self.mesh.config.snr_color_fair, |palette| palette[1]);
        let snr_marginal =
            study_palette.map_or(self.mesh.config.snr_color_marginal, |palette| palette[2]);
        let global_resolution_m = study_output
            .as_ref()
            .map_or(self.coverage_hex_resolution_m, |study| {
                study.settings.hex_resolution_m
            });
        let global_range_m = study_output
            .as_ref()
            .map_or(self.coverage_range_m, |study| study.settings.range_m);
        let algorithm = study_output
            .as_ref()
            .map_or(self.coverage_algorithm, |study| study.settings.algorithm);
        let gpu_engine = self.gpu_engine.clone();
        let best_unit_threshold = self.mesh.config.best_unit_threshold;
        let ambient_noise_config = study_output.map_or_else(
            || self.mesh.config.ambient_noise.clone(),
            |study| study.ambient_noise,
        );

        let terrain_retry_targets = target_nodes.clone();
        let run = crate::coverage_run::CoverageRun {
            shared_surface_context: Default::default(),
            nodes,
            is_preview,
            target_nodes,
            policy,
            test_node,
            mode,
            merge_mode,
            algorithm,
            frequency_mhz: freq_mhz,
            snr_threshold,
            best_unit_threshold,
            snr_good,
            snr_fair,
            snr_marginal,
            smooth_coverage_colors: self.mesh.config.smooth_coverage_colors,
            hex_resolution_m: global_resolution_m,
            range_m: global_range_m,
            angular_resolution_deg: angular_res,
            visible_bounds,
            best_unit_palette,
            land_cover_config: lcc,
            propagation: propagation_settings,
            ambient_noise: ambient_noise_config,
            terrain: tm,
            land_cover: lcm,
            cache: cache_mgr,
            gpu: gpu_engine,
            use_gpu_acceleration: gpu_enabled,
            lidar_storage: coverage_lidar_storage,
            cancel_flag,
            version,
            is_height_study: is_study,
            study_budget,
            // The dialog that asks whether to spend the terrain budget is a UI
            // concern, so the run reports the estimate and this turns it into the
            // message the frame loop already knows how to show.
            on_budget_exceeded: io_tx
                .clone()
                .map(|io_tx| -> crate::coverage_run::BudgetCallback {
                    Box::new(move |estimate, nodes| {
                        let _ = io_tx.send(crate::app::IoMessage::CoverageBudgetExceeded(
                            version,
                            crate::app::PendingCoverageRequest {
                                nodes: nodes.to_vec(),
                                estimate: *estimate,
                            },
                        ));
                    })
                }),
            on_missing_terrain: io_tx.map(|io_tx| -> crate::coverage_run::MissingTerrainCallback {
                Box::new(move |notice, nodes| {
                    let _ = io_tx.send(crate::app::IoMessage::CoverageTerrainMissing(
                        version,
                        crate::app::ui::coverage_terrain::PendingCoverageTerrainRequest {
                            nodes: nodes.to_vec(),
                            target_nodes: terrain_retry_targets,
                            notice,
                            dont_ask_again: false,
                        },
                    ));
                })
            }),
        };
        if !is_study {
            self.coverage_request_preview = is_preview;
            self.coverage_backend = run.backend(false);
            self.coverage_run_algorithm = self.coverage_backend.algorithm(run.algorithm);
            self.pending_coverage_visual_style =
                Some(super::coverage_visual::CoverageVisualStyle::from_run(&run));
            self.coverage_reports.coverage_started(
                &run,
                self.coverage_all_sites,
                self.test_node != crate::coverage_workspace::default_coverage_test_node(),
            );
        }
        let wake = crate::app::repaint_wake(ctx);
        std::thread::spawn(move || run.run(tx, wake));
    }

    /// Starts the Site Finder task, scanning the visible area of the map or a given list of points.
    ///
    /// `resolution_override` sets the scan's cell size without touching the
    /// Evaluation Resolution slider — recursion/subdivide scans use it so
    /// refining doesn't silently drag the user's setting down.
    pub(crate) fn start_site_finder(
        &mut self,
        ctx: &egui::Context,
        requested_mode: crate::engine::site_finder::SiteScanMode,
        points: Option<Vec<(f64, f64)>>,
        resolution_override: Option<f64>,
    ) {
        let blocker = if points.is_some() {
            self.site_finder_refinement_blocker()
        } else {
            self.site_finder_scan_blocker()
        };
        if let Some(reason) = blocker {
            self.site_finder_status = reason.into();
            return;
        }
        use crate::engine::site_finder::SiteScanMode;
        let snapshot = if points.is_some() {
            let Some(saved) = self.site_finder_completed_assumptions.as_deref() else {
                return;
            };
            saved.clone()
        } else {
            let Some(bounds) = self.site_workbench.locked_bounds.or(self.visible_bounds) else {
                self.site_finder_status = "Choose a search area on the map first.".into();
                return;
            };
            self.current_site_scan_assumptions(bounds, requested_mode.backend_identity())
        };
        if let Err(error) = snapshot.validate() {
            self.site_finder_status = error;
            return;
        }
        if points.is_some()
            && (serde_json::to_value(self.terrain_manager.config())
                .ok()
                .as_ref()
                != Some(&snapshot.terrain_sources)
                || self.land_cover_manager.worldcover_sources()
                    != snapshot.land_cover.worldcover_sources
                || ((snapshot.grade_by_population || snapshot.factor_in_noise)
                    && self.population_manager.sources() != snapshot.population_sources))
        {
            self.site_finder_status = "The configured data sources differ from this saved scan. Restore them or start a new scan before refining.".into();
            return;
        }
        let bounds = snapshot.bounds;
        let mode = match snapshot.scan_mode() {
            Ok(mode) => mode,
            Err(error) => {
                self.site_finder_status = error;
                return;
            }
        };
        if mode == SiteScanMode::Fast
            && let Some(reason) = super::ui::site_finder_window::fast_scan_unavailable_reason(
                &snapshot.propagation,
                &snapshot.radio,
                snapshot.factor_in_noise && snapshot.ambient_noise.atmospheric.is_some(),
            )
        {
            self.site_finder_status = reason;
            return;
        }
        let use_gpu = snapshot.backend == "gpu";
        let reuse_water = points.is_some();

        if resolution_override.is_none() {
            self.site_finder_show_resolution_preview = false;
        }
        self.invalidate_site_rankings();
        self.site_finder_suppression_work.cancel();
        self.site_finder_version += 1;
        self.site_finder_cancel_flag.store(
            self.site_finder_version,
            std::sync::atomic::Ordering::SeqCst,
        );
        // A cancelled scan can still have updates queued. Give each scan its
        // own receiver so old results cannot repopulate a newly cleared grid.
        (self.site_finder_tx, self.site_finder_rx) = crate::site_results::latest_channel();
        self.site_finder_scan_is_overlay = points.is_some();
        self.site_finder_vector_work.cancel();
        self.site_finder_raster_work.cancel();
        self.site_finder_hover_index.invalidate();
        if points.is_none() {
            self.reset_site_water_snapshot();
            self.site_finder_completed_assumptions = None;
            self.site_workbench.shortlist.clear();
            self.highlighted_site = None;
            self.site_finder_scan_coverage = self.site_finder_existing_coverage();
            // Fresh top-level scan: the base grid and any refinement overlays
            // from previous scans start over.
            self.site_finder_results = std::sync::Arc::new(Default::default());
            self.site_finder_overlay_results = std::sync::Arc::new(Default::default());
            self.site_finder_overlay_baseline = 0;
            self.site_finder_vector_work.cancel();
            self.site_finder_raster_work.cancel();
            self.site_finder_vector_cache = None;
            self.site_finder_raster = None;
            self.site_finder_raster_bounds = None;
            self.site_finder_raster_multiply_pixels = None;
            self.site_finder_render_revision = self.site_finder_render_revision.wrapping_add(1);
        } else {
            // Overlay (recursion/subdivide) scan: keep everything; the scan's
            // finished update replaces only what it streams past this point.
            self.site_finder_overlay_baseline = self.site_finder_overlay_results.len();
        }
        self.site_finder_progress = 0.0;
        self.site_finder_status = "Scanning visible area...".to_string();
        self.site_finder_start_time = Some(std::time::Instant::now());

        let tx = self.site_finder_tx.clone();
        let cancel_flag = self.site_finder_cancel_flag.clone();
        let version = self.site_finder_version;
        let tm = self.terrain_manager.clone();
        let gpu_opt = if use_gpu {
            self.gpu_engine.clone()
        } else {
            None
        };
        let global_range_m = snapshot.range_m;
        self.site_finder_scan_uses_gpu = mode == SiteScanMode::Fast;
        self.site_finder_scan_range_m = global_range_m;
        let frequency_mhz = snapshot.frequency_mhz;
        let snr_good = snapshot.thresholds_db[0];
        let snr_fair = snapshot.thresholds_db[1];
        let snr_marg = snapshot.thresholds_db[2];
        let sf_res = resolution_override.unwrap_or(snapshot.resolution_m);
        self.site_finder_scan_resolution_m = sf_res;

        let existing_coverage = self.site_finder_scan_coverage.clone();

        // Force-enable the cloned config: clutter_height()/attenuation_rate()
        // return 0 when disabled, and the site finder's land cover opt-ins
        // should work even if the global land cover toggle is off.
        let mut lcc = snapshot.land_cover.clone();
        lcc.enabled = true;

        self.site_finder_scan_assumptions = Some(Arc::new(snapshot.clone()));
        crate::engine::site_finder::run_site_finder(
            bounds,
            points,
            sf_res,
            global_range_m,
            frequency_mhz,
            snr_good,
            snr_fair,
            snr_marg,
            tm,
            gpu_opt,
            tx,
            cancel_flag,
            version,
            existing_coverage,
            self.land_cover_manager.clone(),
            lcc,
            snapshot.use_land_cover_clutter,
            snapshot.sampling,
            if snapshot.grade_by_population {
                Some(self.population_manager.clone())
            } else {
                None
            },
            snapshot.factor_in_noise.then(|| {
                crate::engine::site_finder::SiteNoiseModel::new(
                    self.land_cover_manager.clone(),
                    Some(self.population_manager.clone()),
                    snapshot.ambient_noise.clone(),
                    crate::engine::site_finder::ReferenceReceiver {
                        sensitivity_dbm: snapshot.radio.receiver.rx_sensitivity_dbm,
                        noise_equivalent_bandwidth_hz: snapshot
                            .radio
                            .receiver
                            .noise_equivalent_bandwidth_hz,
                        noise_figure_db: Some(snapshot.radio.receiver.receiver_noise_figure_db),
                    },
                )
            }),
            snapshot.water_weight,
            snapshot.coastline_attenuation,
            snapshot.coastline_falloff_m,
            crate::app::repaint_wake(ctx),
            None,
            snapshot.radio.clone(),
            snapshot.propagation.clone(),
            Some(snapshot.clone()),
            Some(
                crate::engine::site_finder::SiteScanPublication::new(
                    self.site_finder_overlay_results.clone(),
                    self.site_finder_overlay_baseline,
                    self.site_finder_scan_is_overlay,
                )
                .with_water(
                    self.water_vector.clone(),
                    self.site_finder_water_snapshot.clone(),
                    reuse_water,
                ),
            ),
        );
    }

    /// Starts a new coverage generation. It cancels obsolete calculation work,
    /// but intentionally leaves shared LiDAR downloads running so their tiles
    /// can warm the cache for the next selection.
    fn begin_coverage_run(&mut self) {
        self.coverage_canceled = false;
        self.coverage_request_preview = false;
        self.coverage_population_rx = None;
        self.pending_coverage_request = None;
        self.pending_coverage_terrain = None;
        self.coverage_node_progress = (0, 0);
        self.active_coverage_version = self.active_coverage_version.wrapping_add(1);
        self.coverage_cancel_flag.store(
            self.active_coverage_version,
            std::sync::atomic::Ordering::Relaxed,
        );
        // The version bump above is the *only* way a coverage run is
        // superseded, which makes this the one place that can promise a
        // canceled run's badges are retired. The worker cannot do it for
        // itself: it bails out of a dozen places once the flag moves, and every
        // one of those used to leave the nodes it had in flight frozen at
        // whatever percentage they had reached. The new run re-announces its
        // own nodes as queued within a frame or two, so nothing that is still
        // being worked on loses its badge for long.
        self.node_work
            .retire_superseded_coverage(self.active_coverage_version);
    }

    pub(crate) fn stop_calculations(&mut self) {
        if self.is_calculating {
            self.calc_cancel = None;
            let receiver = self.calc_rx.take();
            std::thread::spawn(move || drop(receiver));
            self.is_calculating = false;
            self.links_superseded = true;
            self.mesh.links_inputs = None;
            self.node_work.retire_links();
            self.invalidate_node_health();
            self.node_sort_scores.invalidate();
        }
        if self.is_calculating_coverage {
            self.begin_coverage_run();
            self.coverage_canceled = true;
            self.is_calculating_coverage = false;
            self.coverage_start_time = None;
            self.coverage_phases = Default::default();
            self.pending_coverage_visual_style = None;
            self.has_received_first_chunk_for_version = false;

            // Unblock old senders and retire any queued or partially published cells off-thread.
            let (sender, receiver) = std::sync::mpsc::sync_channel(COVERAGE_CHANNEL_CAPACITY);
            self.coverage_tx = sender;
            let old_receiver = std::mem::replace(&mut self.coverage_rx, receiver);
            let pending = self.pending_coverage_update.take();
            self.coverage_hover.finish_write();
            let partial = (!self.coverage_cache_complete).then(|| {
                self.coverage_visual_style = None;
                self.coverage_population = None;
                self.coverage_population_rx = None;
                self.coverage_filter_revision = self.coverage_filter_revision.wrapping_add(1);
                (
                    std::mem::take(&mut self.coverage_cache),
                    std::mem::take(&mut self.coverage_filter_points),
                    self.coverage_mesh_cache.take_entry(),
                )
            });
            std::thread::spawn(move || drop((old_receiver, pending, partial)));
        }
        self.amateur.stop_candidate_link_analysis();
        self.calculations_stopped = true;
    }

    /// Initiates a new coverage calculation for all enabled, non-hidden nodes.
    ///
    /// Also starts a worker that scores each node as a Site Finder site (results arrive on
    /// `site_score_rx`), and clears all coverage state when there is nothing to calculate.
    pub(crate) fn trigger_coverage_for_all(&mut self, ctx: &egui::Context) {
        self.packet_delivery.hide_probability_overlay();
        self.has_received_first_chunk_for_version = false;
        self.begin_coverage_run();
        self.coverage_all_sites = true;
        self.clear_node_site_scores();

        let mut nodes_to_calc = Vec::new();
        let mut score_nodes = Vec::new();
        for node in self.mesh.nodes() {
            if node.enabled
                && !node.hidden
                && node.node_type != crate::graph::models::NodeType::Marker
                && let Some(resolved) = self.mesh.resolve_node(node.id)
            {
                let sig = node_site_score_signature(&resolved);
                nodes_to_calc.push(resolved.clone());
                score_nodes.push((node.id, node.lat, node.lon, sig, resolved));
            }
        }

        if !score_nodes.is_empty() {
            let use_population = self.node_icon_view.is_population()
                || (self.site_finder_grade_by_population && !self.node_icon_view.is_site_finder());
            let settings_hash = self.node_site_score_settings_hash(use_population);
            self.site_score_cache
                .sync_settings(use_population, settings_hash);
            self.spawn_node_site_score_worker(ctx.clone(), score_nodes, use_population);
        }

        if !nodes_to_calc.is_empty() {
            self.coverage_start_time = Some(std::time::Instant::now());
            self.is_calculating_coverage = true;
            self.trigger_coverage_calculation(
                ctx,
                nodes_to_calc,
                false,
                None,
                CoverageRunPolicy::Recompute,
                None,
            );
        } else {
            self.is_calculating_coverage = false;
            // `begin_coverage_run` has already retired the previous run's
            // badges; the link pass owns whatever is left.
            self.coverage_phases = Default::default();
            self.coverage_cache = std::sync::Arc::new(Vec::new());
            self.coverage_population = None;
            self.coverage_population_rx = None;
            self.coverage_free_space_centers = Default::default();
            std::sync::Arc::make_mut(&mut self.coverage_filter_points).clear();
            self.coverage_filter_revision = self.coverage_filter_revision.wrapping_add(1);
            self.coverage_cache_complete = true;
            self.coverage_display_preview = false;
            self.previous_coverage_cache = std::sync::Arc::new(Vec::new());
            self.previous_coverage_mesh_cache.reset();
            self.coverage_mesh_cache.reset();
            self.processed_coverage_cache = None;
            self.best_unit_node_colors.clear();
            self.best_unit_adjacency.clear();
        }
    }

    /// The environmental-noise sampler every Site Finder score goes through, or
    /// `None` while the feature is off.
    ///
    /// Population is handed over whenever the manager has a tile, independently
    /// of "Grade by Population": that setting weights coverage by who lives
    /// under it, which is a different question from how much noise they make.
    /// Both the sweep and the per-node scores build theirs here so a hover score
    /// cannot disagree with the heatmap it is drawn on.
    pub(crate) fn site_finder_noise_model(
        &self,
    ) -> Option<crate::engine::site_finder::SiteNoiseModel> {
        self.site_finder_factor_in_ambient_noise.then(|| {
            crate::engine::site_finder::SiteNoiseModel::new(
                self.land_cover_manager.clone(),
                Some(self.population_manager.clone()),
                self.mesh.config.ambient_noise.clone(),
                crate::engine::site_finder::ReferenceReceiver::default(),
            )
        })
    }

    pub(super) fn node_site_score_settings_hash(&self, use_population: bool) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        use_population.hash(&mut h);
        (self.site_finder_water_weight as f64)
            .to_bits()
            .hash(&mut h);
        self.site_finder_coastline_attenuation.hash(&mut h);
        (self.site_finder_water_coastline_distance_km as f64)
            .to_bits()
            .hash(&mut h);
        self.site_finder_factor_in_ambient_noise.hash(&mut h);
        self.coverage_range_m.to_bits().hash(&mut h);
        self.mesh.frequency_mhz.to_bits().hash(&mut h);
        self.terrain_manager.configuration_revision().hash(&mut h);
        self.terrain_manager.terrain_data_version().hash(&mut h);
        if use_population || self.site_finder_factor_in_ambient_noise {
            self.population_manager.data_revision().hash(&mut h);
        }
        if self.site_finder_factor_in_ambient_noise {
            self.land_cover_manager.data_revision().hash(&mut h);
        }
        h.finish()
    }

    /// Asynchronously calculates Site Finder scores for any enabled radio nodes missing from the active mode bucket.
    ///
    /// A no-op while a scoring worker for the same mode is already running; call again once it drains.
    pub(crate) fn maybe_start_missing_node_site_scores(&mut self, ctx: egui::Context) {
        let use_population = self.node_icon_view.is_population();
        let settings_hash = self.node_site_score_settings_hash(use_population);
        let now = std::time::Instant::now();
        if let Some(wait) = self
            .site_score_cache
            .rescan_wait(use_population, settings_hash, now)
        {
            // Come back to compare signatures once the interval passes, so an edit made
            // meanwhile is still picked up without waiting for the next input event.
            ctx.request_repaint_after(wait);
            return;
        }
        self.site_score_cache
            .sync_settings(use_population, settings_hash);
        if self.site_score_rx.is_some()
            && self.site_score_cache.active_worker_population == Some(use_population)
        {
            return;
        }
        self.site_score_cache.last_scan = Some(now);

        let mut signatures = std::collections::HashMap::new();
        let mut resolved_nodes = Vec::new();
        for node in self.mesh.nodes() {
            if node.enabled
                && !node.hidden
                && node.node_type != crate::graph::models::NodeType::Marker
                && let Some(resolved) = self.mesh.resolve_node(node.id)
            {
                let sig = node_site_score_signature(&resolved);
                signatures.insert(node.id, sig);
                resolved_nodes.push((node.id, node.lat, node.lon, sig, resolved));
            }
        }
        self.site_score_cache
            .retain_signatures(use_population, &signatures);

        let score_nodes: Vec<_> = resolved_nodes
            .into_iter()
            .filter(|(id, _, _, sig, _)| {
                !self.site_score_cache.has_current(use_population, *id, *sig)
            })
            .collect();

        if score_nodes.is_empty() {
            return;
        }

        self.spawn_node_site_score_worker(ctx, score_nodes, use_population);
    }

    pub(crate) fn clear_node_site_scores(&mut self) {
        self.site_score_rx = None;
        self.site_score_cache.clear();
    }

    /// Starts a worker that scores each node as a Site Finder site and sends the results on a
    /// new `site_score_rx`, replacing any previous receiver.
    ///
    /// `use_population` hands the worker the population manager so scores can be graded by who
    /// lives under the coverage. Callers decide it because they differ on when that applies.
    fn spawn_node_site_score_worker(
        &mut self,
        ctx: egui::Context,
        score_nodes: Vec<(u32, f64, f64, u64, ResolvedNodeProfile)>,
        use_population: bool,
    ) {
        self.site_score_cache.active_worker_population = Some(use_population);
        let generation = self.site_score_cache.generation;
        let (tx, rx) = std::sync::mpsc::channel();
        self.site_score_rx = Some(rx);
        let terrain = self.terrain_manager.clone();
        let freq = self.mesh.frequency_mhz;
        let range = self.coverage_range_m;
        let pop_mgr = use_population.then(|| self.population_manager.clone());
        let water_weight = self.site_finder_water_weight as f64;
        let coastline_attenuation = self.site_finder_coastline_attenuation;
        let coastline_falloff_m = self.site_finder_water_coastline_distance_km as f64 * 1000.0;
        let noise_model = self.site_finder_noise_model();
        let gpu_opt = if crate::engine::propagation::active_model().coverage_model()
            == crate::engine::propagation::PropagationModel::ItmLongleyRice
        {
            self.gpu_engine.clone()
        } else {
            None
        };
        std::thread::spawn(move || {
            for (id, lat, lon, signature, sys) in score_nodes {
                let calc_range = sys.coverage_range_m.unwrap_or(range);
                // Fixed scoring inputs, not user settings: 2 m receiver height, and 20/10/0 dB
                // SNR bands (good/fair/marginal) so node scores stay comparable.
                let score_breakdown =
                    crate::engine::site_finder::evaluate_site_score_gpu_or_cpu_with_options(
                        lat,
                        lon,
                        calc_range,
                        freq,
                        &terrain,
                        gpu_opt.as_deref(),
                        sys.antenna_height_agl,
                        2.0,
                        sys.eirp(),
                        sys.antenna_gain_dbi,
                        sys.system_loss_db,
                        20.0,
                        10.0,
                        0.0,
                        None,
                        pop_mgr.as_deref(),
                        water_weight,
                        coastline_attenuation,
                        coastline_falloff_m,
                        noise_model.as_ref(),
                    );
                if tx
                    .send((generation, use_population, id, signature, score_breakdown))
                    .is_err()
                {
                    break;
                }
                ctx.request_repaint();
            }
        });
    }

    /// Initiates a new coverage calculation for the currently selected nodes.
    ///
    /// Under Unique Coverage with one node selected, every enabled node is calculated so the
    /// selected node's unique share can be measured, and only the selected one is the target.
    /// An empty selection clears coverage unless `is_preview`.
    pub(crate) fn trigger_coverage_for_selection(&mut self, ctx: &egui::Context, is_preview: bool) {
        self.has_received_first_chunk_for_version = false;
        self.begin_coverage_run();
        self.coverage_all_sites = false;
        let mut nodes_to_calc = Vec::new();
        let mut target_nodes = None;
        if self.effective_coverage_merge_mode() == CoverageMergeMode::UniqueCoverage
            && self.selected_nodes.len() == 1
        {
            target_nodes = Some(self.selected_nodes.clone());
            for node in self.mesh.nodes() {
                if node.enabled
                    && !node.hidden
                    && node.node_type != crate::graph::models::NodeType::Marker
                    && let Some(resolved) = self.mesh.resolve_node(node.id)
                {
                    nodes_to_calc.push(resolved);
                }
            }
        } else {
            // An empty selection means no nodes, not every node: Ctrl+A is how
            // the user asks for the whole network.
            for id in &self.selected_nodes {
                if let Some(node) = self.mesh.get_node(*id)
                    && node.enabled
                    && !node.hidden
                    && node.node_type != crate::graph::models::NodeType::Marker
                    && let Some(resolved) = self.mesh.resolve_node(*id)
                {
                    nodes_to_calc.push(resolved);
                }
            }
        }
        nodes_to_calc.extend(self.selected_ham_coverage_nodes());
        if is_preview
            && let Some(crate::app::DraggingNodeState {
                id: dragging_id, ..
            }) = &self.dragging_node
            && !self.selected_nodes.contains(dragging_id)
            && let Some(node) = self.mesh.get_node(*dragging_id)
            && node.enabled
            && !node.hidden
            && node.node_type != crate::graph::models::NodeType::Marker
            && let Some(resolved) = self.mesh.resolve_node(*dragging_id)
        {
            nodes_to_calc.push(resolved);
        }

        nodes_to_calc.sort_by(|left, right| {
            let priority = |id| {
                self.selected_node_recency
                    .iter()
                    .rposition(|selected_id| *selected_id == id)
            };
            priority(right.id)
                .cmp(&priority(left.id))
                .then_with(|| left.id.cmp(&right.id))
        });

        if !nodes_to_calc.is_empty() {
            self.coverage_start_time = Some(std::time::Instant::now());
            self.is_calculating_coverage = true;
            self.trigger_coverage_calculation(
                ctx,
                nodes_to_calc,
                is_preview,
                target_nodes,
                CoverageRunPolicy::Normal,
                None,
            );
        } else {
            self.is_calculating_coverage = false;
            self.coverage_phases = Default::default();
            if !is_preview {
                self.coverage_cache = std::sync::Arc::new(Vec::new());
                self.coverage_population = None;
                self.coverage_population_rx = None;
                self.coverage_free_space_centers = Default::default();
                std::sync::Arc::make_mut(&mut self.coverage_filter_points).clear();
                self.coverage_filter_revision = self.coverage_filter_revision.wrapping_add(1);
                self.coverage_cache_complete = true;
                self.coverage_display_preview = false;
                self.previous_coverage_cache = std::sync::Arc::new(Vec::new());
                self.previous_coverage_mesh_cache.reset();
                self.coverage_mesh_cache.reset();
                self.processed_coverage_cache = None;
                self.best_unit_node_colors.clear();
                self.best_unit_adjacency.clear();
            }
        }
    }

    /// Re-run the same selection after enabling an additional terrain dataset.
    pub(crate) fn retry_coverage_with_terrain(
        &mut self,
        ctx: &egui::Context,
        pending: crate::app::ui::coverage_terrain::PendingCoverageTerrainRequest,
    ) {
        self.begin_coverage_run();
        self.has_received_first_chunk_for_version = false;
        self.coverage_start_time = Some(std::time::Instant::now());
        self.is_calculating_coverage = true;
        self.trigger_coverage_calculation(
            ctx,
            pending.nodes,
            false,
            pending.target_nodes,
            CoverageRunPolicy::Normal,
            None,
        );
    }

    /// Start a coverage run that the user has already confirmed, skipping the
    /// cache pre-flight so an accepted warning is not re-raised.
    pub(crate) fn start_confirmed_coverage(
        &mut self,
        ctx: &egui::Context,
        nodes: Vec<crate::graph::models::ResolvedNodeProfile>,
    ) {
        self.coverage_start_time = Some(std::time::Instant::now());
        self.is_calculating_coverage = true;
        let target_nodes = (self.effective_coverage_merge_mode()
            == CoverageMergeMode::UniqueCoverage
            && self.selected_nodes.len() == 1)
            .then(|| self.selected_nodes.clone());
        self.trigger_coverage_calculation(
            ctx,
            nodes,
            false,
            target_nodes,
            CoverageRunPolicy::BudgetConfirmed,
            None,
        );
    }

    /// Runs a height study's coverage for `node` on its own channel, cancel flag and settings,
    /// leaving the app's normal coverage state untouched.
    pub(crate) fn start_height_study_coverage(
        &mut self,
        ctx: &egui::Context,
        node: ResolvedNodeProfile,
        study: HeightStudyRun,
    ) {
        let policy = if study.budget_confirmed {
            CoverageRunPolicy::BudgetConfirmed
        } else {
            CoverageRunPolicy::Normal
        };
        self.trigger_coverage_calculation(ctx, vec![node], false, None, policy, Some(study));
    }

    /// Clamp every node in `nodes` to `radius_m` and recompute coverage.
    ///
    /// Writes an explicit per-node range rather than lowering the global one:
    /// the global default is shared by every node, and shrinking it to fit one
    /// selection would silently shrink the rest of the network too.
    pub(crate) fn shrink_coverage_to_fit(
        &mut self,
        ctx: &egui::Context,
        nodes: &[crate::graph::models::ResolvedNodeProfile],
        radius_m: f64,
    ) {
        let global_range_m = self.coverage_range_m;
        let clamped = |node: &crate::graph::models::ResolvedNodeProfile| {
            let effective = node.coverage_range_m.unwrap_or(global_range_m);
            effective.min(radius_m)
        };

        let ranges: std::collections::HashMap<crate::graph::models::NodeId, f64> =
            nodes.iter().map(|node| (node.id, clamped(node))).collect();
        let ids: Vec<crate::graph::models::NodeId> = nodes.iter().map(|node| node.id).collect();
        self.edit_nodes_in_batch(&ids, |node| {
            if let Some(range_m) = ranges.get(&node.id) {
                node.coverage_range_m = Some(*range_m);
            }
        });

        let resolved: Vec<_> = nodes
            .iter()
            .filter_map(|n| self.mesh.resolve_node(n.id))
            .collect();
        // Ham-license coverage nodes are synthesized rather than stored in the
        // mesh, so they have no profile to clamp; carry them through as-is.
        let mut updated = resolved;
        for node in nodes {
            if self.mesh.get_node(node.id).is_none() {
                let mut synthesized = node.clone();
                synthesized.coverage_range_m = Some(clamped(node));
                updated.push(synthesized);
            }
        }
        updated.sort_by_key(|a| a.id);
        self.start_confirmed_coverage(ctx, updated);
    }

    /// Applies `change` to every node in `ids` and records the whole batch as a
    /// single undo entry. Nodes the change leaves untouched are skipped, so
    /// enabling an already-enabled node costs nothing.
    ///
    /// A batch of one still lands as a plain [`NetworkCommand::NodeEdited`] so
    /// the cheaper single-node recalculation path stays available.
    /// Returns the ids that actually changed.
    fn edit_nodes_in_batch(
        &mut self,
        ids: &[crate::graph::models::NodeId],
        mut change: impl FnMut(&mut NodeProfile),
    ) -> Vec<crate::graph::models::NodeId> {
        let mut pairs: Vec<(NodeProfile, NodeProfile)> = Vec::new();
        for id in ids {
            let Some(before) = self.mesh.get_node(*id).cloned() else {
                continue;
            };
            let mut after = before.clone();
            change(&mut after);
            if after != before {
                pairs.push((before, after));
            }
        }
        if pairs.is_empty() {
            return Vec::new();
        }

        for (_, after) in &pairs {
            self.mesh.update_node(after.id, after.clone());
        }
        let changed: Vec<crate::graph::models::NodeId> =
            pairs.iter().map(|(_, after)| after.id).collect();
        if pairs.len() == 1 {
            let (before, after) = pairs.remove(0);
            self.push_command(NetworkCommand::NodeEdited { before, after });
        } else {
            self.push_command(NetworkCommand::MultipleNodesEdited(pairs));
        }
        self.save_network();
        changed
    }

    /// Clears the per-node coverage range on a batch of nodes as one undoable
    /// command, sending them back to the network-wide default.
    pub(crate) fn reset_node_coverage_ranges(&mut self, ids: &[crate::graph::models::NodeId]) {
        let mut previous_ranges = Vec::new();
        for &id in ids {
            if let Some(mut node) = self.mesh.get_node(id).cloned()
                && let Some(range) = node.coverage_range_m.take()
            {
                previous_ranges.push((id, range));
                self.mesh.update_node(id, node);
            }
        }
        if !previous_ranges.is_empty() {
            self.push_command(NetworkCommand::NodeCoverageRangesReset(previous_ranges));
            self.save_network();
        }
    }

    /// Shows or hides a batch of nodes as one undoable command. Visibility does
    /// not affect link math, so nothing is recalculated.
    pub(crate) fn set_nodes_hidden(&mut self, ids: &[crate::graph::models::NodeId], hidden: bool) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        self.edit_nodes_in_batch(ids, |node| node.hidden = hidden);
    }

    /// Enables or disables a batch of nodes as one undoable command, then
    /// recalculates the links the change affects.
    pub(crate) fn set_nodes_enabled(
        &mut self,
        ctx: &egui::Context,
        ids: &[crate::graph::models::NodeId],
        enabled: bool,
    ) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        let changed = self.edit_nodes_in_batch(ids, |node| node.enabled = enabled);
        match changed.as_slice() {
            [] => return,
            [only] => self.trigger_recalculation(ctx, Some(*only)),
            _ => self.trigger_recalculation(ctx, None),
        }
        self.trigger_coverage_for_selection(ctx, false);
    }

    /// Records `cmd` as the newest undo entry.
    ///
    /// Every mutation that belongs in the history goes through here, so the redo
    /// stack can never be left holding a future that the new command has already
    /// invalidated, and so the history cannot grow without bound: the commands
    /// that carry snapshots (a bulk delete, an import) are large enough that an
    /// unbounded stack is a real memory cost in a long session.
    pub(crate) fn push_command(&mut self, cmd: NetworkCommand) {
        self.invalidate_node_health();
        self.network_document.changed();
        self.undo_stack.push(cmd);
        if self.undo_stack.len() > MAX_UNDO_DEPTH {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
        // Anything recorded while an editor that writes straight through is
        // open has already reached the mesh, so its baseline has to move with
        // the command. Otherwise a drag or a context-menu change made with the
        // window open would be recorded a second time when the session ends.
        self.resync_node_edit_baseline();
        self.resync_systems_edit_baseline();
        self.resync_groups_edit_baseline();
    }

    /// Renumbers the network's node ids sequentially, freeing key space once a
    /// long-lived file has burned through it.
    ///
    /// Every id in the network changes, so nothing that stores one survives:
    /// the undo history above all, whose commands would otherwise restore nodes
    /// under ids that now belong to different nodes.
    pub(crate) fn compact_node_ids(&mut self) {
        if self.is_online_network() {
            return;
        }
        self.mesh.compact_node_ids();
        self.reset_history();
        self.selected_nodes.clear();
        self.prev_selected_nodes.clear();
        self.editing_node = None;
        self.bulk_editing_nodes = None;
        self.dragging_node = None;
        self.evaluate_link = None;
        self.selected_link = None;
        self.selected_link_eval = None;
        self.selected_link_details = None;
        self.hovered_link = None;
        self.neighbor_filter = None;
        self.invalidate_node_health();
        // Node IDs were renumbered, so a pinned pair no longer names the same nodes.
        self.independent_paths.unpin();
        self.clear_node_site_scores();
        self.save_network();
    }

    /// Drops the history along with the baselines the write-through editors are
    /// measured against.
    ///
    /// Used by the gestures that replace the whole network -- opening a file,
    /// starting a source import, starting a new network. Each warns first and
    /// leaves no earlier state to step back into, and a baseline left over from
    /// the previous network would otherwise invent an edit against the new one.
    pub(crate) fn reset_history(&mut self) {
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.node_edit_baseline = None;
        self.node_attribute_edit = None;
        self.bulk_editing_nodes = None;
        self.compaction_warning_dismissed = false;
        self.clipboard_tasks.cancel_add_node_paste();
        self.bulk_add_submit = None;
        self.systems_edit_baseline = None;
        self.groups_edit_baseline = None;
        self.coverage_edit_baseline = None;
        self.clear_import_reports();
        self.node_group_filter = crate::app::NodeGroupFilter::All;
        self.node_group_editor = Default::default();
        self.node_editor_new_group_draft.clear();
        self.bulk_add_group_target.clear();
        self.file_import_group_target.clear();
        self.online_import_group_target.clear();
    }

    pub(crate) fn allocate_node_id_for_edit(&mut self) -> Option<crate::graph::models::NodeId> {
        if !self.can_edit_shared_nodes() {
            return None;
        }
        match self.mesh.try_generate_node_id() {
            Ok(id) => Some(id),
            Err(error) => {
                self.compaction_warning_dismissed = false;
                self.error_dialog = Some(error);
                None
            }
        }
    }

    fn clear_import_reports(&mut self) {
        self.node_import_report = None;
        self.network_merge_report = None;
        self.rm_import_collisions = None;
        self.rm_import_no_changes = None;
        self.show_rm_warnings = None;
    }

    /// Moves `cmd` one step in `direction` and reports what has to be re-solved.
    ///
    /// Undo and redo differ only in which side of each command they write, so
    /// they share this and cannot drift apart as commands are added.
    fn apply_network_command(
        &mut self,
        ctx: &egui::Context,
        cmd: &NetworkCommand,
        direction: CommandDirection,
    ) -> RecalcScope {
        let forward = direction == CommandDirection::Redo;
        match cmd {
            NetworkCommand::Compound(commands) => {
                let mut scope = RecalcScope::None;
                if forward {
                    for command in commands {
                        scope = combined_scope(
                            scope,
                            self.apply_network_command(ctx, command, direction),
                        );
                    }
                } else {
                    // Undo walks a compound backwards so later steps are reversed first.
                    for command in commands.iter().rev() {
                        scope = combined_scope(
                            scope,
                            self.apply_network_command(ctx, command, direction),
                        );
                    }
                }
                scope
            }
            NetworkCommand::NodeAdded(node) => {
                if forward {
                    self.mesh.add_node(node.clone());
                } else {
                    self.mesh.remove_node(node.id);
                }
                RecalcScope::Node(node.id)
            }
            NetworkCommand::MultipleNodesAdded(nodes) => {
                if forward {
                    for node in nodes {
                        self.mesh.add_node(node.clone());
                    }
                } else {
                    for node in nodes {
                        self.mesh.remove_node(node.id);
                    }
                }
                RecalcScope::All
            }
            NetworkCommand::NodeRemoved { node, links } => {
                if forward {
                    self.mesh.remove_node(node.id);
                } else {
                    self.mesh.add_node(node.clone());
                    for link in links {
                        self.mesh.add_link(link.clone());
                    }
                }
                RecalcScope::Node(node.id)
            }
            NetworkCommand::NodeEdited { before, after } => {
                let target = if forward { after } else { before };
                self.mesh.update_node(target.id, target.clone());
                node_edit_recalc_scope(before, after)
            }
            NetworkCommand::NodeMoved {
                id,
                before_lat,
                before_lon,
                after_lat,
                after_lon,
            } => {
                let Some(mut node) = self.mesh.get_node(*id).cloned() else {
                    return RecalcScope::None;
                };
                node.lat = if forward { *after_lat } else { *before_lat };
                node.lon = if forward { *after_lon } else { *before_lon };
                self.mesh.update_node(*id, node);
                RecalcScope::Node(*id)
            }
            NetworkCommand::MultipleNodesRemoved(removed_items) => {
                if forward {
                    remove_nodes_again(&mut self.mesh, removed_items);
                } else {
                    restore_removed_nodes(&mut self.mesh, removed_items);
                }
                RecalcScope::All
            }
            NetworkCommand::MultipleNodesEdited(pairs) => {
                apply_edited_nodes(&mut self.mesh, pairs, forward);
                pairs
                    .iter()
                    .fold(RecalcScope::None, |scope, (before, after)| {
                        combined_scope(scope, node_edit_recalc_scope(before, after))
                    })
            }
            NetworkCommand::MultipleNodesImported(entries) => {
                apply_imported_nodes(&mut self.mesh, entries, forward);
                RecalcScope::All
            }
            NetworkCommand::SystemsChanged { before, after } => {
                let target = if forward { after } else { before };
                self.mesh.systems = target.clone();
                RecalcScope::All
            }
            NetworkCommand::GroupsChanged { before, after } => {
                let target = if forward { after } else { before };
                self.mesh.set_groups(target.clone());
                RecalcScope::None
            }
            NetworkCommand::SettingsChanged { before, after } => {
                let target = if forward { after } else { before };
                if before.frequency_mhz == after.frequency_mhz {
                    self.mesh.config = target.config.clone();
                } else {
                    target.restore(&mut self.mesh);
                }
                self.coverage_hex_resolution_m = self.mesh.config.coverage_hex_resolution_m;
                self.coverage_range_m = self.mesh.config.coverage_range_m;
                RecalcScope::All
            }
            NetworkCommand::NetworkReplaced { before, after } => {
                let target = if forward { after } else { before };
                self.mesh = (**target).clone();
                self.vector_overlays = self.mesh.config.vector_overlays.clone();
                self.restore_coverage_workspace();
                self.coverage_hex_resolution_m = self.mesh.config.coverage_hex_resolution_m;
                self.coverage_range_m = self.mesh.config.coverage_range_m;
                RecalcScope::All
            }
            NetworkCommand::CoverageWorkspaceChanged { before, after } => {
                let target = if forward { after } else { before };
                let rf_changed = !self.coverage_workspace().same_calculation(target);
                self.mesh.config.coverage_workspace = Some(target.clone());
                self.restore_coverage_workspace();
                self.coverage_edit_baseline = None;
                if rf_changed {
                    RecalcScope::Coverage
                } else {
                    self.prev_selected_nodes = self.selected_nodes.clone();
                    self.trigger_visual_processing(ctx);
                    self.coverage_mesh_cache.invalidate();
                    self.previous_coverage_mesh_cache.invalidate();
                    RecalcScope::None
                }
            }
            NetworkCommand::NodeCoverageRangesReset(previous_ranges) => {
                for &(id, range) in previous_ranges {
                    if let Some(mut node) = self.mesh.get_node(id).cloned() {
                        node.coverage_range_m = (!forward).then_some(range);
                        self.mesh.update_node(id, node);
                    }
                }
                RecalcScope::Coverage
            }
            NetworkCommand::VectorLayersChanged { before, after } => {
                self.vector_overlays = if forward {
                    after.clone()
                } else {
                    before.clone()
                };
                self.mesh.config.vector_overlays = self.vector_overlays.clone();
                RecalcScope::None
            }
        }
    }

    /// Shared tail of undo and redo: persist the network and re-solve whatever
    /// the command touched, after dropping any UI state that pointed at a node
    /// the step has taken away.
    fn finish_network_command(&mut self, ctx: &egui::Context, scope: RecalcScope) {
        self.clear_import_reports();
        self.forget_missing_nodes();
        self.node_attribute_edit = None;
        self.resync_node_edit_baseline();
        self.resync_systems_edit_baseline();
        self.resync_groups_edit_baseline();
        self.save_network();

        match scope {
            RecalcScope::None => {}
            RecalcScope::Coverage => {
                self.trigger_coverage_for_selection(ctx, false);
            }
            RecalcScope::Node(id) => {
                self.trigger_coverage_for_selection(ctx, false);
                self.trigger_recalculation(ctx, Some(id));
            }
            RecalcScope::All => {
                self.trigger_recalculation(ctx, None);
                self.trigger_coverage_for_selection(ctx, false);
            }
        }
    }

    /// Undoes the last network command, restoring the previous state.
    pub fn undo(&mut self, ctx: &egui::Context) {
        if self.online_history_blocker().is_some() {
            return;
        }
        // The editors that write straight through to the mesh have changes the
        // history has not seen yet. Bank those first, so Ctrl+Z undoes what the
        // user just typed rather than the edit before it.
        self.flush_open_node_edit();
        self.commit_systems_edit();
        self.commit_groups_edit();
        self.flush_coverage_edit();
        if self
            .network_history_blocker(self.undo_stack.last())
            .is_some()
        {
            return;
        }
        let Some(cmd) = self.undo_stack.pop() else {
            return;
        };
        let scope = self.apply_network_command(ctx, &cmd, CommandDirection::Undo);
        self.redo_stack.push(cmd);
        self.finish_network_command(ctx, scope);
    }

    /// Redoes the last undone network command, reapplying the change.
    pub(crate) fn redo(&mut self, ctx: &egui::Context) {
        if self.online_history_blocker().is_some() {
            return;
        }
        self.flush_open_node_edit();
        self.commit_systems_edit();
        self.commit_groups_edit();
        self.flush_coverage_edit();
        if self
            .network_history_blocker(self.redo_stack.last())
            .is_some()
        {
            return;
        }
        let Some(cmd) = self.redo_stack.pop() else {
            return;
        };
        let scope = self.apply_network_command(ctx, &cmd, CommandDirection::Redo);
        self.network_document.changed();
        self.undo_stack.push(cmd);
        self.finish_network_command(ctx, scope);
    }

    pub(crate) fn network_history_blocker(
        &self,
        command: Option<&NetworkCommand>,
    ) -> Option<&'static str> {
        self.online_history_blocker().or_else(|| {
            if !self.is_online_network() {
                return None;
            }
            match history_permission(command?) {
                HistoryPermission::Nodes if !self.can_edit_shared_nodes() => {
                    Some("This link allows undoing or redoing local workspace changes only.")
                }
                HistoryPermission::Catalog if !self.can_edit_shared_catalog() => {
                    Some("Open the shared network as its administrator or publisher to change shared radio settings or groups.")
                }
                HistoryPermission::LocalProject => {
                    Some("This change can be undone or redone in a local project.")
                }
                _ => None,
            }
        })
    }

    /// Records what the single-node editor has written through so far as its own
    /// undo entry, leaving the window open and starting a fresh entry from here.
    pub(crate) fn flush_open_node_edit(&mut self) {
        let Some((id, before)) = self.node_edit_baseline.take() else {
            return;
        };
        let Some(after) = self.mesh.get_node(id).cloned() else {
            return;
        };
        if after != before {
            self.push_command(NetworkCommand::NodeEdited {
                before,
                after: after.clone(),
            });
        }
        if self.editing_node.is_some() {
            self.node_edit_baseline = Some((id, after));
        }
    }

    /// Re-reads the open editor's baseline from the mesh, so an undo or redo
    /// that moved the node under the editor does not leave the next entry
    /// measured against a state that is no longer on screen.
    fn resync_node_edit_baseline(&mut self) {
        self.node_edit_baseline = self
            .editing_node
            .as_ref()
            .map(|(id, ..)| *id)
            .and_then(|id| self.mesh.get_node(id).map(|node| (id, node.clone())));
    }

    /// Re-reads the open Systems Manager's baseline from the mesh, for the same
    /// reason as [`Self::resync_node_edit_baseline`].
    fn resync_systems_edit_baseline(&mut self) {
        if self.systems_edit_baseline.is_some() {
            self.systems_edit_baseline = Some(self.mesh.systems.clone());
        }
    }

    /// Records everything the Systems Manager has changed since it last settled
    /// as a single undo entry, and reports whether there was anything to record.
    ///
    /// Adding, duplicating, deleting and editing a system are all described by
    /// the table on either side of the change, so they share one command.
    pub(crate) fn commit_systems_edit(&mut self) -> bool {
        let Some(baseline) = self.systems_edit_baseline.as_ref() else {
            return false;
        };
        // Compared before cloning: this runs on every frame the window is open,
        // and the common answer is that nothing has moved.
        if std::sync::Arc::ptr_eq(baseline, &self.mesh.systems)
            || baseline.as_ref() == self.mesh.systems.as_ref()
        {
            return false;
        }
        let before = baseline.clone();
        let after = self.mesh.systems.clone();
        self.push_command(NetworkCommand::SystemsChanged { before, after });
        true
    }

    fn resync_groups_edit_baseline(&mut self) {
        if self.groups_edit_baseline.is_some() {
            self.groups_edit_baseline = Some(self.mesh.groups.clone());
        }
    }

    /// Records everything the Node Groups Manager changed since it last settled as one undo entry.
    pub(crate) fn commit_groups_edit(&mut self) -> bool {
        let Some(baseline) = self.groups_edit_baseline.as_ref() else {
            return false;
        };
        if std::sync::Arc::ptr_eq(baseline, &self.mesh.groups)
            || baseline.as_ref() == self.mesh.groups.as_ref()
        {
            return false;
        }
        let before = baseline.clone();
        let after = self.mesh.groups.clone();
        self.push_command(NetworkCommand::GroupsChanged { before, after });
        true
    }

    /// Creates or resolves a node group with `name` and optional `color`, recording an undo step.
    pub(crate) fn create_node_group(
        &mut self,
        name: &str,
        color: Option<[u8; 4]>,
        members: &[crate::graph::models::NodeId],
    ) -> Option<String> {
        if !self.can_edit_shared_catalog() {
            return None;
        }
        self.flush_open_node_edit();
        self.commit_groups_edit();
        let before = self.mesh.groups.clone();
        let id = self.mesh.ensure_group_by_display_name(name, color)?;
        self.record_group_assignment(before, members, std::slice::from_ref(&id));
        Some(id)
    }

    /// Deletes a node group and removes its ID from all member nodes in a single undoable step.
    pub(crate) fn delete_node_group(&mut self, group_id: &str) {
        if !self.can_edit_shared_catalog() {
            return;
        }
        self.commit_groups_edit();
        let before_groups = self.mesh.groups.clone();
        if self.mesh.remove_group(group_id).is_none() {
            return;
        }
        let member_ids = self.mesh.group_member_ids(group_id);
        let mut pairs: Vec<(NodeProfile, NodeProfile)> = Vec::new();
        for id in member_ids {
            let Some(before) = self.mesh.get_node(id).cloned() else {
                continue;
            };
            let mut after = before.clone();
            if after.remove_group(group_id) {
                self.mesh.update_node(id, after.clone());
                pairs.push((before, after));
            }
        }
        let groups_cmd = NetworkCommand::GroupsChanged {
            before: before_groups,
            after: self.mesh.groups.clone(),
        };
        if pairs.is_empty() {
            self.push_command(groups_cmd);
        } else {
            let nodes_cmd = if pairs.len() == 1 {
                let (before, after) = pairs.remove(0);
                NetworkCommand::NodeEdited { before, after }
            } else {
                NetworkCommand::MultipleNodesEdited(pairs)
            };
            self.push_command(NetworkCommand::Compound(vec![groups_cmd, nodes_cmd]));
        }
        if self.node_group_filter == crate::app::NodeGroupFilter::Group(group_id.to_string()) {
            self.node_group_filter = crate::app::NodeGroupFilter::All;
        }
        self.save_network();
    }

    /// Adds all nodes in `ids` to all groups in `group_ids` as one undoable edit.
    pub(crate) fn add_nodes_to_groups(
        &mut self,
        ids: &[crate::graph::models::NodeId],
        group_ids: &[String],
    ) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        self.edit_nodes_in_batch(ids, |node| {
            for gid in group_ids {
                node.add_group(gid.clone());
            }
        });
    }

    /// Removes all nodes in `ids` from all groups in `group_ids` as one undoable edit.
    pub(crate) fn remove_nodes_from_groups(
        &mut self,
        ids: &[crate::graph::models::NodeId],
        group_ids: &[String],
    ) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        self.edit_nodes_in_batch(ids, |node| {
            for gid in group_ids {
                node.remove_group(gid);
            }
        });
    }

    /// Removes all nodes in `ids` from every group as one undoable edit.
    pub(crate) fn clear_nodes_groups(&mut self, ids: &[crate::graph::models::NodeId]) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        self.edit_nodes_in_batch(ids, |node| {
            node.groups.clear();
        });
    }

    /// Toggles membership of `ids` in `group_id`: removes if all are members, otherwise adds all.
    pub(crate) fn toggle_nodes_in_group(
        &mut self,
        ids: &[crate::graph::models::NodeId],
        group_id: &str,
    ) {
        let existing_nodes: Vec<&NodeProfile> = ids
            .iter()
            .filter_map(|id| self.mesh.get_node(*id))
            .collect();
        if existing_nodes.is_empty() {
            return;
        }
        let all_in_group = existing_nodes.iter().all(|node| node.in_group(group_id));
        let group = vec![group_id.to_string()];
        if all_in_group {
            self.remove_nodes_from_groups(ids, &group);
        } else {
            self.add_nodes_to_groups(ids, &group);
        }
    }

    /// Resolves `target` (creating any named groups) and adds all `ids` to those groups undoably.
    pub(crate) fn apply_import_group_target_to_nodes(
        &mut self,
        ids: &[crate::graph::models::NodeId],
        target: &crate::graph::models::ImportGroupTarget,
    ) -> Vec<String> {
        if target.is_empty() || !ids.iter().any(|id| self.mesh.get_node(*id).is_some()) {
            return Vec::new();
        }
        self.flush_open_node_edit();
        self.commit_groups_edit();
        let before_groups = self.mesh.groups.clone();
        let resolved_ids = self.mesh.resolve_import_group_target(target);
        if resolved_ids.is_empty() {
            return Vec::new();
        }
        self.record_group_assignment(before_groups, ids, &resolved_ids);
        resolved_ids
    }

    fn record_group_assignment(
        &mut self,
        before_groups: Arc<std::collections::HashMap<String, crate::graph::models::NodeGroup>>,
        ids: &[crate::graph::models::NodeId],
        resolved_ids: &[String],
    ) {
        if self.is_online_network() {
            return;
        }
        let groups_changed = self.mesh.groups != before_groups;
        let mut pairs: Vec<(NodeProfile, NodeProfile)> = Vec::new();
        for id in ids {
            let Some(before) = self.mesh.get_node(*id).cloned() else {
                continue;
            };
            let mut after = before.clone();
            for gid in resolved_ids {
                after.add_group(gid.as_str());
            }
            if after != before {
                self.mesh.update_node(*id, after.clone());
                pairs.push((before, after));
            }
        }
        let mut cmds: Vec<NetworkCommand> = Vec::new();
        if groups_changed {
            cmds.push(NetworkCommand::GroupsChanged {
                before: before_groups,
                after: self.mesh.groups.clone(),
            });
            self.new_group_color_draft = self.mesh.next_default_group_color();
        }
        if pairs.len() == 1 {
            let (before, after) = pairs.remove(0);
            cmds.push(NetworkCommand::NodeEdited { before, after });
        } else if !pairs.is_empty() {
            cmds.push(NetworkCommand::MultipleNodesEdited(pairs));
        }
        if cmds.len() == 1 {
            self.push_command(cmds.pop().expect("one group command"));
            self.save_network();
        } else if !cmds.is_empty() {
            self.push_command(NetworkCommand::Compound(cmds));
            self.save_network();
        }
    }

    /// Drops UI state that names a node the mesh no longer has. Undo and redo
    /// both add and remove nodes, and a selection, editor or link overlay left
    /// pointing at a vanished node keeps drawing and answering clicks.
    pub(crate) fn forget_missing_nodes(&mut self) {
        let present = |id: &crate::graph::models::NodeId| self.mesh.get_node(*id).is_some();

        let editing_gone = self
            .editing_node
            .as_ref()
            .is_some_and(|(id, ..)| !present(id));
        let dragging_gone = self
            .dragging_node
            .as_ref()
            .is_some_and(|dragging| !present(&dragging.id));
        let evaluate_gone = self
            .evaluate_link
            .as_ref()
            .is_some_and(|(source, target, _)| !present(source) || !present(target));
        let selected_link_gone = self
            .selected_link
            .as_ref()
            .is_some_and(|(source, target)| !present(source) || !present(target));
        let hovered_link_gone = self
            .hovered_link
            .as_ref()
            .is_some_and(|(source, target)| !present(source) || !present(target));
        let missing_selection: Vec<crate::graph::models::NodeId> = self
            .selected_nodes
            .iter()
            .copied()
            .filter(|id| !present(id))
            .collect();

        for id in missing_selection {
            self.selected_nodes.remove(&id);
        }
        if editing_gone {
            self.editing_node = None;
        }
        if dragging_gone {
            self.dragging_node = None;
        }
        if evaluate_gone {
            self.evaluate_link = None;
        }
        if selected_link_gone {
            self.selected_link = None;
            self.selected_link_eval = None;
            self.selected_link_details = None;
        }
        if hovered_link_gone {
            self.hovered_link = None;
        }
    }

    /// Selects every node the map shows (the same set as Ctrl+A).
    pub fn select_all_nodes(&mut self) {
        self.selected_nodes = super::menu_commands::visible_node_selection(&self.mesh, None);
    }

    /// Selects the shown nodes inside the current map viewport; no-op before bounds are known.
    pub fn select_nodes_in_view(&mut self) {
        if let Some(bounds) = self.visible_bounds {
            self.selected_nodes =
                super::menu_commands::visible_node_selection(&self.mesh, Some(bounds));
        }
    }

    /// The ground "Show on map" should frame for one download.
    ///
    /// A download requested for its own sake is its own extent. The ones a
    /// propagation run triggers are not: a 3 m link corridor and a clutter blob
    /// are both far too small to recognize on their own, so a corridor is framed
    /// on the two nodes it joins and a node on every link it has. A node with no
    /// links, or one that has since been deleted, falls back to the extent.
    pub(crate) fn download_focus_bounds(
        &self,
        download: &crate::engine::download_tracker::ActiveDownload,
    ) -> crate::engine::terrain::RasterBounds {
        use crate::engine::download_tracker::DownloadContext;
        let framed = match &download.request_context {
            Some(DownloadContext::LinkCorridor { a, b, .. }) => self.bounds_over_nodes(&[*a, *b]),
            Some(DownloadContext::NodeCoverage { node, .. })
            | Some(DownloadContext::ProximityBlob { node, .. }) => {
                let (incoming, outgoing) = self.mesh.get_node_links(*node);
                let mut ids = vec![*node];
                ids.extend(
                    incoming
                        .iter()
                        .map(|link| link.source_id)
                        .chain(outgoing.iter().map(|link| link.target_id)),
                );
                self.bounds_over_nodes(&ids)
            }
            None => None,
        };
        framed.unwrap_or(download.bounds)
    }

    /// The extent containing every one of these nodes that still exists, or
    /// `None` when none of them do.
    fn bounds_over_nodes(
        &self,
        ids: &[crate::graph::models::NodeId],
    ) -> Option<crate::engine::terrain::RasterBounds> {
        let mut bounds: Option<crate::engine::terrain::RasterBounds> = None;
        for node in ids.iter().filter_map(|id| self.mesh.get_node(*id)) {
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

    /// Computes the bounding coordinates `(min_lon, max_lon, min_lat, max_lat)`
    /// encompassing all active nodes (`enabled && !hidden`) in a mesh network.
    ///
    /// If no active nodes exist, falls back to framing all nodes in the network.
    /// Returns `None` if the network contains no nodes.
    pub(crate) fn active_mesh_bounds(mesh: &MeshNetwork) -> Option<(f64, f64, f64, f64)> {
        let mut min_lon = f64::MAX;
        let mut max_lon = f64::MIN;
        let mut min_lat = f64::MAX;
        let mut max_lat = f64::MIN;
        let mut count = 0;

        for node in mesh.nodes().filter(|n| n.enabled && !n.hidden) {
            min_lon = min_lon.min(node.lon);
            max_lon = max_lon.max(node.lon);
            min_lat = min_lat.min(node.lat);
            max_lat = max_lat.max(node.lat);
            count += 1;
        }

        if count == 0 {
            for node in mesh.nodes() {
                min_lon = min_lon.min(node.lon);
                max_lon = max_lon.max(node.lon);
                min_lat = min_lat.min(node.lat);
                max_lat = max_lat.max(node.lat);
                count += 1;
            }
        }

        if count > 0 {
            Some((min_lon, max_lon, min_lat, max_lat))
        } else {
            None
        }
    }

    /// Calculates the Web Mercator center position `(center_lon, center_lat)` and zoom level
    /// that fits a geographic bounding box within a given pixel viewport width and height.
    ///
    /// Returns `(center_lon, center_lat, zoom)`. Zoom assumes 256 px tiles and is clamped to
    /// 2..=15; boxes narrower than about 0.005 degrees are treated as that size so a single
    /// node does not zoom to infinity, and 20% of the viewport is kept as margin.
    pub(crate) fn calculate_fit_viewport(
        min_lon: f64,
        max_lon: f64,
        min_lat: f64,
        max_lat: f64,
        viewport_width: f64,
        viewport_height: f64,
    ) -> (f64, f64, f64) {
        let center_lon = (min_lon + max_lon) / 2.0;

        let lat_to_mercator_y = |lat_deg: f64| -> f64 {
            // Web Mercator is undefined at the poles; this is its standard latitude limit.
            let clamped_lat = lat_deg.clamp(-85.05112878, 85.05112878);
            let lat_rad = clamped_lat.to_radians();
            0.5 - ((lat_rad.tan() + (1.0 / lat_rad.cos())).ln() / (2.0 * std::f64::consts::PI))
        };

        let y_min = lat_to_mercator_y(max_lat);
        let y_max = lat_to_mercator_y(min_lat);

        let y_center = (y_min + y_max) / 2.0;
        let center_lat = ((std::f64::consts::PI * (1.0 - 2.0 * y_center))
            .sinh()
            .atan())
        .to_degrees();

        let dlon = (max_lon - min_lon).max(0.005);
        let dy = (y_max - y_min).abs().max(0.005 / 360.0);

        let usable_width = viewport_width.max(100.0) * 0.8;
        let usable_height = viewport_height.max(100.0) * 0.8;

        let zoom_lon = ((usable_width * 360.0) / (256.0 * dlon)).log2();
        let zoom_lat = (usable_height / (256.0 * dy)).log2();

        let zoom = zoom_lon.min(zoom_lat).clamp(2.0, 15.0);
        (center_lon, center_lat, zoom)
    }

    /// Returns the bounding coordinates `(min_lon, max_lon, min_lat, max_lat)`
    /// encompassing all active nodes (`enabled && !hidden`).
    ///
    /// If no active nodes exist, falls back to framing all nodes in the network.
    /// Returns `None` if the network contains no nodes.
    pub(crate) fn active_nodes_bounds(&self) -> Option<(f64, f64, f64, f64)> {
        Self::active_mesh_bounds(&self.mesh)
    }

    /// Pan and zoom the map so that all active network nodes (or all nodes if
    /// none are active) fit comfortably in the viewport.
    pub(crate) fn fit_to_active_nodes(&mut self) {
        if let Some((min_lon, max_lon, min_lat, max_lat)) = self.active_nodes_bounds() {
            self.fit_bounds(min_lon, max_lon, min_lat, max_lat);
        }
    }

    /// Returns the nodes a coverage calculation covers, for framing and range display.
    ///
    /// Mirrors `trigger_coverage_for_selection`, except that an empty selection means every
    /// enabled, visible node, and if that is empty too, every node in the network.
    pub(crate) fn evaluated_coverage_nodes(&self) -> Vec<ResolvedNodeProfile> {
        let mut nodes = Vec::new();
        if self.effective_coverage_merge_mode() == CoverageMergeMode::UniqueCoverage
            && self.selected_nodes.len() == 1
        {
            for node in self.mesh.nodes() {
                if node.enabled
                    && !node.hidden
                    && node.node_type != crate::graph::models::NodeType::Marker
                    && let Some(resolved) = self.mesh.resolve_node(node.id)
                {
                    nodes.push(resolved);
                }
            }
        } else if !self.selected_nodes.is_empty() {
            for id in &self.selected_nodes {
                if let Some(node) = self.mesh.get_node(*id)
                    && node.enabled
                    && !node.hidden
                    && node.node_type != crate::graph::models::NodeType::Marker
                    && let Some(resolved) = self.mesh.resolve_node(*id)
                {
                    nodes.push(resolved);
                }
            }
        } else {
            for node in self.mesh.nodes() {
                if node.enabled
                    && !node.hidden
                    && node.node_type != crate::graph::models::NodeType::Marker
                    && let Some(resolved) = self.mesh.resolve_node(node.id)
                {
                    nodes.push(resolved);
                }
            }
        }
        nodes.extend(self.selected_ham_coverage_nodes());
        if nodes.is_empty() {
            for node in self.mesh.nodes() {
                if let Some(resolved) = self.mesh.resolve_node(node.id) {
                    nodes.push(resolved);
                }
            }
        }
        nodes
    }

    /// Computes the geographic bounding box `(min_lon, max_lon, min_lat, max_lat)`
    /// that encloses the evaluation ranges of the provided nodes `(lat, lon, range_m)`.
    ///
    /// A flat-earth approximation (111.32 km per degree of latitude, longitude scaled by
    /// cos(lat), floored at 0.01 near the poles) that is good enough for framing the view. The
    /// result is clipped to +/-180 longitude and +/-85 latitude.
    pub(crate) fn calculate_coverage_evaluation_range_bounds(
        nodes: &[(f64, f64, Option<f64>)],
        default_range_m: f64,
    ) -> Option<(f64, f64, f64, f64)> {
        if nodes.is_empty() {
            return None;
        }

        let lat_to_m = 111320.0;
        let mut min_lat = 90.0_f64;
        let mut max_lat = -90.0_f64;
        let mut min_lon = 180.0_f64;
        let mut max_lon = -180.0_f64;

        for &(lat, lon, node_range) in nodes {
            let range = node_range.unwrap_or(default_range_m).max(0.0);
            let lat_offset = range / lat_to_m;
            let lon_scale = lat.to_radians().cos().abs().max(0.01);
            let lon_offset = range / (lat_to_m * lon_scale);

            min_lat = min_lat.min(lat - lat_offset);
            max_lat = max_lat.max(lat + lat_offset);
            min_lon = min_lon.min(lon - lon_offset);
            max_lon = max_lon.max(lon + lon_offset);
        }

        if min_lon <= max_lon && min_lat <= max_lat {
            Some((
                min_lon.max(-180.0),
                max_lon.min(180.0),
                min_lat.max(-85.0),
                max_lat.min(85.0),
            ))
        } else {
            None
        }
    }

    /// Returns the geographic bounding box enclosing the evaluation range of all evaluated nodes.
    pub(crate) fn coverage_evaluation_range_bounds(&self) -> Option<(f64, f64, f64, f64)> {
        let nodes = self.evaluated_coverage_nodes();
        let items: Vec<(f64, f64, Option<f64>)> = nodes
            .iter()
            .map(|n| (n.lat, n.lon, n.coverage_range_m))
            .collect();
        Self::calculate_coverage_evaluation_range_bounds(&items, self.coverage_range_m)
    }

    /// Pan and zoom the viewport to exactly fit the range of coverage evaluation.
    pub(crate) fn fit_to_coverage_range(&mut self) {
        if let Some((min_lon, max_lon, min_lat, max_lat)) = self.coverage_evaluation_range_bounds()
        {
            self.fit_bounds(min_lon, max_lon, min_lat, max_lat);
        }
    }

    /// Computes the geographic bounding box `(min_lon, max_lon, min_lat, max_lat)`
    /// that encloses all visible hexels according to the fade margin settings.
    ///
    /// Skips cells with no polygon, a fully transparent color, or an SNR below the marginal
    /// threshold (and below the Best Unit threshold in that mode).
    pub(crate) fn calculate_visible_coverage_bounds(
        cells: &[HexCell],
        snr_marginal: f64,
        best_unit_threshold: f64,
        merge_mode: CoverageMergeMode,
    ) -> Option<(f64, f64, f64, f64)> {
        if cells.is_empty() {
            return None;
        }

        let mut min_lon = f64::MAX;
        let mut max_lon = f64::MIN;
        let mut min_lat = f64::MAX;
        let mut max_lat = f64::MIN;
        let mut found_any = false;

        for hex in cells {
            if hex.polygon.is_empty() || hex.color_rgba.3 == 0 {
                continue;
            }

            let visible = hex.snr_db >= snr_marginal
                && (merge_mode != CoverageMergeMode::BestUnit || hex.snr_db >= best_unit_threshold);

            if !visible {
                continue;
            }

            for &(lat, lon) in &hex.polygon {
                min_lon = min_lon.min(lon);
                max_lon = max_lon.max(lon);
                min_lat = min_lat.min(lat);
                max_lat = max_lat.max(lat);
                found_any = true;
            }
        }

        if found_any && min_lon <= max_lon && min_lat <= max_lat {
            Some((min_lon, max_lon, min_lat, max_lat))
        } else {
            None
        }
    }

    fn fit_coverage_source(&self) -> (&Arc<Vec<HexCell>>, (f64, f64, CoverageMergeMode)) {
        let (overlay, cells) = self.coverage_map_layer();
        let is_rf = overlay == crate::app::coverage_workspace::ActiveCoverageOverlay::Rf;
        let thresholds = if is_rf {
            (
                self.mesh.config.snr_color_marginal,
                self.mesh.config.best_unit_threshold,
                self.effective_coverage_merge_mode(),
            )
        } else {
            (
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
                CoverageMergeMode::MaxFadeMargin,
            )
        };
        let cells = if is_rf && cells.is_empty() {
            &self.previous_coverage_cache
        } else {
            cells
        };
        (cells, thresholds)
    }

    pub(crate) fn has_evaluation_range(&self) -> bool {
        self.mesh.node_count() > 0
            || (self.effective_show_amateur_overlay() && !self.amateur.selected.is_empty())
    }

    pub(crate) fn fit_overlay_blocker(&self) -> Option<&'static str> {
        if self.fit_coverage_job.is_some() {
            Some("Checking the active overlay bounds…")
        } else if self.coverage_opacity <= 0.0 {
            Some("Increase coverage opacity in Layers to show the overlay.")
        } else if self.coverage_map_layer().1.is_empty() && self.fit_coverage_source().0.is_empty()
        {
            Some("Calculate coverage or show an analysis overlay to fit it.")
        } else {
            None
        }
    }

    /// Scan geometry off-thread and frame it only while its overlay is current.
    pub(crate) fn fit_to_visible_coverage(&mut self, ctx: &egui::Context) {
        if self.fit_overlay_blocker().is_some() {
            return;
        }
        let (cells, thresholds) = self.fit_coverage_source();
        let cells = cells.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        self.fit_coverage_job = Some(crate::app::coverage_workspace::FitCoverageJob {
            cells: Arc::downgrade(&cells),
            thresholds,
            receiver,
        });
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(Self::calculate_visible_coverage_bounds(
                &cells,
                thresholds.0,
                thresholds.1,
                thresholds.2,
            ));
            ctx.request_repaint();
        });
    }

    fn poll_fit_coverage(&mut self) {
        let Some(job) = self.fit_coverage_job.as_ref() else {
            return;
        };
        let result = match job.receiver.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
        };
        let (cells, thresholds) = self.fit_coverage_source();
        let matching = job.cells.as_ptr() == Arc::as_ptr(cells)
            && job.thresholds == thresholds
            && self.coverage_opacity > 0.0;
        self.fit_coverage_job = None;
        if matching {
            if let Some((min_lon, max_lon, min_lat, max_lat)) = result {
                self.fit_bounds(min_lon, max_lon, min_lat, max_lat);
            } else {
                self.error_dialog =
                    Some("The active overlay contains no drawable coverage cells.".into());
            }
        }
    }

    /// Centers and zooms the map on the given box. Ignores an inverted box. Falls back to the
    /// last window size, or 800x600, when the map viewport has not been measured yet.
    pub(crate) fn fit_bounds(&mut self, min_lon: f64, max_lon: f64, min_lat: f64, max_lat: f64) {
        if min_lon <= max_lon && min_lat <= max_lat {
            let (w, h) = if let Some(size) = self.map_viewport_size {
                (size.x as f64, size.y as f64)
            } else {
                (
                    if self.last_window_width > 10.0 {
                        self.last_window_width as f64
                    } else {
                        800.0
                    },
                    if self.last_window_height > 10.0 {
                        self.last_window_height as f64
                    } else {
                        600.0
                    },
                )
            };

            let (center_lon, center_lat, zoom) =
                Self::calculate_fit_viewport(min_lon, max_lon, min_lat, max_lat, w, h);

            self.map_manager
                .memory
                .center_at(Position::new(center_lon, center_lat));
            let _ = self.map_manager.memory.set_zoom(zoom);
        }
    }

    /// First-frame window setup: with no saved window size, resizes to 60% of the monitor and
    /// saves it; then applies the pending initial fit once the content rect has a usable size.
    pub(crate) fn apply_initial_window_size(&mut self, ui: &mut egui::Ui) {
        if self.needs_initial_resize {
            self.needs_initial_resize = false;
            let monitor_size = ui.ctx().input(|i| i.viewport().monitor_size);
            if let Some(mon_size) = monitor_size {
                let width = mon_size.x * 0.6;
                let height = mon_size.y * 0.6;
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(width, height)));
                self.last_window_width = width;
                self.last_window_height = height;
                self.last_window_maximized = false;
                let cfg = WindowConfig {
                    width,
                    height,
                    maximized: false,
                };
                self.queue_window_config_save(cfg);
            }
        }

        if let Some((min_lon, max_lon, min_lat, max_lat)) = self.needs_initial_fit.take() {
            let width = ui.ctx().content_rect().width();
            let height = ui.ctx().content_rect().height();
            if width > 10.0 && height > 10.0 {
                self.last_window_width = width;
                self.last_window_height = height;
                self.fit_bounds(min_lon, max_lon, min_lat, max_lat);
            } else {
                // If the screen rect isn't ready yet, put it back for the next frame
                self.needs_initial_fit = Some((min_lon, max_lon, min_lat, max_lat));
            }
        }
    }

    /// Kick a background terrain prefetch for tiles within coverage range of
    /// every visible node. Cheap to call every frame: the tile-set check runs
    /// at most once per 2s here, and the terrain manager additionally skips
    /// passes whose disc set hasn't changed.
    pub(crate) fn maybe_prefetch_coverage_tiles(&mut self) {
        if !self.prefetch_coverage_terrain || self.is_calculating {
            return;
        }
        // Don't churn the prefetcher mid-drag; it runs once the drag ends.
        if self.dragging_node.is_some() {
            return;
        }
        let now = std::time::Instant::now();
        if let Some(last) = self.last_prefetch_poll
            && now.duration_since(last) < std::time::Duration::from_secs(2)
        {
            return;
        }
        self.last_prefetch_poll = Some(now);

        let global_range_m = self.coverage_range_m;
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
        if version != self.last_terrain_data_version {
            self.last_terrain_data_version = version;
            self.terrain_refresh_pending_since = Some(std::time::Instant::now());
        }

        let Some(pending_since) = self.terrain_refresh_pending_since else {
            return;
        };
        if pending_since.elapsed() < std::time::Duration::from_secs(2) {
            // Keep frames coming so the debounce window can elapse even when
            // the user isn't interacting.
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
            return;
        }
        self.terrain_refresh_pending_since = None;

        if self.show_srtm_options
            && let Some(srtm) = self.map_manager.srtm_tiles.as_mut()
        {
            srtm.clear_cache();
        }

        if self.selected_link_eval.is_some()
            && let Some((src_id, dst_id)) = self.selected_link
            && let (Some(n_src), Some(n_dst)) = (
                self.mesh.resolve_node(src_id),
                self.mesh.resolve_node(dst_id),
            )
        {
            self.selected_link_eval = None;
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
        self.coverage_population_rx = Some(rx);

        let coverage_cache = self.coverage_cache.clone();
        let free_space_centers = self.coverage_free_space_centers.clone();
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

    /// Per-frame UI-thread drain of every worker channel (links, coverage, I/O, site scores,
    /// downloads). Uses only non-blocking `try_recv`, and each handler checks the epoch, version
    /// or identity carried by the message so replies for superseded work are discarded.
    pub(crate) fn process_background_messages(&mut self, ctx: &egui::Context) {
        self.coverage_hover.begin_frame();
        if self.coverage_palette_pending {
            self.apply_best_unit_palette(ctx);
        }
        self.poll_fit_coverage();
        if let Some(rx) = self.ruler_profile_rx.as_ref() {
            match rx.try_recv() {
                Ok((revision, profile)) => {
                    self.ruler_profile_rx = None;
                    self.ruler_profile_cancel = None;
                    if self.ruler_profile_pending_revision == Some(revision) {
                        self.ruler_profile_pending_revision = None;
                        self.ruler_profile = profile;
                    }
                    self.start_ruler_profile_if_ready(ctx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.ruler_profile_rx = None;
                    self.ruler_profile_cancel = None;
                    self.ruler_profile_pending_revision = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.coverage_population_rx {
            match rx.try_recv() {
                Ok((version, data_revision, population)) => {
                    self.coverage_population_rx = None;
                    if version == self.active_coverage_version {
                        self.coverage_population = Some(population);
                        self.coverage_population_data_revision = data_revision;
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.coverage_population_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.current_full_coverage().is_some()
            && self.coverage_population.is_some()
            && self.coverage_population_rx.is_none()
            && self.coverage_population_data_revision != self.population_manager.data_revision()
        {
            self.start_coverage_population_calculation(ctx);
        }
        // Noise floors are sampled once per link solve, so a WorldPop tile that
        // finishes downloading afterwards leaves every node's population field
        // reading "None" until something unrelated forces a recalculation. The
        // guards keep this to one re-run per tile: the revision only moves when
        // a tile is actually loaded, and a run in flight will publish the newer
        // revision itself.
        if !self.is_calculating
            && !self.ambient_noise_results.is_empty()
            && self.ambient_noise_population_data_revision
                != self.population_manager.data_revision()
        {
            self.trigger_recalculation(ctx, None);
        }
        self.poll_link_profile();
        self.poll_link_profile_export();
        let mut link_messages = Vec::new();
        if let Some(rx) = &self.link_eval_rx {
            while let Ok(message) = rx.try_recv() {
                link_messages.push(message);
            }
        }
        for message in link_messages {
            match message {
                crate::app::LinkEvaluationMessage::Path {
                    kind,
                    source_id,
                    target_id,
                    endpoints,
                    points,
                    identity,
                } => {
                    let key = (kind, source_id, target_id);
                    if self.link_eval_pending.get(&key) != Some(&identity) {
                        continue;
                    }
                    self.link_eval_pending.remove(&key);
                    if self.link_evaluation_identity(source_id, target_id).as_ref()
                        != Some(&identity)
                    {
                        continue;
                    }
                    match kind {
                        crate::app::LinkPathKind::Preview => {
                            let current_endpoints = self
                                .mesh
                                .get_node(source_id)
                                .zip(self.mesh.get_node(target_id))
                                .map(|(src, dst)| [(src.lat, src.lon), (dst.lat, dst.lon)]);
                            if current_endpoints == Some(endpoints) {
                                self.preview_link_eval = Some(crate::app::PreviewLinkEval {
                                    source_id,
                                    target_id,
                                    endpoints,
                                    points,
                                });
                            }
                        }
                        crate::app::LinkPathKind::SelectedOverlay => {
                            let current_endpoints = self
                                .mesh
                                .get_node(source_id)
                                .zip(self.mesh.get_node(target_id))
                                .map(|(src, dst)| [(src.lat, src.lon), (dst.lat, dst.lon)]);
                            if self.selected_link == Some((source_id, target_id))
                                && current_endpoints == Some(endpoints)
                            {
                                self.selected_link_eval = Some(points);
                            }
                        }
                    }
                }
            }
        }

        let mut selected_link_details = None;
        let mut selected_link_details_disconnected = false;
        if let Some(rx) = &self.selected_link_details_rx {
            match rx.try_recv() {
                Ok(details) => selected_link_details = Some(details),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    selected_link_details_disconnected = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(details) = selected_link_details {
            self.selected_link_details_pending = None;
            self.selected_link_details_rx = None;
            if self.selected_link == Some((details.source_id, details.target_id))
                && details.propagation == self.propagation_settings
                && details.document_epoch == self.network_document.epoch
                && details.authored_revision == self.network_document.revision
            {
                self.selected_link_details = Some(details);
            }
        } else if selected_link_details_disconnected {
            self.selected_link_details_pending = None;
            self.selected_link_details_rx = None;
        }

        let mut area_count_result = None;
        let mut area_count_disconnected = false;
        if let Some(rx) = &self.download_area_count_rx {
            match rx.try_recv() {
                Ok(result) => area_count_result = Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    area_count_disconnected = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(result) = area_count_result {
            self.show_download_area_confirm = Some(result);
            self.download_area_count_rx = None;
        } else if area_count_disconnected {
            self.download_area_count_rx = None;
        }

        let mut lc_area_count_result = None;
        let mut lc_area_count_disconnected = false;
        if let Some(rx) = &self.land_cover_download_area_count_rx {
            match rx.try_recv() {
                Ok(result) => lc_area_count_result = Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    lc_area_count_disconnected = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(result) = lc_area_count_result {
            self.show_land_cover_download_area_confirm = Some(result);
            self.land_cover_download_area_count_rx = None;
        } else if lc_area_count_disconnected {
            self.land_cover_download_area_count_rx = None;
        }

        if let Some(rx) = &self.gpu_engine_rx
            && let Ok(engine) = rx.try_recv()
        {
            self.gpu_engine = engine;
            self.use_gpu_acceleration = self.gpu_engine.is_some();
            self.gpu_engine_rx = None;
        }

        if let Some(rx) = &self.site_score_rx {
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok((generation, use_population, id, signature, score)) => {
                        self.site_score_cache.insert_if_current(
                            generation,
                            use_population,
                            id,
                            signature,
                            score,
                        );
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected {
                self.site_score_rx = None;
                self.site_score_cache.active_worker_population = None;
            }
        }

        let mut calc_disconnected = false;
        if let Some(rx) = &self.calc_rx {
            let frame = calc_frame_messages(rx);
            calc_disconnected = frame.disconnected;
            if frame.budget_exhausted {
                ctx.request_repaint();
            }
            for msg in frame.messages {
                match msg {
                    CalcMessage::Progress(done, total, status) => {
                        self.calc_progress = if total > 0 {
                            (done as f32 / total as f32).clamp(0.0, 1.0)
                        } else {
                            1.0
                        };
                        self.calc_status = status;
                    }
                    CalcMessage::Phases(updates) => {
                        for update in updates {
                            self.link_phases.apply(update);
                        }
                    }
                    CalcMessage::NodeStages(stage, stages) => {
                        for (node_id, fraction) in stages {
                            self.node_work.begin(
                                node_id,
                                crate::app::node_work::WorkSource::Links,
                                stage,
                            );
                            self.node_work.advance(node_id, fraction);
                        }
                    }
                    CalcMessage::NodesRetired(node_ids) => {
                        for node_id in node_ids {
                            self.node_work
                                .finish(node_id, crate::app::node_work::WorkSource::Links);
                        }
                    }
                    CalcMessage::PartialResult(links) => {
                        for link in links {
                            self.mesh.add_link(link);
                        }
                    }
                    CalcMessage::NoiseResults(results, population_data_revision) => {
                        self.ambient_noise_results.extend(results);
                        self.ambient_noise_population_data_revision = population_data_revision;
                    }
                    CalcMessage::LinkCacheStarted(cache) => {
                        let changed = self.mesh.network_link_cache.as_ref().is_none_or(|old| {
                            old.inputs != cache.inputs || old.len() != cache.len()
                        });
                        if changed {
                            self.document_save.note_link_cache_change();
                        }
                        let old = self.mesh.network_link_cache.replace(cache);
                        if old.is_some() {
                            rayon::spawn(move || drop(old));
                        }
                    }
                    CalcMessage::LinkCacheRecords(records) => {
                        if let Some(cache) = &mut self.mesh.network_link_cache {
                            let previous = cache.len();
                            cache.append(records);
                            if cache.len() != previous {
                                self.document_save.note_link_cache_change();
                            }
                        }
                    }
                    CalcMessage::LinkInputs(inputs) => {
                        if !self.links_superseded {
                            self.mesh.links_inputs = Some(inputs);
                        }
                    }
                    CalcMessage::Finished => {
                        self.is_calculating = false;
                        self.calc_cancel = None;
                        self.node_health.invalidate();
                        self.centrality_cache.clear();
                        self.node_sort_scores.invalidate();
                        self.link_phases.finish();
                        // Badges outlive the run that raised them otherwise.
                        // Nothing in the link pass reports a node as finished
                        // individually, so without this every node kept the
                        // stage it was last seen in -- typically "Fetching
                        // LiDAR 100%" -- for the rest of the session, next to
                        // links that had plainly already been drawn.
                        //
                        // Only this pass's badges: the two passes share one
                        // tracker, and clearing all of it would erase badges
                        // belonging to a coverage run that is still going.
                        self.node_work.retire_links();
                    }
                }
            }
        }
        if calc_disconnected {
            self.calc_rx = None;
            self.calc_cancel = None;
            if self.is_calculating {
                self.is_calculating = false;
                self.links_superseded = true;
                self.mesh.links_inputs = None;
                self.node_health.invalidate();
                self.centrality_cache.clear();
                self.link_phases.finish();
                self.node_work.retire_links();
            }
        }

        let mut io_messages = Vec::new();
        if let Some(rx) = &self.io_rx {
            while let Ok(msg) = rx.try_recv() {
                io_messages.push(msg);
            }
        }

        for msg in io_messages {
            match msg {
                crate::app::IoMessage::CoverageBudgetExceeded(version, pending) => {
                    if version == self.active_coverage_version {
                        self.is_calculating_coverage = false;
                        self.coverage_phases = Default::default();
                        self.pending_coverage_request = Some(pending);
                    }
                }
                crate::app::IoMessage::CoverageTerrainMissing(version, pending) => {
                    let config = self.terrain_manager.config();
                    if version == self.active_coverage_version
                        && config.ask_to_enable_missing_terrain
                        && !pending.notice.dataset.is_enabled(&config)
                    {
                        self.pending_coverage_terrain = Some(pending);
                    }
                }
                crate::app::IoMessage::StartupNetworkLoadFinished(request) => {
                    if !self.network_document.finish_load(request) {
                        continue;
                    }
                    self.coverage_workspace_ready = true;
                    self.mesh.config.coverage_workspace = Some(self.coverage_workspace());
                }
                crate::app::IoMessage::NetworkLoaded(loaded) => {
                    let crate::app::LoadedNetwork {
                        duration,
                        path,
                        mesh,
                        baseline,
                        remember,
                        migrated,
                        request,
                    } = *loaded;
                    // Only the awaited load can have been overtaken by edits.
                    // A stale one was canceled or superseded, so it is dropped
                    // silently even when no other load is still running.
                    let current = self.network_document.is_current_load(request);
                    if !self.network_document.finish_load(request) {
                        if current {
                            self.cancel_bundle_adoption();
                            self.error_dialog = Some("The current project changed while the selected file was loading. Its changes were retained; open the file again to continue.".into());
                        }
                        continue;
                    }
                    self.current_network_path = Some(path.clone());
                    self.mesh = mesh;
                    self.apply_imported_bundle_assumptions(&path, ctx);
                    self.finish_network_install(baseline, ctx, true);
                    if remember {
                        self.add_recent_network(path.clone());
                    }
                    if migrated {
                        self.migration_warning = Some(
                            "An old network version was found and migrated in memory. Save the network to write the current format.".to_string(),
                        );
                    }
                    println!(
                        "[Timing] Loaded network from {} (took {} ms)",
                        path.display(),
                        duration.as_millis()
                    );
                }
                crate::app::IoMessage::NetworkLoadFailed(request, error) => {
                    // Edits made while loading do not change that the awaited
                    // load failed, so it is reported either way. Stale ones are
                    // dropped silently.
                    let current = self.network_document.is_current_load(request);
                    self.network_document.finish_load(request);
                    if current {
                        self.cancel_bundle_adoption();
                        // A failed explicit load can supersede the startup
                        // worker. Finish initialization for the retained mesh.
                        self.coverage_workspace_ready = true;
                        self.mesh.config.coverage_workspace = Some(self.coverage_workspace());
                        self.error_dialog = Some(error);
                    }
                }
                crate::app::IoMessage::CacheBudgetsLoaded(activation) => {
                    let budgets = self.cache_budget_state.loaded(activation);
                    crate::engine::disk_cache::set_budgets(budgets);
                    crate::engine::disk_cache::request_eviction();
                }
                crate::app::IoMessage::SettingsSaveFinished(kind, generation, result) => {
                    if kind == crate::app::SettingsSaveKind::CacheBudgets {
                        if let Some(budgets) = self.cache_budget_state.finish_save(
                            &mut self.settings_save_state,
                            generation,
                            result,
                        ) {
                            crate::engine::disk_cache::set_budgets(budgets);
                            crate::engine::disk_cache::request_eviction();
                        }
                    } else {
                        self.settings_save_state.finish(kind, generation, result);
                    }
                }
                crate::app::IoMessage::CacheDirectoryPrepared(generation, result) => {
                    let kind = crate::app::SettingsSaveKind::CacheDirectory;
                    let result = result.and_then(|prepared| {
                        let sources_match = self.local_data.ready_for_cache_change()
                            && self.cache_source_revisions() == prepared.source_revisions
                            && self.terrain_manager.config().local_dem_sources
                                == prepared.terrain_manager.config().local_dem_sources
                            && self.land_cover_config.worldcover_sources
                                == prepared.land_cover_manager.worldcover_sources();
                        sources_match.then_some(prepared).ok_or_else(|| {
                            "Registered sources changed during preparation. Apply the cache folder again.".to_owned()
                        })
                    });
                    match result {
                        Ok(prepared)
                            if self.settings_save_state.finish(kind, generation, Ok(())) =>
                        {
                            let target = prepared.target.clone();
                            self.apply_cache_layout(ctx, prepared);
                            self.queue_settings_save(kind, &CACHE_DIRECTORY_SAVE, move || {
                                crate::app::config::save_cache_directory(&target)
                            });
                        }
                        Err(error) => {
                            self.settings_save_state
                                .finish(kind, generation, Err(error));
                        }
                        _ => {}
                    }
                }
                crate::app::IoMessage::NodesImported(duration, mut nodes, epoch, groups) => {
                    if self.is_online_network() || epoch != self.network_document.epoch {
                        continue;
                    }
                    println!(
                        "[Timing] Loaded Legacy Site List (took {} ms)",
                        duration.as_millis()
                    );
                    if let Err(error) = resolve_legacy_import_ids(&mut self.mesh, &mut nodes) {
                        self.compaction_warning_dismissed = false;
                        self.error_dialog = Some(error);
                        continue;
                    }
                    // Paired with whatever each import overwrote, so the whole
                    // file lands as one undoable step rather than as a change
                    // the user can only walk back by reloading.
                    self.flush_system_selection_edits();
                    self.commit_groups_edit();
                    let before_groups = self.mesh.groups.clone();
                    let resolved_pre_groups = if nodes.is_empty() {
                        Vec::new()
                    } else {
                        self.mesh.resolve_import_group_target(&groups.target)
                    };
                    let mut imported: Vec<(Option<NodeProfile>, NodeProfile)> = Vec::new();
                    let mut imported_ids: Vec<crate::graph::models::NodeId> = Vec::new();
                    let mut added_count: usize = 0;
                    let mut updated_count: usize = 0;
                    let mut import_commands = Vec::new();
                    for mut node in nodes {
                        let replaced = self.mesh.get_node(node.id).cloned();
                        if let Some(existing) = &replaced {
                            node.attributes.clone_from(&existing.attributes);
                            for gid in &existing.groups {
                                node.add_group(gid.clone());
                            }
                        }
                        for gid in &resolved_pre_groups {
                            node.add_group(gid.clone());
                        }
                        if replaced.as_ref() == Some(&node) {
                            imported_ids.push(node.id);
                            continue;
                        }
                        if let Some(system) = &node.system_id
                            && let Some(command) = self.materialize_system_command(system)
                        {
                            import_commands.push(command);
                        }
                        if replaced.is_some() {
                            updated_count += 1;
                        } else {
                            added_count += 1;
                        }
                        imported_ids.push(node.id);
                        self.mesh.add_node(node.clone());
                        imported.push((replaced, node));
                    }
                    if self.mesh.groups != before_groups {
                        import_commands.push(NetworkCommand::GroupsChanged {
                            before: before_groups,
                            after: self.mesh.groups.clone(),
                        });
                        self.new_group_color_draft = self.mesh.next_default_group_color();
                    }
                    if !imported.is_empty() {
                        import_commands.push(NetworkCommand::MultipleNodesImported(imported));
                        self.push_command(if import_commands.len() == 1 {
                            import_commands.pop().expect("one import command")
                        } else {
                            NetworkCommand::Compound(import_commands)
                        });
                        self.save_network();
                        self.trigger_recalculation(ctx, None);
                    }
                    if !imported_ids.is_empty() {
                        self.node_import_report = Some(crate::app::NodeImportReport {
                            title: "Site List Import".to_string(),
                            summary: format!(
                                "Processed {} site{} ({} added, {} updated).",
                                imported_ids.len(),
                                if imported_ids.len() == 1 { "" } else { "s" },
                                added_count,
                                updated_count,
                            ),
                            default_group_suggestion: groups.suggested_name,
                            node_ids: imported_ids,
                            group_target: Default::default(),
                        });
                    }
                }
                crate::app::IoMessage::ImportError(error) => {
                    self.error_dialog = Some(error);
                }
                crate::app::IoMessage::RadioMobileImported(
                    duration,
                    mesh,
                    result,
                    epoch,
                    revision,
                    groups,
                ) => {
                    if self.is_online_network() || epoch != self.network_document.epoch {
                        continue;
                    }
                    if revision != self.network_document.authored_revision() {
                        self.error_dialog = Some("The network changed while importing. Your edits were retained; retry the import to apply it to the current network.".into());
                        continue;
                    }
                    let applied_changes = result.added_nodes > 0 || result.changed_systems > 0;
                    if applied_changes {
                        // The import worker started from a copy of this network,
                        // so what arrives is a merge rather than a replacement:
                        // record the swap instead of dropping the history.
                        let before = std::sync::Arc::new(std::mem::replace(&mut self.mesh, mesh));
                        self.coverage_hex_resolution_m = self.mesh.config.coverage_hex_resolution_m;
                        self.coverage_range_m = self.mesh.config.coverage_range_m;
                        self.new_group_color_draft = self.mesh.next_default_group_color();
                        let after = std::sync::Arc::new(self.mesh.clone());
                        self.push_command(NetworkCommand::NetworkReplaced { before, after });
                        self.save_network();
                        self.trigger_recalculation(ctx, None);
                    }
                    if !result.added_node_ids.is_empty() {
                        self.node_import_report = Some(crate::app::NodeImportReport {
                            title: "Radio Mobile Import".to_string(),
                            summary: format!(
                                "Added {} node{} ({} unchanged, {} system{} changed).",
                                result.added_nodes,
                                if result.added_nodes == 1 { "" } else { "s" },
                                result.unchanged_nodes,
                                result.changed_systems,
                                if result.changed_systems == 1 { "" } else { "s" },
                            ),
                            default_group_suggestion: groups.suggested_name,
                            node_ids: result.added_node_ids.clone(),
                            group_target: Default::default(),
                        });
                    }
                    if !result.units_with_multiple_systems.is_empty() {
                        self.show_rm_warnings = Some(result.units_with_multiple_systems);
                    }
                    if !result.node_collisions.is_empty() {
                        self.rm_import_collisions = Some(crate::app::RmImportConflicts {
                            collisions: result
                                .node_collisions
                                .into_iter()
                                .map(|collision| crate::app::RmImportCollision {
                                    ours: collision.ours,
                                    theirs: collision.theirs,
                                    use_theirs: false,
                                })
                                .collect(),
                            group_target: groups.target,
                        });
                    } else if !applied_changes && result.unchanged_nodes > 0 {
                        self.rm_import_no_changes = Some(result.unchanged_nodes);
                    }
                    println!(
                        "[Timing] Loaded Radio Mobile export (took {} ms)",
                        duration.as_millis()
                    );
                }
                crate::app::IoMessage::NetworkMerged(
                    duration,
                    path,
                    mesh,
                    result,
                    epoch,
                    revision,
                ) => {
                    if self.is_online_network() || epoch != self.network_document.epoch {
                        continue;
                    }
                    if revision != self.network_document.authored_revision() {
                        self.error_dialog = Some("The network changed while importing. Your edits were retained; retry the import to apply it to the current network.".into());
                        continue;
                    }
                    if result.changed_network() {
                        // The worker merged into a copy of this network, so
                        // what arrives is the network plus the import: record
                        // the swap rather than dropping the undo history.
                        let before = std::sync::Arc::new(std::mem::replace(&mut self.mesh, mesh));
                        self.new_group_color_draft = self.mesh.next_default_group_color();
                        let after = std::sync::Arc::new(self.mesh.clone());
                        self.push_command(NetworkCommand::NetworkReplaced { before, after });
                        self.save_network();
                        self.trigger_recalculation(ctx, None);
                    }
                    println!(
                        "[Timing] Merged network from {} (took {} ms)",
                        path.display(),
                        duration.as_millis()
                    );
                    let default_group_suggestion = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default()
                        .to_string();
                    self.network_merge_report = Some(crate::app::NetworkMergeReport {
                        path,
                        result,
                        default_group_suggestion,
                        group_target: Default::default(),
                    });
                }
                crate::app::IoMessage::LinksExported(path) => {
                    self.calc_status = format!("Exported links to {}", path.display());
                }
            }
        }

        let mut site_finder_import = None;
        self.poll_site_suppression(ctx);
        if self.performance.poll() {
            self.performance.calibrate_coverage(&mut self.coverage_eta);
        }
        let mut site_finder_import_disconnected = false;
        if let Some(rx) = &self.site_finder_import_rx {
            match rx.try_recv() {
                Ok(result) => site_finder_import = Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    site_finder_import_disconnected = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(result) = site_finder_import {
            self.site_finder_import_rx = None;
            if self.site_finder_import_epoch != self.network_document.epoch {
                self.site_finder_status =
                    "Import discarded because the network document changed.".into();
            } else {
                match result {
                    Ok((path, export)) => {
                        self.reset_site_water_snapshot();
                        self.site_finder_suppression_work.cancel();
                        self.site_finder_show_resolution_preview = false;
                        self.invalidate_site_rankings();
                        self.site_finder_results = export.results;
                        self.site_finder_overlay_results = export.overlay_results;
                        self.site_finder_overlay_baseline = self.site_finder_overlay_results.len();
                        self.site_finder_display_suppression = export.display_suppression;
                        self.site_finder_completed_assumptions = export.assumptions.map(Arc::new);
                        self.site_finder_scan_assumptions = None;
                        self.site_finder_scan_coverage = None;
                        self.site_finder_start_time = None;
                        self.site_finder_version = self.site_finder_version.wrapping_add(1);
                        self.site_finder_cancel_flag.store(
                            self.site_finder_version,
                            std::sync::atomic::Ordering::SeqCst,
                        );
                        (self.site_finder_tx, self.site_finder_rx) =
                            crate::site_results::latest_channel();
                        self.site_finder_raster = None;
                        self.site_finder_vector_cache = None;
                        self.site_finder_vector_work.cancel();
                        self.site_finder_raster_work.cancel();
                        self.site_finder_render_revision =
                            self.site_finder_render_revision.wrapping_add(1);
                        self.highlighted_site = None;
                        self.site_workbench.shortlist.clear();
                        self.site_finder_progress = 1.0;
                        let total =
                            self.site_finder_results.len() + self.site_finder_overlay_results.len();
                        self.site_finder_status =
                            format!("Imported {total} cells from {}", path.display());
                    }
                    Err(error) => self.site_finder_status = format!("Import failed: {error}"),
                }
            }
        } else if site_finder_import_disconnected {
            self.site_finder_import_rx = None;
        }

        // Each update may carry hundreds of polygons. Work through a bounded
        // amount per frame so finishing a large run cannot monopolize egui's
        // UI thread; progress-only updates drain with a higher cap so large
        // cached runs do not throttle behind the UI refresh rate.
        let mut hex_updates = 0usize;
        let mut progress_updates = 0usize;
        while hex_updates < COVERAGE_UPDATES_PER_FRAME
            && progress_updates < COVERAGE_PROGRESS_UPDATES_PER_FRAME
        {
            let Some(mut update) = super::coverage_hover::take_update(
                &mut self.coverage_hover,
                &mut self.pending_coverage_update,
                &self.coverage_rx,
                &self.coverage_cache,
                super::coverage_hover::Publication {
                    version: self.active_coverage_version,
                    started: self.has_received_first_chunk_for_version,
                },
            ) else {
                break;
            };
            let is_current = update.version == self.active_coverage_version;
            let counts_as_hex_work = !update.hexes.is_empty() || update.is_finished;
            let finished_current = is_current && update.is_finished;
            // Only the current run may touch badges. A superseded worker keeps
            // sending for a while after it is canceled, and its readings are
            // about a selection that is no longer on screen. Its badges are
            // retired wholesale by `begin_coverage_run`, so nothing here has to
            // guess which of them are still wanted.
            if is_current {
                if let Some((node_id, stage, fraction)) = update.node_progress.take() {
                    self.node_work.begin(
                        node_id,
                        crate::app::node_work::WorkSource::Coverage(update.version),
                        stage,
                    );
                    self.node_work.advance(node_id, fraction);
                }
                if let Some(node_id) = update.finished_node.take() {
                    self.node_work.finish(
                        node_id,
                        crate::app::node_work::WorkSource::Coverage(update.version),
                    );
                }
            }
            if is_current {
                let style = if self.has_received_first_chunk_for_version {
                    self.coverage_visual_style.as_mut()
                } else {
                    self.pending_coverage_visual_style.as_mut()
                };
                if let Some(style) = style {
                    style.apply_grid_resolution(update.grid_resolution_m);
                }
                for phase in update.phases.drain(..) {
                    self.coverage_phases.apply(phase);
                }
                // Retire the on-screen coverage only once the new version
                // delivers actual results (progress-only updates arrive as soon
                // as computation starts). A finished, complete coverage is kept
                // as the dimmed "stale" layer until its replacement lands; a
                // partial one from a canceled run would flicker, so it is
                // dropped and whatever stale layer we already have stays up.
                if !self.has_received_first_chunk_for_version
                    && (!update.hexes.is_empty() || update.is_finished)
                {
                    // Drop a blur of the previous snapshot before accepting
                    // cells from this run; that worker may still be finishing.
                    self.coverage_visual_rx = None;
                    self.coverage_visual_cancel
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    let processed = self.processed_coverage_cache.take();
                    if self.coverage_cache_complete && !self.coverage_cache.is_empty() {
                        self.previous_coverage_cache = std::mem::take(&mut self.coverage_cache);
                        self.previous_coverage_mesh_cache.reset();
                        self.previous_coverage_mesh_cache.entry =
                            self.coverage_mesh_cache.take_entry().and_then(|cache| {
                                cache.into_stale(&self.previous_coverage_cache, processed.as_ref())
                            });
                    } else {
                        self.coverage_cache = std::sync::Arc::new(Vec::new());
                        self.coverage_mesh_cache.reset();
                    }
                    self.coverage_visual_style = self.pending_coverage_visual_style.take();
                    self.coverage_display_preview = update.is_preview;
                    std::sync::Arc::make_mut(&mut self.coverage_filter_points).clear();
                    self.coverage_filter_revision = self.coverage_filter_revision.wrapping_add(1);
                    self.coverage_cache_complete = false;
                    self.has_received_first_chunk_for_version = true;
                    self.drag_preview_published(update.version);
                }
                if !update.is_finished {
                    self.coverage_node_progress = crate::jobs::coverage_progress_after(
                        self.coverage_node_progress,
                        (update.processed_units, update.total_units),
                    );
                    if !update.hexes.is_empty() {
                        std::sync::Arc::make_mut(&mut self.coverage_filter_points).extend(
                            update.hexes.iter().filter_map(|cell| {
                                if cell.polygon.is_empty() || cell.unavailable_offline {
                                    return None;
                                }
                                let (lat, lon) = cell.center();
                                Some((lat, lon, cell.snr_db as f32))
                            }),
                        );
                        self.coverage_filter_revision =
                            self.coverage_filter_revision.wrapping_add(1);
                        std::sync::Arc::make_mut(&mut self.coverage_cache)
                            .append(&mut update.hexes);
                    }
                } else {
                    self.is_calculating_coverage = false;
                    self.coverage_phases.finish();
                    self.coverage_cache_complete = true;
                    self.previous_coverage_cache = std::sync::Arc::new(Vec::new());
                    self.previous_coverage_mesh_cache.reset();
                    self.trigger_visual_processing(ctx);
                    if !update.is_preview
                        && let Some(timing) = update.timing
                    {
                        self.coverage_eta.observe(timing);
                    }
                    if update.solved_new_coverage {
                        self.node_sort_scores.invalidate();
                        // A selection change starts a new run, so this current
                        // run's selection is the one on screen.
                        self.network_document
                            .coverage_solved(self.coverage_workspace().selected_nodes);
                    }
                    if let Some(best_colors) = update.best_unit_node_colors.take() {
                        self.best_unit_node_colors.clear();
                        for (node_id, rgba) in best_colors {
                            self.best_unit_node_colors.insert(
                                node_id,
                                egui::Color32::from_rgba_unmultiplied(
                                    rgba.0, rgba.1, rgba.2, rgba.3,
                                ),
                            );
                        }
                    }
                    self.best_unit_adjacency =
                        update.best_unit_adjacency.take().unwrap_or_default();

                    if !update.is_preview {
                        self.coverage_reports.coverage_finished(
                            &update,
                            self.coverage_visual_style.map(|style| style.resolution_m),
                        );
                        self.coverage_free_space_centers = std::sync::Arc::new(
                            update.free_space_centers.take().unwrap_or_default(),
                        );
                        self.coverage_population = None;
                        self.start_coverage_population_calculation(ctx);

                        // Automatically fetch population tiles for countries covering the network/coverage
                        let pop_mgr = self.population_manager.clone();
                        let bounds = defer_population_prefetch_bounds(
                            self.coverage_cache.clone(),
                            self.mesh.node_list_source(),
                        );

                        rayon::spawn(move || {
                            let bounds_opt = bounds();
                            let countries = if let Some(ref b) = bounds_opt {
                                crate::engine::population::country_codes_for_bounds(b)
                            } else {
                                // No cells and no nodes to locate: default to the USA tile.
                                vec!["USA"]
                            };
                            for country in countries {
                                pop_mgr.fetch_tile_for_country(country);
                            }
                        });
                    }
                }
            }
            if counts_as_hex_work {
                hex_updates += 1;
            } else {
                progress_updates += 1;
            }
            if finished_current {
                break;
            }
        }

        if hex_updates >= COVERAGE_UPDATES_PER_FRAME
            || progress_updates >= COVERAGE_PROGRESS_UPDATES_PER_FRAME
            || self.coverage_hover.needs_publication_frame()
        {
            ctx.request_repaint();
        }

        if let Some(rx) = &self.coverage_visual_rx
            && let Ok(processed) = rx.try_recv()
        {
            self.processed_coverage_cache = Some(std::sync::Arc::new(processed));
            self.coverage_mesh_cache.invalidate();
            self.coverage_visual_rx = None;
        }

        if let Some(rx) = &self.site_finder_export_rx {
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok(msg) => self.site_finder_export_status = Some(msg),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected {
                self.site_finder_export_rx = None;
            }
        }

        while let Some(mut update) = self
            .amateur
            .render_view
            .take_site_update(&self.site_finder_rx)
        {
            let overlay_changed =
                update.is_finished || update.snapshot.is_some() || !update.results.is_empty();
            if overlay_changed {
                self.invalidate_site_rankings();
            }
            let is_overlay_scan = self.site_finder_scan_is_overlay;
            let mut failure = None;
            if let Some(phase) = update.phase.take() {
                match phase {
                    crate::app::SiteFinderPhase::LocatingCandidates => {
                        self.site_finder_status =
                            "Locating eligible candidates from cached water data…".into();
                    }
                    crate::app::SiteFinderPhase::WaitingForTerrain(estimate) => {
                        self.site_finder_progress = 0.0;
                        self.site_finder_status = format!(
                            "Waiting for terrain data. {}",
                            estimate.site_finder_message()
                        );
                    }
                    crate::app::SiteFinderPhase::Evaluating(started) => {
                        // Terrain acquisition is not scan throughput. Start
                        // timing only when cell evaluation can actually begin.
                        self.site_finder_start_time = Some(started);
                        self.site_finder_status =
                            "Terrain ready. Starting Site Finder evaluation…".to_string();
                    }
                    crate::app::SiteFinderPhase::Failed(error) => {
                        failure = Some(error);
                    }
                }
            }
            if failure.is_some()
                && is_overlay_scan
                && update.evaluated_cells == 0
                && update.snapshot.is_none()
                && update.results.is_empty()
            {
                self.site_finder_status = failure.unwrap_or_default();
                self.site_finder_start_time = None;
                self.site_finder_suppression_work.cancel();
                self.request_site_suppression(
                    self.site_finder_cluster_radius,
                    self.site_finder_jealousy,
                    ctx,
                );
                continue;
            }
            if !update.is_finished
                && let Some(assumptions) = update.assumptions.take()
            {
                self.site_finder_scan_assumptions = Some(Arc::new(assumptions));
            }
            if update.is_finished {
                if let Some(snapshot) = update.snapshot.take() {
                    if is_overlay_scan {
                        self.site_finder_overlay_results = snapshot;
                    } else {
                        self.site_finder_results = snapshot;
                    }
                } else if is_overlay_scan {
                    // Replace only this scan's streamed portion; earlier
                    // overlay levels and the base grid stay put.
                    std::sync::Arc::make_mut(&mut self.site_finder_overlay_results)
                        .truncate(self.site_finder_overlay_baseline);
                    std::sync::Arc::make_mut(&mut self.site_finder_overlay_results)
                        .append(&update.results);
                } else {
                    self.site_finder_results =
                        std::sync::Arc::new(std::mem::take(&mut update.results).into());
                }
                self.site_finder_completed_assumptions =
                    update.assumptions.take().map(Arc::new).or_else(|| {
                        failure
                            .is_none()
                            .then(|| self.site_finder_scan_assumptions.clone())
                            .flatten()
                    });
                if failure.is_some() && self.site_finder_completed_assumptions.is_none() {
                    self.site_finder_scan_assumptions = None;
                }
                self.site_finder_display_suppression = self
                    .site_finder_completed_assumptions
                    .as_ref()
                    .map(|snapshot| crate::site_export::SiteScoreDisplay {
                        radius: snapshot.cluster_radius,
                        jealousy: snapshot.cluster_jealousy,
                    });
            } else if let Some(snapshot) = update.snapshot.take() {
                if is_overlay_scan {
                    self.site_finder_overlay_results = snapshot;
                } else {
                    self.site_finder_results = snapshot;
                }
            } else if !update.results.is_empty() {
                if is_overlay_scan {
                    std::sync::Arc::make_mut(&mut self.site_finder_overlay_results)
                        .append(&update.results);
                } else {
                    std::sync::Arc::make_mut(&mut self.site_finder_results).append(&update.results);
                }
            }
            if overlay_changed {
                // Retain the last completed overlays while streamed results
                // are prepared for the next view in the background.
                self.site_finder_render_revision = self.site_finder_render_revision.wrapping_add(1);
            }
            if let Some(error) = failure {
                self.site_finder_status = error;
                self.site_finder_start_time = None;
                self.site_finder_suppression_work.cancel();
                self.request_site_suppression(
                    self.site_finder_cluster_radius,
                    self.site_finder_jealousy,
                    ctx,
                );
                continue;
            }
            if update.total_cells > 0 {
                self.site_finder_progress =
                    update.evaluated_cells as f32 / update.total_cells as f32;
                let elapsed = self
                    .site_finder_start_time
                    .map(|i| i.elapsed().as_secs_f64())
                    .unwrap_or(1.0)
                    .max(0.1);
                let rate = update.evaluated_cells as f64 / elapsed;
                // Calibrate the runtime-estimate label from real throughput,
                // once enough has elapsed to be meaningful. Kept per engine,
                // with the range it was measured at (cost scales with range).
                if update.evaluated_cells > 0 && elapsed >= 1.0 {
                    let perf = Some((rate, self.site_finder_scan_range_m.max(1.0)));
                    if self
                        .site_finder_scan_assumptions
                        .as_ref()
                        .is_some_and(|saved| saved.backend == "gpu")
                    {
                        self.site_finder_perf_gpu = perf;
                    } else if !self.site_finder_scan_uses_gpu {
                        self.site_finder_perf_cpu = perf;
                    }
                }
                let remaining_cells = update.total_cells.saturating_sub(update.evaluated_cells);
                let remaining_secs = remaining_cells as f64 / rate.max(0.01);
                let mins = (remaining_secs / 60.0) as u32;
                let secs = (remaining_secs % 60.0) as u32;
                self.site_finder_status = format!(
                    "Evaluated {} / {} cells (ETA {:02}:{:02})",
                    update.evaluated_cells, update.total_cells, mins, secs
                );
            }
            if update.is_finished {
                self.site_finder_progress = 1.0;
                self.site_finder_status = "Scan Complete".to_string();
                self.site_finder_start_time = None;
                // Replaced scan rows invalidate any earlier display update.
                self.site_finder_suppression_work.cancel();

                if self.site_finder_current_recursion
                    < self
                        .site_finder_completed_assumptions
                        .as_ref()
                        .map_or(0, |snapshot| snapshot.refinement_depth)
                {
                    self.site_finder_current_recursion += 1;

                    // Seed the next level from the scan that just finished,
                    // using post-suppression scores so the seeds are distinct
                    // local best sites rather than ten near-identical
                    // neighbors from the same plateau.
                    let sorted_results = std::mem::take(&mut update.refinement_seeds);

                    // Each parent becomes a nested seven-cell cluster (one
                    // center plus six immediate neighbors). Dedupe children
                    // where adjacent parent clusters overlap. The half-size
                    // child resolution derives from the finished scan, not
                    // from the Evaluation Resolution slider, which recursion
                    // must not modify.
                    let parent_res = self.site_finder_scan_resolution_m;
                    let child_res =
                        parent_res * crate::engine::site_finder::SUBDIVISION_RESOLUTION_RATIO;
                    let mut seen = std::collections::HashSet::new();
                    let mut next_points = Vec::new();
                    // Only the ten best seeds are refined, to bound the next level's size.
                    for res in sorted_results.iter().take(10) {
                        for (lat, lon) in
                            crate::engine::site_finder::subdivide_hex(res.lat, res.lon, parent_res)
                        {
                            if seen.insert(crate::engine::site_finder::latlon_to_hex_global(
                                lat, lon, child_res,
                            )) {
                                next_points.push((lat, lon));
                            }
                        }
                    }

                    let mode = self
                        .site_finder_completed_assumptions
                        .as_ref()
                        .and_then(|snapshot| snapshot.scan_mode().ok());
                    if let Some(mode) = mode {
                        self.start_site_finder(ctx, mode, Some(next_points), Some(child_res));
                    }
                }
                // Earlier tiers may have been displayed with other suppression
                // values. Refresh every retained tier after the final scan.
                if self.site_finder_start_time.is_none() {
                    self.request_site_suppression(
                        self.site_finder_cluster_radius,
                        self.site_finder_jealousy,
                        ctx,
                    );
                }
            }
        }

        if self.site_finder_progress < 1.0
            && self.site_finder_start_time.is_some()
            && !self
                .site_finder_status
                .starts_with("Locating eligible candidates")
            && !self
                .site_finder_status
                .starts_with("Waiting for terrain data")
        {
            let waiting_downloads = crate::engine::download_tracker::get_active_downloads()
                .into_iter()
                .filter(|download| {
                    download.trigger == crate::engine::download_tracker::DownloadTrigger::SiteFinder
                        && download.status
                            != crate::engine::download_tracker::DownloadStatus::Failed
                })
                .count();
            if waiting_downloads > 0 {
                self.site_finder_status = format!(
                    "Waiting for terrain data: {waiting_downloads} Site Finder tile download{} still in progress.",
                    if waiting_downloads == 1 {
                        " is"
                    } else {
                        "s are"
                    }
                );
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
        }
    }

    /// Moves a node-import error posted by the fetch worker into the error dialog. Uses
    /// `try_lock` so a busy worker never blocks the UI thread; it just retries next frame.
    pub(crate) fn handle_fetch_errors(&mut self) {
        let mut fetch_error_msg = None;
        if let Ok(mut lock) = self.fetch_error.try_lock()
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
        if self.prev_selected_nodes != self.selected_nodes
            || self.prev_selected_hams != selected_hams
        {
            record_selection_recency(
                &mut self.selected_node_recency,
                &self.selected_nodes,
                &self.prev_selected_nodes,
            );
            self.prev_selected_nodes = self.selected_nodes.clone();
            self.prev_selected_hams = selected_hams;
            self.packet_delivery.hide_probability_overlay();
            self.trigger_coverage_for_selection(ui.ctx(), false);
        }
        if self.coverage_workspace_ready {
            self.observe_coverage_edit(ui);
        }
        if self.coverage_edit_baseline.is_some()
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
                if !self.last_window_maximized {
                    self.last_window_maximized = true;
                    changed = true;
                }
            } else {
                if self.last_window_maximized
                    || (self.last_window_width - current_size.x).abs() > 1.0
                    || (self.last_window_height - current_size.y).abs() > 1.0
                {
                    self.last_window_maximized = false;
                    self.last_window_width = current_size.x;
                    self.last_window_height = current_size.y;
                    changed = true;
                }
            }

            if changed {
                self.window_config_dirty_time = Some(std::time::Instant::now());
            }
        }

        if let Some(dirty_time) = self.window_config_dirty_time
            && dirty_time.elapsed() > std::time::Duration::from_millis(500)
        {
            let cfg = WindowConfig {
                width: self.last_window_width,
                height: self.last_window_height,
                maximized: self.last_window_maximized,
            };
            self.queue_window_config_save(cfg);
            self.window_config_dirty_time = None;
        }
    }

    /// Starts the cluster-removal and blur pass over the finished coverage on a worker; the
    /// result arrives on `coverage_visual_rx`. Does nothing while coverage is still streaming in.
    pub(crate) fn trigger_visual_processing(&mut self, ctx: &egui::Context) {
        // Sharing a partial cache would make the next streamed append deep-copy
        // its cells on the UI thread. The finishing update applies the latest
        // visual controls once the snapshot is no longer being assembled.
        if !self.coverage_cache_complete {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.coverage_visual_rx = Some(rx);
        // A superseded pass (for example while a blur slider is dragged) has nobody left to
        // read its result, so stop it rather than let several run at once.
        self.coverage_visual_cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.coverage_visual_cancel = cancel.clone();
        self.processed_coverage_cache = None;
        self.coverage_mesh_cache.invalidate();

        let hexes = self.coverage_cache.clone();
        let wake = crate::app::repaint_wake(ctx);
        let min_cluster = self.coverage_min_cluster_size;
        let blur_radius = self.coverage_blur_radius;
        let style =
            self.coverage_visual_style
                .unwrap_or(super::coverage_visual::CoverageVisualStyle {
                    resolution_m: self.coverage_hex_resolution_m,
                    color_scale: None,
                });

        std::thread::spawn(move || {
            let Some(processed) = super::coverage_visual::process_coverage_hexes_cancellable(
                &hexes,
                super::coverage_visual::CoverageVisualSettings {
                    min_cluster_size: min_cluster,
                    blur_radius,
                    style,
                },
                &cancel,
            ) else {
                return;
            };
            if tx.send(processed).is_ok() {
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
mod bulk_command_tests {
    use super::*;
    use crate::app::ui::windows::BulkNodeEdit;

    fn node(id: u32) -> NodeProfile {
        NodeProfile {
            id,
            name: id.to_string(),
            lat: 47.6,
            lon: -122.3,
            ..NodeProfile::default()
        }
    }

    #[test]
    fn network_history_distinguishes_workspace_from_shared_edits() {
        let settings = super::super::NetworkSettings::capture(&MeshNetwork::new());
        let mut colors_changed = settings.clone();
        colors_changed.config.smooth_coverage_colors = !settings.config.smooth_coverage_colors;
        let colors = NetworkCommand::SettingsChanged {
            before: settings.clone(),
            after: colors_changed,
        };
        let mut frequency_changed = settings.clone();
        frequency_changed.frequency_mhz += 1.0;
        let frequency = NetworkCommand::SettingsChanged {
            before: settings,
            after: frequency_changed,
        };
        let ranges = NetworkCommand::NodeCoverageRangesReset(vec![(1, 500.0)]);

        assert_eq!(history_permission(&colors), HistoryPermission::Workspace);
        assert_eq!(history_permission(&ranges), HistoryPermission::Workspace);
        assert_eq!(history_permission(&frequency), HistoryPermission::Catalog);
        assert_eq!(
            history_permission(&NetworkCommand::Compound(vec![
                ranges,
                NetworkCommand::NodeAdded(node(1))
            ])),
            HistoryPermission::Nodes,
        );
        assert_eq!(
            history_permission(&NetworkCommand::Compound(vec![colors, frequency])),
            HistoryPermission::Catalog,
        );
    }

    fn link(source: u32, target: u32) -> DirectedLink {
        DirectedLink {
            source_id: source,
            target_id: target,
            path_loss_db: 100.0,
            snr_db: 12.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        }
    }

    fn populated_mesh() -> MeshNetwork {
        let mut mesh = MeshNetwork::new();
        for id in [1, 2, 3] {
            mesh.add_node(node(id));
        }
        mesh.add_link(link(1, 2));
        mesh.add_link(link(2, 1));
        mesh.add_link(link(2, 3));
        mesh
    }

    fn link_pairs(mesh: &MeshNetwork) -> Vec<(u32, u32)> {
        let mut pairs: Vec<_> = mesh.links().map(|l| (l.source_id, l.target_id)).collect();
        pairs.sort();
        pairs
    }

    #[test]
    fn a_bulk_removal_round_trips_nodes_and_their_links() {
        let mut mesh = populated_mesh();
        let parallel_link = mesh.links().next().unwrap().clone();
        mesh.add_link(parallel_link);
        let before_links = link_pairs(&mesh);
        let removed = capture_removed_nodes(&mesh, &[1, 2]);
        remove_nodes_again(&mut mesh, &removed);
        assert!(mesh.get_node(1).is_none() && mesh.get_node(2).is_none());
        assert!(link_pairs(&mesh).is_empty());

        // Undo restores every node and every link, including the a<->b pair
        // that lives entirely inside the batch.
        restore_removed_nodes(&mut mesh, &removed);
        assert_eq!(mesh.nodes().count(), 3);
        assert_eq!(link_pairs(&mesh), before_links);

        // Redo takes it back out again.
        remove_nodes_again(&mut mesh, &removed);
        assert_eq!(mesh.nodes().count(), 1);
        assert!(link_pairs(&mesh).is_empty());
    }

    /// An import both creates nodes and writes over ones already present. Undo
    /// has to tell those apart: the created ones go away, the overwritten ones
    /// go back to the profile the import displaced.
    #[test]
    fn an_import_round_trips_created_and_overwritten_nodes() {
        let mut mesh = MeshNetwork::new();
        let mut original = node(1);
        original.name = "kept".to_string();
        original.tx_power_dbm = Some(27.0);
        mesh.add_node(original.clone());

        let mut overwrite = node(1);
        overwrite.name = "imported".to_string();
        overwrite.tx_power_dbm = Some(33.0);
        let created = node(2);
        let entries = vec![
            (Some(original.clone()), overwrite.clone()),
            (None, created.clone()),
        ];

        apply_imported_nodes(&mut mesh, &entries, true);
        assert_eq!(mesh.get_node(1).unwrap(), &overwrite);
        assert_eq!(mesh.get_node(2).unwrap(), &created);

        apply_imported_nodes(&mut mesh, &entries, false);
        assert_eq!(
            mesh.get_node(1).unwrap(),
            &original,
            "the overwritten node kept the imported profile",
        );
        assert!(
            mesh.get_node(2).is_none(),
            "the node the import created outlived the undo",
        );

        apply_imported_nodes(&mut mesh, &entries, true);
        assert_eq!(mesh.get_node(1).unwrap(), &overwrite);
        assert_eq!(mesh.get_node(2).unwrap(), &created);
    }

    /// A node an import creates *and* then overwrites in the same batch must
    /// not survive the undo just because the later entry restored it.
    #[test]
    fn an_import_that_touches_one_node_twice_still_undoes_cleanly() {
        let mut mesh = MeshNetwork::new();
        let first = node(1);
        let mut second = node(1);
        second.name = "second pass".to_string();
        let entries = vec![(None, first), (Some(node(1)), second)];

        apply_imported_nodes(&mut mesh, &entries, true);
        assert_eq!(mesh.nodes().count(), 1);

        apply_imported_nodes(&mut mesh, &entries, false);
        assert!(
            mesh.get_node(1).is_none(),
            "a node the batch created was left behind by the undo",
        );
    }

    /// Frequency, colouring thresholds, and ambient noise are edited as one set of network
    /// properties, so one entry has to put every one of them back.
    #[test]
    fn network_settings_round_trip_together() {
        let mut mesh = MeshNetwork::new();
        let before = crate::app::NetworkSettings::capture(&mesh);

        mesh.frequency_mhz = 2_400.0;
        mesh.config.snr_color_good = 31.0;
        mesh.config.best_unit_threshold = -4.0;
        mesh.config.ambient_noise.adjacent_band_desense_db = 0.0;
        mesh.config
            .ambient_noise
            .shared_band_occupancy_db
            .insert("902-928 MHz ISM".to_string(), 6.0);
        let after = crate::app::NetworkSettings::capture(&mesh);
        assert_ne!(before, after);

        before.restore(&mut mesh);
        assert_eq!(crate::app::NetworkSettings::capture(&mesh), before);

        after.restore(&mut mesh);
        assert_eq!(mesh.frequency_mhz, 2_400.0);
        assert_eq!(mesh.config.snr_color_good, 31.0);
        assert_eq!(mesh.config.best_unit_threshold, -4.0);
        assert_eq!(mesh.config.ambient_noise.adjacent_band_desense_db, 0.0);
        assert_eq!(
            mesh.config.ambient_noise.shared_band_occupancy_db["902-928 MHz ISM"],
            6.0
        );
    }

    #[test]
    fn a_bulk_edit_round_trips_only_the_fields_it_touched() {
        let mut mesh = MeshNetwork::new();
        let mut first = node(1);
        first.tx_power_dbm = Some(30.0);
        first.enabled = true;
        let mut second = node(2);
        second.tx_power_dbm = None;
        second.enabled = false;
        mesh.add_node(first.clone());
        mesh.add_node(second.clone());

        let profiles: Vec<NodeProfile> = mesh.nodes().cloned().collect();
        let mut edit = BulkNodeEdit::new(&profiles, 30.0);
        // The nodes disagree on both of these, and only "enabled" is armed.
        assert!(edit.tx_power_dbm.mixed);
        assert!(edit.enabled.mixed);
        edit.enabled.apply = true;
        edit.enabled.value = false;

        let pairs: Vec<(NodeProfile, NodeProfile)> = profiles
            .iter()
            .filter_map(|before| {
                let mut after = before.clone();
                edit.apply_to(&mut after);
                (after != *before).then(|| (before.clone(), after))
            })
            .collect();
        // Only "a" actually changes; "b" was already disabled.
        assert_eq!(pairs.len(), 1);

        apply_edited_nodes(&mut mesh, &pairs, true);
        assert!(!mesh.get_node(1).unwrap().enabled);
        // The untouched override survives the edit in both directions.
        assert_eq!(mesh.get_node(1).unwrap().tx_power_dbm, Some(30.0));
        assert_eq!(mesh.get_node(2).unwrap().tx_power_dbm, None);

        apply_edited_nodes(&mut mesh, &pairs, false);
        assert_eq!(mesh.get_node(1).unwrap(), &first);
        assert_eq!(mesh.get_node(2).unwrap(), &second);

        apply_edited_nodes(&mut mesh, &pairs, true);
        assert!(!mesh.get_node(1).unwrap().enabled);
        assert_eq!(mesh.get_node(1).unwrap().tx_power_dbm, Some(30.0));
    }

    #[test]
    fn a_bulk_edit_can_clear_and_set_optional_overrides() {
        let mut mesh = MeshNetwork::new();
        let mut first = node(1);
        first.coverage_range_m = Some(12_000.0);
        first.antenna_gain_dbi = Some(9.0);
        let mut second = node(2);
        second.coverage_range_m = None;
        second.antenna_gain_dbi = Some(3.0);
        mesh.add_node(first.clone());
        mesh.add_node(second.clone());

        let profiles: Vec<NodeProfile> = {
            let mut v: Vec<NodeProfile> = mesh.nodes().cloned().collect();
            v.sort_by_key(|a| a.id);
            v
        };
        let mut edit = BulkNodeEdit::new(&profiles, 30.0);
        // Set every node's range to 5 km and drop the gain override entirely.
        edit.coverage_range_km.apply = true;
        edit.coverage_range_km.override_on = true;
        edit.coverage_range_km.value = 5.0;
        edit.antenna_gain_dbi.apply = true;
        edit.antenna_gain_dbi.override_on = false;

        let pairs: Vec<(NodeProfile, NodeProfile)> = profiles
            .iter()
            .map(|before| {
                let mut after = before.clone();
                edit.apply_to(&mut after);
                (before.clone(), after)
            })
            .collect();
        apply_edited_nodes(&mut mesh, &pairs, true);
        for id in [1, 2] {
            let node = mesh.get_node(id).unwrap();
            assert_eq!(node.coverage_range_m, Some(5_000.0));
            assert_eq!(node.antenna_gain_dbi, None);
        }

        apply_edited_nodes(&mut mesh, &pairs, false);
        assert_eq!(mesh.get_node(1).unwrap(), &first);
        assert_eq!(mesh.get_node(2).unwrap(), &second);
    }

    #[test]
    fn an_untouched_bulk_edit_writes_nothing() {
        let profiles = vec![node(1), node(2)];
        let edit = BulkNodeEdit::new(&profiles, 30.0);
        assert!(!edit.has_changes());

        let mut after = profiles[0].clone();
        edit.apply_to(&mut after);
        assert_eq!(after, profiles[0]);
    }

    #[test]
    fn a_uniform_selection_is_not_reported_as_mixed() {
        let mut first = node(1);
        let mut second = node(2);
        for node in [&mut first, &mut second] {
            node.tx_power_dbm = Some(27.0);
            node.enabled = false;
        }
        let edit = BulkNodeEdit::new(&[first, second], 30.0);
        assert!(!edit.tx_power_dbm.mixed);
        assert!(edit.tx_power_dbm.override_on);
        assert_eq!(edit.tx_power_dbm.value, 27.0);
        assert!(!edit.enabled.mixed);
        assert!(!edit.enabled.value);
    }

    #[test]
    fn a_bulk_edit_can_set_and_clear_range_circles() {
        let mut mesh = MeshNetwork::new();
        let first = node(1);
        let second = node(2);
        mesh.add_node(first.clone());
        mesh.add_node(second.clone());

        let profiles: Vec<NodeProfile> = vec![first.clone(), second.clone()];
        let mut edit = BulkNodeEdit::new(&profiles, 30.0);
        edit.range_circles.apply = true;
        edit.range_circles.value = Some(crate::graph::models::RangeCirclesConfig {
            spacing_m: 1000.0,
            max_distance_m: 5000.0,
            color: [255, 255, 255, 255],
            outline_color: [0, 0, 0, 200],
            distance_labels: crate::graph::models::RangeCircleDistanceLabels::Metric,
            line_width: 1.5,
            outline_width: 3.0,
            text_size: 11.0,
        });

        let pairs: Vec<(NodeProfile, NodeProfile)> = profiles
            .iter()
            .map(|before| {
                let mut after = before.clone();
                edit.apply_to(&mut after);
                (before.clone(), after)
            })
            .collect();
        apply_edited_nodes(&mut mesh, &pairs, true);

        for id in [1, 2] {
            let n = mesh.get_node(id).unwrap();
            assert!(n.range_circles.is_some());
            let cfg = n.range_circles.as_ref().unwrap();
            assert_eq!(cfg.spacing_m, 1000.0);
            assert_eq!(cfg.max_distance_m, 5000.0);
            assert_eq!(cfg.color, [255, 255, 255, 255]);
        }

        // Clear range circles via bulk edit
        let mut edit_clear = BulkNodeEdit::new(&[mesh.get_node(1).unwrap().clone()], 30.0);
        edit_clear.range_circles.apply = true;
        edit_clear.range_circles.value = None;
        let mut after_clear = mesh.get_node(1).unwrap().clone();
        edit_clear.apply_to(&mut after_clear);
        assert!(after_clear.range_circles.is_none());
    }

    #[test]
    fn bulk_edit_group_modes_add_remove_and_replace_cleanly() {
        use crate::app::ui::windows::BulkGroupMode;

        let mut first = node(1);
        first.groups = vec!["alpha".into(), "shared".into()];
        let mut second = node(2);
        second.groups = vec!["shared".into()];
        let profiles = vec![first.clone(), second.clone()];

        // Mixed group selection starts unarmed with empty selected list.
        let mut add_edit = BulkNodeEdit::new(&profiles, 30.0);
        assert!(add_edit.groups_mixed);
        assert!(!add_edit.has_changes());
        add_edit.groups_apply = true;
        add_edit.groups_mode = BulkGroupMode::AddToGroups;
        add_edit.groups_selected = vec!["beta".into()];

        let mut a1 = first.clone();
        let mut a2 = second.clone();
        add_edit.apply_to(&mut a1);
        add_edit.apply_to(&mut a2);
        assert_eq!(a1.groups, vec!["alpha", "beta", "shared"]);
        assert_eq!(a2.groups, vec!["beta", "shared"]);

        // Remove mode strips only specified groups.
        let mut remove_edit = BulkNodeEdit::new(&[a1.clone(), a2.clone()], 30.0);
        remove_edit.groups_apply = true;
        remove_edit.groups_mode = BulkGroupMode::RemoveFromGroups;
        remove_edit.groups_selected = vec!["shared".into()];
        remove_edit.apply_to(&mut a1);
        remove_edit.apply_to(&mut a2);
        assert_eq!(a1.groups, vec!["alpha", "beta"]);
        assert_eq!(a2.groups, vec!["beta"]);

        // Replace mode sets every node's groups to the exact target set.
        let mut replace_edit = BulkNodeEdit::new(&[a1.clone(), a2.clone()], 30.0);
        replace_edit.groups_apply = true;
        replace_edit.groups_mode = BulkGroupMode::ReplaceGroups;
        replace_edit.groups_selected = vec!["backbone".into()];
        replace_edit.apply_to(&mut a1);
        replace_edit.apply_to(&mut a2);
        assert_eq!(a1.groups, vec!["backbone"]);
        assert_eq!(a2.groups, vec!["backbone"]);
    }
}

#[cfg(test)]
mod coverage_population_tests {
    use super::*;

    #[test]
    fn population_prefetch_bounds_scan_waits_for_worker_and_preserves_cell_center_bounds() {
        let coverage = Arc::new(vec![HexCell {
            polygon: vec![(10.0, 20.0), (14.0, 24.0)],
            color_rgba: (0, 0, 0, 0),
            snr_db: 0.0,
            unavailable_offline: false,
            best_unit: None,
        }]);
        let mesh = MeshNetwork::new();
        let task = defer_population_prefetch_bounds(coverage.clone(), mesh.node_list_source());
        assert_eq!(
            Arc::strong_count(&coverage),
            2,
            "capture must retain the original cell array until the worker scans it"
        );
        let bounds = std::thread::spawn(task).join().unwrap().unwrap();
        assert_eq!(
            (bounds.west, bounds.east, bounds.south, bounds.north),
            (22.0, 22.0, 12.0, 12.0)
        );
        assert_eq!(Arc::strong_count(&coverage), 1);
    }

    #[test]
    fn population_prefetch_empty_cells_use_all_snapshot_nodes_even_hidden_or_disabled() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            lat: 30.0,
            lon: -120.0,
            enabled: false,
            ..Default::default()
        });
        mesh.add_node(NodeProfile {
            id: 2,
            lat: 40.0,
            lon: -100.0,
            hidden: true,
            ..Default::default()
        });
        let task = defer_population_prefetch_bounds(Arc::new(Vec::new()), mesh.node_list_source());
        mesh.remove_node(2);
        let bounds = std::thread::spawn(task).join().unwrap().unwrap();
        assert_eq!(
            (bounds.west, bounds.east, bounds.south, bounds.north),
            (-120.0, -100.0, 30.0, 40.0)
        );
        assert!(population_prefetch_bounds(&[], &MeshNetwork::new()).is_none());
    }
    use crate::engine::link_budget::{free_space_budget_db, free_space_snr_db};

    fn reference_node(tx_power_dbm: f64, rx_sensitivity_dbm: f64) -> ResolvedNodeProfile {
        crate::graph::models::NodeProfile {
            tx_power_dbm: Some(tx_power_dbm),
            rx_sensitivity_dbm: Some(rx_sensitivity_dbm),
            antenna_gain_dbi: Some(0.0),
            antenna_height_agl: Some(10.0),
            system_loss_db: Some(0.0),
            ..crate::graph::models::NodeProfile::default()
        }
        .resolve(None)
    }

    #[test]
    fn free_space_snr_matches_the_textbook_link_budget() {
        let src = reference_node(30.0, -100.0);
        let dst = reference_node(30.0, -100.0);
        let freq_mhz = 900.0;
        let dist_m = 5_000.0;

        let budget = free_space_budget_db(&src, &dst, freq_mhz);
        let got = free_space_snr_db(budget, dist_m, 0.0);

        // Spelled out the long way, the way the coverage calculation does it
        // when a path is too short to have a terrain profile.
        let fspl = 20.0 * (dist_m / 1000.0).log10() + 20.0 * freq_mhz.log10() + 32.44;
        let expected =
            src.eirp() - fspl + dst.antenna_gain_dbi - dst.system_loss_db - dst.rx_sensitivity_dbm;

        assert!(
            (got - expected).abs() < 1e-9,
            "free-space SNR {got} should equal the link budget {expected}"
        );
    }

    #[test]
    fn free_space_snr_falls_off_and_follows_the_antenna_pattern() {
        let node = reference_node(30.0, -100.0);
        let budget = free_space_budget_db(&node, &node, 900.0);

        // Doubling the distance costs exactly 6 dB under free-space loss.
        let near = free_space_snr_db(budget, 1_000.0, 0.0);
        let far = free_space_snr_db(budget, 2_000.0, 0.0);
        assert!((near - far - 6.020_599_913).abs() < 1e-6, "{near} vs {far}");

        // A pattern null subtracts straight off the margin.
        assert!(
            (free_space_snr_db(budget, 1_000.0, -12.0) - (near - 12.0)).abs() < 1e-9,
            "pattern offset must apply directly to the margin"
        );

        // Cells sitting on the node itself clamp instead of going infinite.
        assert!(free_space_snr_db(budget, 0.0, 0.0).is_finite());
        assert_eq!(
            free_space_snr_db(budget, 0.0, 0.0),
            free_space_snr_db(budget, 1.0, 0.0)
        );
    }

    #[test]
    fn band_share_needs_a_non_empty_free_space_footprint() {
        let pop = crate::app::CoveragePopulation {
            good: 66_000.0,
            fair: 12_000.0,
            marginal: 2_000.0,
            poor: 0.0,
            total: 80_000.0,
            free_space: 100_000.0,
            ..Default::default()
        };
        assert_eq!(pop.share_of_free_space(pop.good), Some(66.0));
        assert_eq!(pop.share_of_free_space(pop.marginal), Some(2.0));

        // No population data loaded yet: report nothing rather than dividing by
        // zero and rendering a NaN or a fake 0%.
        let empty = crate::app::CoveragePopulation::default();
        assert_eq!(empty.share_of_free_space(0.0), None);
    }

    #[test]
    fn partially_sampled_footprints_have_no_population_share() {
        let mut population = crate::app::CoveragePopulation {
            good: 50.0,
            free_space: 100.0,
            free_space_missing: 1,
            ..Default::default()
        };
        assert_eq!(population.share_of_free_space(population.good), None);
        population.free_space_missing = 0;
        population.band_missing[1] = 1;
        assert_eq!(population.share_of_free_space(population.good), None);
        population.band_missing[1] = 0;
        assert_eq!(population.share_of_free_space(population.good), Some(50.0));
    }
}

#[cfg(test)]
mod viewport_fit_tests {
    use super::*;

    #[test]
    fn active_mesh_bounds_filters_disabled_and_hidden_nodes() {
        let mut mesh = MeshNetwork::new();
        // Node 1: active
        mesh.add_node(NodeProfile {
            id: 1,
            name: "Active 1".to_string(),
            lat: 46.0,
            lon: -122.0,
            enabled: true,
            hidden: false,
            ..NodeProfile::default()
        });
        // Node 2: disabled
        mesh.add_node(NodeProfile {
            id: 2,
            name: "Disabled".to_string(),
            lat: 48.0,
            lon: -120.0,
            enabled: false,
            hidden: false,
            ..NodeProfile::default()
        });
        // Node 3: hidden
        mesh.add_node(NodeProfile {
            id: 3,
            name: "Hidden".to_string(),
            lat: 44.0,
            lon: -124.0,
            enabled: true,
            hidden: true,
            ..NodeProfile::default()
        });
        // Node 4: active
        mesh.add_node(NodeProfile {
            id: 4,
            name: "Active 2".to_string(),
            lat: 47.0,
            lon: -123.0,
            enabled: true,
            hidden: false,
            ..NodeProfile::default()
        });

        let bounds = RidgeCastApp::active_mesh_bounds(&mesh);
        assert_eq!(bounds, Some((-123.0, -122.0, 46.0, 47.0)));
    }

    #[test]
    fn active_mesh_bounds_falls_back_to_all_nodes_if_none_active() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            name: "Disabled 1".to_string(),
            lat: 45.0,
            lon: -123.0,
            enabled: false,
            hidden: false,
            ..NodeProfile::default()
        });
        mesh.add_node(NodeProfile {
            id: 2,
            name: "Hidden 1".to_string(),
            lat: 47.0,
            lon: -121.0,
            enabled: true,
            hidden: true,
            ..NodeProfile::default()
        });

        let bounds = RidgeCastApp::active_mesh_bounds(&mesh);
        assert_eq!(bounds, Some((-123.0, -121.0, 45.0, 47.0)));
    }

    #[test]
    fn active_mesh_bounds_returns_none_for_empty_network() {
        let mesh = MeshNetwork::new();
        assert_eq!(RidgeCastApp::active_mesh_bounds(&mesh), None);
    }

    #[test]
    fn calculate_fit_viewport_produces_valid_center_and_zoom() {
        let (center_lon, center_lat, zoom) = RidgeCastApp::calculate_fit_viewport(
            -123.446, -122.347, 45.779, 46.710, 1468.0, 1273.0,
        );

        assert!((center_lon - -122.8965).abs() < 1e-4);
        assert!((center_lat - 46.2445).abs() < 0.1);
        assert!((2.0..=15.0).contains(&zoom));
        assert!(zoom > 8.0 && zoom < 12.0);
    }

    #[test]
    fn format_ruler_distance_displays_metric_and_customary() {
        use crate::app::format_ruler_distance;

        // Sub-kilometer
        assert_eq!(
            format_ruler_distance(500.0, crate::app::units::UnitSystem::Metric),
            "500 m (1640 ft)"
        );
        // Over a kilometer, sub-mile
        assert_eq!(
            format_ruler_distance(1200.0, crate::app::units::UnitSystem::Metric),
            "1.20 km (3937 ft)"
        );
        // Multi-kilometer and multi-mile
        assert_eq!(
            format_ruler_distance(10_000.0, crate::app::units::UnitSystem::UsCustomary),
            "6.21 mi (10.00 km)"
        );
    }

    #[test]
    fn sample_ruler_profile_calculates_haversine_accurately() {
        let points = vec![(45.0, -122.0), (45.0, -121.0)];
        let tm = crate::engine::terrain::TerrainManager::with_config_prepared(
            None,
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        );
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let profile = sample_ruler_profile(&points, &tm, &cancel).unwrap();

        // 1 degree longitude at 45° latitude is roughly 78.7 km
        assert!((profile.total_distance_m - 78715.0).abs() < 200.0);
        assert!(!profile.samples.is_empty());
        assert_eq!(profile.samples.first().unwrap().0, 0.0);
        assert!((profile.samples.last().unwrap().0 - profile.total_distance_m).abs() < 1e-6);
        assert!(
            profile
                .samples
                .iter()
                .all(|(_, elevation)| elevation.is_none())
        );
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(sample_ruler_profile(&points, &tm, &cancel).is_none());
    }

    #[test]
    fn calculate_coverage_evaluation_range_bounds_empty() {
        assert_eq!(
            RidgeCastApp::calculate_coverage_evaluation_range_bounds(&[], 5000.0),
            None
        );
    }

    #[test]
    fn calculate_coverage_evaluation_range_bounds_single_and_multi_node() {
        let single = vec![(45.0, -122.0, None)];
        let bounds = RidgeCastApp::calculate_coverage_evaluation_range_bounds(&single, 11132.0);
        assert!(bounds.is_some());
        let (min_lon, max_lon, min_lat, max_lat) = bounds.unwrap();
        // 11132 m is roughly 0.1 degree latitude
        assert!((min_lat - 44.9).abs() < 0.01);
        assert!((max_lat - 45.1).abs() < 0.01);
        assert!(min_lon < -122.0);
        assert!(max_lon > -122.0);

        // Custom per-node range override expands bounds
        let with_override = vec![(45.0, -122.0, Some(22264.0))];
        let (o_min_lon, o_max_lon, o_min_lat, o_max_lat) =
            RidgeCastApp::calculate_coverage_evaluation_range_bounds(&with_override, 11132.0)
                .unwrap();
        assert!(o_min_lat < min_lat);
        assert!(o_max_lat > max_lat);
        assert!(o_min_lon < min_lon);
        assert!(o_max_lon > max_lon);

        // Multiple nodes produce combined enclosing union
        let multi = vec![(45.0, -122.0, None), (46.0, -121.0, None)];
        let (m_min_lon, m_max_lon, m_min_lat, m_max_lat) =
            RidgeCastApp::calculate_coverage_evaluation_range_bounds(&multi, 11132.0).unwrap();
        assert!(m_min_lat < 45.0);
        assert!(m_max_lat > 46.0);
        assert!(m_min_lon < -122.0);
        assert!(m_max_lon > -121.0);
    }

    #[test]
    fn calculate_visible_coverage_bounds_filters_by_fade_margin_and_alpha() {
        assert_eq!(
            RidgeCastApp::calculate_visible_coverage_bounds(
                &[],
                0.0,
                5.0,
                CoverageMergeMode::MaxFadeMargin
            ),
            None
        );

        let cell_good = HexCell {
            polygon: vec![(45.0, -122.0), (45.01, -122.0), (45.01, -121.99)],
            color_rgba: (0, 200, 0, 150),
            snr_db: 15.0,
            unavailable_offline: false,
            best_unit: None,
        };
        let cell_below_margin = HexCell {
            polygon: vec![(45.1, -121.8), (45.11, -121.8), (45.11, -121.79)],
            color_rgba: (200, 0, 0, 150),
            snr_db: -5.0,
            unavailable_offline: false,
            best_unit: None,
        };
        let cell_transparent = HexCell {
            polygon: vec![(45.2, -121.5), (45.21, -121.5), (45.21, -121.49)],
            color_rgba: (0, 0, 0, 0),
            snr_db: 25.0,
            unavailable_offline: false,
            best_unit: None,
        };

        // When marginal threshold is 0.0 dB, cell_below_margin (-5.0 dB) is excluded
        let cells = vec![cell_good.clone(), cell_below_margin, cell_transparent];
        let bounds = RidgeCastApp::calculate_visible_coverage_bounds(
            &cells,
            0.0,
            5.0,
            CoverageMergeMode::MaxFadeMargin,
        );
        assert!(bounds.is_some());
        let (min_lon, max_lon, min_lat, max_lat) = bounds.unwrap();
        // Bounds should strictly match cell_good only
        assert!((min_lat - 45.0).abs() < 1e-6);
        assert!((max_lat - 45.01).abs() < 1e-6);
        assert!((min_lon - -122.0).abs() < 1e-6);
        assert!((max_lon - -121.99).abs() < 1e-6);

        // In BestUnit mode, if snr is below best_unit_threshold, it is excluded
        let cell_moderate = HexCell {
            polygon: vec![(45.05, -121.95), (45.06, -121.95), (45.06, -121.94)],
            color_rgba: (0, 200, 0, 150),
            snr_db: 8.0,
            unavailable_offline: false,
            best_unit: None,
        };
        let bu_bounds = RidgeCastApp::calculate_visible_coverage_bounds(
            &[cell_moderate],
            0.0,
            10.0, // best_unit_threshold is 10.0, higher than 8.0
            CoverageMergeMode::BestUnit,
        );
        assert_eq!(bu_bounds, None);
    }
}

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
mod calc_frame_tests {
    use super::*;

    #[test]
    fn stopping_link_calculation_releases_its_download_scope() {
        use crate::engine::download_tracker::{current_task_active, with_task_cancellation};

        let cancel = LinkCalculationCancel::new();
        let solve = cancel.solve.clone();
        with_task_cancellation(cancel.downloads.clone(), || {
            assert!(current_task_active());
            drop(cancel);
            assert!(solve.load(Ordering::Acquire));
            assert!(!current_task_active());
        });
    }

    #[test]
    fn calculation_backlog_spans_frames_and_finishes_after_all_prior_messages() {
        let (tx, rx) = std::sync::mpsc::channel();
        for index in 0..20 {
            tx.send(CalcMessage::PartialResult(vec![DirectedLink {
                source_id: index,
                target_id: index + 1,
                path_loss_db: 100.0,
                snr_db: 20.0,
                rsl_dbm: -80.0,
                receiver_noise: None,
                provenance: Default::default(),
            }]))
            .unwrap();
        }
        tx.send(CalcMessage::Finished).unwrap();
        drop(tx);
        let first = calc_frame_messages(&rx);
        assert_eq!(
            first.messages.len(),
            8,
            "a frame must leave excess work queued"
        );
        assert!(first.budget_exhausted);
        assert!(
            !first.disconnected,
            "queued messages must precede disconnect handling"
        );
        assert!(
            !first
                .messages
                .iter()
                .any(|message| matches!(message, CalcMessage::Finished))
        );
        let mut delivered = first.messages;
        let mut saw_disconnect = false;
        while !saw_disconnect {
            let frame = calc_frame_messages(&rx);
            assert!(frame.messages.len() <= 8);
            delivered.extend(frame.messages);
            saw_disconnect = frame.disconnected;
        }
        assert_eq!(delivered.len(), 21);
        let mut applied_ids = Vec::new();
        for message in delivered {
            match message {
                CalcMessage::PartialResult(links) => {
                    applied_ids.extend(links.into_iter().map(|link| link.source_id));
                }
                CalcMessage::Finished => {
                    assert_eq!(
                        applied_ids,
                        (0..20).collect::<Vec<_>>(),
                        "Finished must follow application of every earlier link"
                    );
                }
                _ => panic!("unexpected message"),
            }
        }
    }

    #[test]
    fn empty_connected_calculation_channel_does_not_end_the_run() {
        let (_tx, rx) = std::sync::mpsc::channel();
        let frame = calc_frame_messages(&rx);
        assert!(frame.messages.is_empty());
        assert!(!frame.disconnected);
        assert!(!frame.budget_exhausted);
    }

    #[test]
    fn site_score_signatures_are_not_recompared_every_frame_but_setting_changes_are_immediate() {
        let mut caches = NodeSiteScoreCaches::default();
        let t0 = std::time::Instant::now();
        // Nothing has been compared yet, so the first scan is due.
        assert_eq!(caches.rescan_wait(false, 5, t0), None);
        caches.sync_settings(false, 5);
        caches.last_scan = Some(t0);
        let quarter = NodeSiteScoreCaches::RESCAN_INTERVAL / 4;
        assert_eq!(
            caches.rescan_wait(false, 5, t0 + quarter),
            Some(NodeSiteScoreCaches::RESCAN_INTERVAL - quarter)
        );
        assert_eq!(
            caches.rescan_wait(false, 5, t0 + NodeSiteScoreCaches::RESCAN_INTERVAL),
            None
        );
        // Changed scoring settings are never delayed, and the other bucket is independent.
        assert_eq!(caches.rescan_wait(false, 6, t0 + quarter), None);
        assert_eq!(caches.rescan_wait(true, 5, t0 + quarter), None);
    }

    #[test]
    fn dual_node_site_score_caches_retain_area_and_population_across_toggles() {
        let mut caches = NodeSiteScoreCaches::default();
        caches.sync_settings(false, 100);
        caches.sync_settings(true, 200);
        let generation = caches.generation;

        let area_score = crate::engine::site_finder::SiteScoreBreakdown {
            score: 12.5,
            ..Default::default()
        };
        let pop_score = crate::engine::site_finder::SiteScoreBreakdown {
            score: 999.0,
            ..Default::default()
        };

        caches.insert_if_current(generation, false, 1, 77, area_score);
        caches.insert_if_current(generation, true, 1, 77, pop_score);

        // Changing area settings invalidates only the area bucket and keeps population intact.
        caches.sync_settings(false, 101);
        assert!(caches.get(false, 1).is_none());
        assert_eq!(caches.get(true, 1).map(|s| s.score), Some(999.0));

        // Stale generation writes are ignored; current generation writes succeed.
        caches.insert_if_current(generation.wrapping_add(1), false, 1, 77, Default::default());
        assert!(caches.get(false, 1).is_none());
        caches.insert_if_current(
            caches.generation,
            false,
            1,
            77,
            crate::engine::site_finder::SiteScoreBreakdown {
                score: 15.0,
                ..Default::default()
            },
        );
        assert_eq!(caches.get(false, 1).map(|s| s.score), Some(15.0));
        assert_eq!(caches.get(true, 1).map(|s| s.score), Some(999.0));
    }
}
