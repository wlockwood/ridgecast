//! Readiness of the inputs a coverage node needs before it can calculate.

use crate::calc_phases::{CalcPhase, PhaseUpdate};
use crate::engine::download_tracker as downloads;
use crate::engine::itm_dsm::{Site, SurfaceContext, SurfaceContextBudget, SurfacePlan};
use crate::engine::landcover::LandCoverManager;
use crate::engine::propagation::PropagationSettings;
use crate::engine::terrain::{CoverageTerrainJob, TerrainManager};
use crate::graph::models::ResolvedNodeProfile;
use crate::jobs::{CoverageUpdate, Wake};
use crate::node_work::NodeWorkStage;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

mod data;
mod scheduler;

/// One bounded job binding shared by the exact TX/RX directions. Slots never
/// replace a published context, even if the process cache changes afterward.
#[derive(Default)]
pub struct SharedSurfaceContexts {
    binding: OnceLock<SurfaceBinding>,
}

/// The run identity (node IDs and exact coordinate bits, plus propagation settings) that the
/// slots were built for; `contexts[i]` belongs to `nodes[i]` and is written at most once.
struct SurfaceBinding {
    nodes: Vec<(crate::graph::models::NodeId, u64, u64)>,
    settings: PropagationSettings,
    contexts: Vec<OnceLock<Arc<SurfaceContext>>>,
    budget: Mutex<SurfaceContextBudget>,
    // Serialize candidate construction through publication, without holding
    // the short retained-context ledger lock during I/O or raster work.
    preparing: Mutex<()>,
    planning_residents: Mutex<crate::engine::itm_dsm::ResidentGraph>,
}

impl SharedSurfaceContexts {
    /// Binds the handle to this run on first use and returns it; if it was already bound to a
    /// different node set or settings, returns a fresh handle so stale contexts are never reused.
    pub(crate) fn for_run(
        self: &Arc<Self>,
        nodes: &[ResolvedNodeProfile],
        settings: &PropagationSettings,
    ) -> Arc<Self> {
        let identities: Vec<_> = nodes
            .iter()
            .map(|node| (node.id, node.lat.to_bits(), node.lon.to_bits()))
            .collect();
        let make_binding = || SurfaceBinding {
            nodes: identities.clone(),
            settings: settings.clone(),
            contexts: (0..nodes.len()).map(|_| OnceLock::new()).collect(),
            budget: Mutex::new(SurfaceContextBudget::new(
                crate::engine::itm_dsm::decoded_cache_limit(),
            )),
            preparing: Mutex::new(()),
            planning_residents: Mutex::new(Default::default()),
        };
        let binding = self.binding.get_or_init(make_binding);
        if binding.nodes == identities && binding.settings == *settings {
            self.clone()
        } else {
            // An accidentally reused handle cannot carry stale geometry or
            // settings into a new calculation of the same number of node IDs.
            Arc::new(Self {
                binding: OnceLock::from(make_binding()),
            })
        }
    }

    /// The published context for the node at `position`, if its preparation has finished.
    pub(crate) fn get(&self, position: usize) -> Option<Arc<SurfaceContext>> {
        self.binding.get()?.contexts.get(position)?.get().cloned()
    }

    fn publish(
        &self,
        position: usize,
        context: SurfaceContext,
        current: impl Fn() -> bool,
    ) -> Option<Arc<SurfaceContext>> {
        self.publish_if(position, context, |_| current())
    }

    /// Validate again after memory admission, which may omit overlays. A
    /// rejected cache snapshot must not occupy the slot or its retained budget.
    /// Returns the winning context (an earlier publication wins), or `None` if the settings
    /// differ or `current` rejects it.
    pub(crate) fn publish_if(
        &self,
        position: usize,
        mut context: SurfaceContext,
        current: impl Fn(&SurfaceContext) -> bool,
    ) -> Option<Arc<SurfaceContext>> {
        let binding = self.binding.get()?;
        if context.settings() != &binding.settings {
            return None;
        }
        let slot = binding.contexts.get(position)?;
        let mut budget = binding
            .budget
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !current(&context) {
            return None;
        }
        if let Some(context) = slot.get() {
            return current(context).then(|| context.clone());
        }
        let admission = context.admit(&mut budget);
        let result = if current(&context) {
            let context = Arc::new(context);
            // The ledger serializes admission and this slot's one publication.
            let _ = slot.set(context.clone());
            Some(context)
        } else {
            budget.rollback(&admission);
            None
        };
        drop(budget);
        drop(admission);
        result
    }
}

/// A node whose inputs are ready, with the frozen surface context its solve must use.
pub(crate) struct ReadyNode {
    pub position: usize,
    pub context: Arc<SurfaceContext>,
}

// Downloads cannot occupy the calculation pool, even on a one-core machine.
// Shared across generations so repeated selection changes cannot grow a new
// pool for every superseded run.
static DOWNLOAD_WORKERS: LazyLock<Option<rayon::ThreadPool>> = LazyLock::new(|| {
    rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .thread_name(|index| format!("coverage-download-{index}"))
        .build()
        .ok()
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerrainReadiness {
    Queued,
    CheckingCache,
    NeedsDownloads { done: usize, total: usize },
    Ready,
}

#[derive(Clone, Copy, PartialEq)]
enum SurfaceReadiness {
    Queued,
    Fetching(f32),
    Building,
    Ready,
}

/// Terrain covers both elevation and land-cover tiles. A solver can claim the
/// node only after both inputs are ready.
struct NodeInputs {
    terrain: TerrainReadiness,
    surface: SurfaceReadiness,
    claimed: bool,
    finished: bool,
    priority: usize,
}

impl NodeInputs {
    fn progress(&self, downloads_available: bool) -> (NodeWorkStage, f32) {
        if downloads_available {
            if let TerrainReadiness::NeedsDownloads { done, total } = self.terrain {
                return (NodeWorkStage::WaitingForData, done as f32 / total as f32);
            }
            if let SurfaceReadiness::Fetching(fraction) = self.surface {
                return (NodeWorkStage::FetchingLidar, fraction);
            }
        }
        match (self.terrain, self.surface) {
            (TerrainReadiness::CheckingCache | TerrainReadiness::NeedsDownloads { .. }, _) => {
                (NodeWorkStage::CheckingLocalData, 0.0)
            }
            (_, SurfaceReadiness::Building) => (NodeWorkStage::Surface, 0.0),
            _ => (NodeWorkStage::Queued, 0.0),
        }
    }
}

struct Readiness {
    nodes: Vec<NodeInputs>,
    pending_jobs: HashMap<DataJob, Vec<usize>>,
    completed_jobs: HashSet<DataJob>,
}

impl Readiness {
    fn new(cached: &[bool]) -> Self {
        Self {
            nodes: cached
                .iter()
                .enumerate()
                .map(|(position, &cached)| NodeInputs {
                    terrain: if cached {
                        TerrainReadiness::Ready
                    } else {
                        TerrainReadiness::Queued
                    },
                    surface: SurfaceReadiness::Queued,
                    claimed: false,
                    finished: false,
                    priority: position,
                })
                .collect(),
            pending_jobs: HashMap::new(),
            completed_jobs: HashSet::new(),
        }
    }

    /// Prefer the admitted cache order, allowing any ready node to overtake downloads.
    fn take_ready(&mut self) -> Option<usize> {
        let (position, node) = self
            .nodes
            .iter_mut()
            .enumerate()
            .filter(|(_, node)| {
                !node.claimed
                    && node.terrain == TerrainReadiness::Ready
                    && node.surface == SurfaceReadiness::Ready
            })
            .min_by_key(|(_, node)| node.priority)?;
        node.claimed = true;
        Some(position)
    }
}

/// Blocks until a node can be claimed. `None` means the run was cancelled or every node has
/// already been claimed. The 100 ms timeout re-checks cancellation, which has no notifier.
fn wait_for_ready(
    state: &Mutex<Readiness>,
    ready: &Condvar,
    current: impl Fn() -> bool,
) -> Option<usize> {
    let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
    loop {
        if !current() {
            return None;
        }
        if let Some(position) = state.take_ready() {
            return Some(position);
        }
        if state.nodes.iter().all(|node| node.claimed) {
            return None;
        }
        state = ready
            .wait_timeout(state, std::time::Duration::from_millis(100))
            .unwrap_or_else(|error| error.into_inner())
            .0;
    }
}

/// Everything background preparation needs for one coverage run. `cached[i]` says node `i`'s
/// coverage grid is already cached; such nodes still wait for a frozen surface context.
/// The run is live only while `cancel_flag` equals `version`.
pub(crate) struct PreparationInputs {
    pub nodes: Vec<ResolvedNodeProfile>,
    pub cached: Vec<bool>,
    pub range_m: f64,
    pub land_cover_needed: bool,
    pub land_cover_padding_m: f64,
    pub measured_surface: bool,
    pub propagation: PropagationSettings,
    pub terrain: Arc<TerrainManager>,
    pub land_cover: Arc<LandCoverManager>,
    pub shared_surfaces: Arc<SharedSurfaceContexts>,
    pub lidar_storage: Arc<Mutex<Option<String>>>,
    pub cancel_flag: Arc<AtomicU64>,
    pub version: u64,
}

/// State shared by the preparation workers and the solver threads that call `next_ready`.
/// `task_active` is 1 while the run is live; storing 0 aborts it (also used for failures).
struct Shared {
    inputs: PreparationInputs,
    readiness: Mutex<Readiness>,
    ready: Condvar,
    task_active: Arc<AtomicU64>,
    planning_cancel: Arc<AtomicBool>,
    download_generation: u64,
    measured_allowed: AtomicBool,
    context_scheduled: Vec<AtomicBool>,
    tx: SyncSender<CoverageUpdate>,
    wake: Wake,
}

impl Shared {
    fn new(mut inputs: PreparationInputs, tx: SyncSender<CoverageUpdate>, wake: Wake) -> Arc<Self> {
        inputs.shared_surfaces = inputs
            .shared_surfaces
            .for_run(&inputs.nodes, &inputs.propagation);
        let mut readiness = Readiness::new(&inputs.cached);
        let context_scheduled = readiness
            .nodes
            .iter_mut()
            .enumerate()
            .map(|(position, node)| {
                let prepared = inputs.shared_surfaces.get(position).is_some();
                if prepared {
                    node.surface = SurfaceReadiness::Ready;
                }
                AtomicBool::new(prepared)
            })
            .collect();
        Arc::new(Self {
            inputs,
            readiness: Mutex::new(readiness),
            ready: Condvar::new(),
            task_active: Arc::new(AtomicU64::new(1)),
            planning_cancel: Arc::new(AtomicBool::new(false)),
            download_generation: downloads::current_download_generation(),
            measured_allowed: AtomicBool::new(true),
            context_scheduled,
            tx,
            wake,
        })
    }

    /// A plan that uses only already-cached surface data for one node (no acquisition).
    fn cached_plan(&self, position: usize) -> SurfacePlan {
        SurfacePlan::cached(
            &[Site::new(&self.inputs.nodes[position])],
            &[],
            &self.inputs.land_cover,
            &self.inputs.propagation,
            &self.planning_cancel,
        )
        .with_download_generation(self.download_generation)
    }

    /// Builds and publishes the node's surface context on a download-pool thread. On failure
    /// or cancellation it aborts the whole run (`task_active = 0`) rather than release a node
    /// with no context. Constructions that read rasters are serialized by `preparing`;
    /// plans that use only resident surfaces skip that lock so they never queue behind them.
    fn prepare_context(&self, position: usize, plan: &SurfacePlan, allow_acquisition: bool) {
        if !self.current() {
            return;
        }
        let Some(binding) = self.inputs.shared_surfaces.binding.get() else {
            return;
        };
        if self.inputs.shared_surfaces.get(position).is_some() {
            self.set_surface_readiness(position, SurfaceReadiness::Ready);
            return;
        }
        let allow_acquisition = allow_acquisition
            && self.measured_allowed.load(Ordering::Relaxed)
            && downloads::is_cancel_generation_current(self.download_generation);
        let _preparing = if plan.uses_only_resident_surfaces(allow_acquisition) {
            None
        } else {
            Some(loop {
                if !self.current() {
                    return;
                }
                match binding.preparing.try_lock() {
                    Ok(guard) => break guard,
                    Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        std::thread::sleep(std::time::Duration::from_millis(10))
                    }
                }
            })
        };
        if self.inputs.shared_surfaces.get(position).is_some() {
            self.set_surface_readiness(position, SurfaceReadiness::Ready);
            return;
        }
        if self.inputs.measured_surface {
            self.set_surface_readiness(position, SurfaceReadiness::Building);
        }
        let mut residents = binding
            .planning_residents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for context in binding.contexts.iter().filter_map(OnceLock::get) {
            context.add_residents(&mut residents);
        }
        let prepared =
            plan.prepare_with_residents(&self.planning_cancel, allow_acquisition, &residents);
        // Cancel All permits already cached input, but never a fresh generation.
        let prepared = if allow_acquisition
            && !downloads::is_cancel_generation_current(self.download_generation)
        {
            plan.prepare_with_residents(&self.planning_cancel, false, &residents)
        } else {
            prepared
        };
        if !self.current() {
            return;
        }
        if let Some(context) = prepared
            && self
                .inputs
                .shared_surfaces
                .publish(position, context, || self.current())
                .is_some()
        {
            // Publication precedes readiness. No CPU path can discover or
            // acquire surfaces, and every retry uses this exact same Arc.
            self.set_surface_readiness(position, SurfaceReadiness::Ready);
        } else {
            self.task_active.store(0, Ordering::Release);
            self.ready.notify_all();
        }
    }

    /// Queues `prepare_context` for the node once; later calls are no-ops. `plan` is the
    /// run-wide plan (partitioned per node here) or `None` to plan from cache only.
    fn schedule_context(
        self: &Arc<Self>,
        position: usize,
        plan: Option<&SurfacePlan>,
        allow_acquisition: bool,
        pool: &'static rayon::ThreadPool,
    ) {
        if !self.current() || self.context_scheduled[position].swap(true, Ordering::AcqRel) {
            return;
        }
        // Raw inputs have finished arriving. A cached or fallback context can
        // now queue for local preparation.
        self.set_surface_readiness(position, SurfaceReadiness::Queued);
        if let (Some(plan), Some(binding)) = (plan, self.inputs.shared_surfaces.binding.get()) {
            binding
                .planning_residents
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(&plan.resident_graph());
        }
        // Progress callbacks may revisit a ready node many times. Partition
        // only after claiming its slot, without cloning the whole run's plan.
        let plan =
            plan.map(|plan| Arc::new(plan.for_node(&Site::new(&self.inputs.nodes[position]))));
        // The two `extend` calls are not duplicates: `ResidentGraph::plan` keys on the plan
        // object's address, and the run-wide plan and this node's partition are separate live
        // allocations, so each must be charged to the planning ledger.
        if let (Some(plan), Some(binding)) = (&plan, self.inputs.shared_surfaces.binding.get()) {
            binding
                .planning_residents
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(&plan.resident_graph());
        }
        let shared = self.clone();
        pool.spawn_fifo(move || {
            if !shared.current() {
                return;
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                shared.downloading(|| {
                    let _trigger = downloads::set_download_trigger(
                        downloads::DownloadTrigger::LidarProximityBlob,
                    );
                    let _context = downloads::set_download_context(
                        downloads::DownloadContext::proximity_blob(&shared.inputs.nodes[position]),
                    );
                    let plan = plan.unwrap_or_else(|| Arc::new(shared.cached_plan(position)));
                    shared.prepare_context(position, &plan, allow_acquisition);
                });
            }));
            if result.is_err() {
                // A failed context must never release a node with no frozen
                // inputs, nor leave the calculation waiting indefinitely.
                shared.task_active.store(0, Ordering::Release);
                shared.planning_cancel.store(true, Ordering::Release);
                shared.ready.notify_all();
            }
        });
    }
    /// Whether this run is still live. As a side effect, a dead run raises `planning_cancel`
    /// so any in-flight planning stops.
    fn current(&self) -> bool {
        let is_current = self.task_active.load(Ordering::Relaxed) == 1
            && self.inputs.cancel_flag.load(Ordering::Relaxed) == self.inputs.version;
        if !is_current {
            self.planning_cancel.store(true, Ordering::Release);
        }
        is_current
    }

    /// Runs `operation` with this run's propagation settings, cancellation, and download
    /// generation installed for the current thread, so downloads it triggers are attributed
    /// to and cancelled with the run.
    fn downloading<R>(&self, operation: impl FnOnce() -> R) -> R {
        let _settings =
            crate::engine::propagation::enter_settings_snapshot(self.inputs.propagation.clone());
        downloads::with_task_cancellation(self.task_active.clone(), || {
            downloads::with_download_generation(self.download_generation, || {
                downloads::with_download_trigger(
                    downloads::DownloadTrigger::PropagationCalculation,
                    operation,
                )
            })
        })
    }

    /// Posts a progress-only `CoverageUpdate` to the UI and wakes it. Dropped for dead runs;
    /// a closed receiver ends the run.
    fn send(
        &self,
        node_progress: Option<(crate::graph::models::NodeId, NodeWorkStage, f32)>,
        phases: Vec<PhaseUpdate>,
    ) {
        if !self.current() {
            return;
        }
        if self
            .tx
            .send(CoverageUpdate {
                hexes: Vec::new(),
                grid_resolution_m: None,
                is_finished: false,
                solved_new_coverage: false,
                is_preview: false,
                version: self.inputs.version,
                processed_units: 0,
                total_units: self.inputs.nodes.len(),
                node_progress,
                finished_node: None,
                phases,
                duration_ms: None,
                outcome: None,
                timing: None,
                best_unit_node_colors: None,
                best_unit_adjacency: None,
                free_space_centers: None,
            })
            .is_err()
        {
            self.task_active.store(0, Ordering::Relaxed);
        }
        self.wake.notify();
    }

    // Called while readiness is locked. A claimed node can never receive a
    // delayed download badge after its calculation has started.
    fn report_node(&self, position: usize, node: &NodeInputs) {
        if node.claimed || self.inputs.cached[position] {
            return;
        }
        let (stage, fraction) = node.progress(self.downloads_available());
        self.send(
            Some((self.inputs.nodes[position].id, stage, fraction)),
            Vec::new(),
        );
    }

    fn downloads_available(&self) -> bool {
        downloads::control_state() != downloads::DownloadControlState::Offline
            && downloads::is_cancel_generation_current(self.download_generation)
    }

    fn set_surface_readiness(&self, position: usize, surface: SurfaceReadiness) {
        let mut state = self.readiness.lock().unwrap_or_else(|e| e.into_inner());
        let node = &mut state.nodes[position];
        if node.surface == SurfaceReadiness::Ready || node.surface == surface {
            return;
        }
        let downloads_available = self.downloads_available();
        let previous = node.progress(downloads_available);
        node.surface = surface;
        if node.progress(downloads_available) != previous {
            self.report_node(position, node);
        }
        self.ready.notify_all();
    }

    fn set_terrain_readiness(&self, position: usize, terrain: TerrainReadiness) {
        let mut state = self.readiness.lock().unwrap_or_else(|e| e.into_inner());
        let node = &mut state.nodes[position];
        node.terrain = terrain;
        self.report_node(position, node);
        self.ready.notify_all();
    }

    /// Release the terrain gate after a preparation worker panics.
    fn finish_terrain(&self) {
        for position in 0..self.inputs.nodes.len() {
            self.set_terrain_readiness(position, TerrainReadiness::Ready);
        }
    }

    /// Worker entry: plans measured-surface (LiDAR) acquisition for uncached nodes, prefetches
    /// missing tiles, and schedules each node's context as its tiles arrive. Every node is
    /// scheduled at the end regardless, falling back to cached data if acquisition failed.
    fn prepare_lidar(self: &Arc<Self>, pool: &'static rayon::ThreadPool) {
        let positions: Vec<_> = (0..self.inputs.nodes.len())
            .filter(|&position| {
                !self.inputs.cached[position] && self.inputs.shared_surfaces.get(position).is_none()
            })
            .collect();
        if !self.inputs.measured_surface || positions.is_empty() {
            self.send(
                None,
                vec![
                    PhaseUpdate::skipped(CalcPhase::PlanningSurfaces),
                    PhaseUpdate::skipped(CalcPhase::FetchingLidar),
                ],
            );
            return;
        }
        let sites: Vec<_> = positions
            .iter()
            .map(|&position| Site::new(&self.inputs.nodes[position]))
            .collect();
        self.send(
            None,
            vec![PhaseUpdate::started(CalcPhase::PlanningSurfaces)],
        );
        // Geometry and settings are captured once; each node receives a subset
        // of this very plan, rather than rediscovering its footprint on the CPU.
        let (surface_plan, plan) = {
            let _trigger =
                downloads::set_download_trigger(downloads::DownloadTrigger::LidarProximityBlob);
            let _context = (positions.len() == 1).then(|| {
                downloads::set_download_context(downloads::DownloadContext::proximity_blob(
                    &self.inputs.nodes[positions[0]],
                ))
            });
            let surface_plan = SurfacePlan::new(
                &sites,
                &[],
                &self.inputs.land_cover,
                &self.inputs.propagation,
                &self.planning_cancel,
            )
            .with_download_generation(self.download_generation)
            .resolve(&self.planning_cancel, true);
            let plan = surface_plan.plan(&self.planning_cancel);
            (surface_plan, plan)
        };
        self.send(
            None,
            vec![PhaseUpdate::finished(CalcPhase::PlanningSurfaces)],
        );
        if !self.current() {
            return;
        }
        let schedule_ready = |fractions: &HashMap<crate::graph::models::NodeId, f32>| {
            for &position in &positions {
                let site = Site::new(&self.inputs.nodes[position]);
                let fraction = fractions.get(&site.id).copied().unwrap_or(1.0);
                if fraction >= 1.0 {
                    self.schedule_context(position, Some(&surface_plan), true, pool);
                } else if !self.context_scheduled[position].load(Ordering::Acquire) {
                    self.set_surface_readiness(position, SurfaceReadiness::Fetching(fraction));
                }
            }
        };
        if let Some(plan) = plan {
            if self.current() {
                let notice = if plan.tiles.estimated_point_cloud_bytes > 0
                    || plan.tiles.estimated_surface_bytes > 0
                    || plan.tiles.total_tiles() > 0
                {
                    Some(crate::engine::lidar::plan::describe_lidar_storage(
                        &plan.tiles,
                    ))
                } else if plan.tiles.uncovered_requests > 0 {
                    Some(format!(
                        "No LiDAR surface available for {} area(s); using land-cover clutter.",
                        plan.tiles.uncovered_requests
                    ))
                } else {
                    None
                };
                *self
                    .inputs
                    .lidar_storage
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = notice;
                self.wake.notify();
            }
            schedule_ready(&plan.node_fractions(&Default::default()));
            if plan.tiles.missing_tiles() > 0 {
                let _trigger =
                    downloads::set_download_trigger(downloads::DownloadTrigger::LidarProximityBlob);
                let _context = (positions.len() == 1).then(|| {
                    downloads::set_download_context(downloads::DownloadContext::proximity_blob(
                        &self.inputs.nodes[positions[0]],
                    ))
                });
                let result = crate::engine::lidar::plan::prefetch_for_download_generation(
                    &plan.tiles,
                    &self.planning_cancel,
                    self.download_generation,
                    |progress| {
                        if !self.current() {
                            self.planning_cancel.store(true, Ordering::Release);
                            return;
                        }
                        self.send(
                            None,
                            vec![PhaseUpdate::counted(
                                CalcPhase::FetchingLidar,
                                progress.done,
                                progress.total,
                            )],
                        );
                        schedule_ready(&plan.node_fractions(&progress.arrived));
                    },
                );
                if result
                    .as_ref()
                    .is_err_and(|error| crate::engine::lidar::net::is_refusal(error.code))
                {
                    self.measured_allowed.store(false, Ordering::Release);
                }
                self.send(None, vec![PhaseUpdate::finished(CalcPhase::FetchingLidar)]);
            } else {
                self.send(None, vec![PhaseUpdate::skipped(CalcPhase::FetchingLidar)]);
            }
        } else {
            self.send(None, vec![PhaseUpdate::skipped(CalcPhase::FetchingLidar)]);
        }
        // Missing/refused inputs release their nodes through an honest frozen
        // cached/fallback context, never by marking unprepared data ready.
        for position in positions {
            self.schedule_context(position, Some(&surface_plan), true, pool);
        }
    }
}

/// One fetchable tile. Land cover is keyed `(lon, lat)` of its 1-degree tile's SW corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum DataJob {
    Terrain(CoverageTerrainJob),
    LandCover((i32, i32)),
}

/// Handle for a run's background input preparation. Dropping it cancels outstanding work.
pub(crate) struct CoveragePreparation(Arc<Shared>);

impl CoveragePreparation {
    /// Spawns terrain and LiDAR preparation on the shared download pool and returns at once.
    /// If the pool could not be built the run is marked dead and `next_ready` yields `None`.
    pub(crate) fn start(
        inputs: PreparationInputs,
        tx: SyncSender<CoverageUpdate>,
        wake: Wake,
    ) -> Self {
        let shared = Shared::new(inputs, tx, wake);
        if let Some(pool) = DOWNLOAD_WORKERS.as_ref() {
            // Warm cache hits and categorical-only nodes never wait behind
            // uncached planning or an unrelated acquisition.
            for position in 0..shared.inputs.nodes.len() {
                if shared.inputs.cached[position] || !shared.inputs.measured_surface {
                    shared.schedule_context(position, None, false, pool);
                }
            }
            let data = shared.clone();
            pool.spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    data.downloading(|| data.prepare_data(pool))
                }));
                if result.is_err() {
                    data.finish_terrain();
                }
            });
            let lidar = shared.clone();
            pool.spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    lidar.downloading(|| lidar.prepare_lidar(pool))
                }));
                if result.is_err() {
                    lidar.measured_allowed.store(false, Ordering::Release);
                    for position in 0..lidar.inputs.nodes.len() {
                        lidar.schedule_context(position, None, false, pool);
                    }
                }
            });
        } else {
            eprintln!("Coverage preparation workers could not start");
            shared.task_active.store(0, Ordering::Release);
            shared.planning_cancel.store(true, Ordering::Release);
        }
        Self(shared)
    }

    /// Blocks the calling solver thread until a node is ready; `None` when none remain or the
    /// run was cancelled. Do not call from the UI thread.
    pub(crate) fn next_ready(&self) -> Option<ReadyNode> {
        let position = wait_for_ready(&self.0.readiness, &self.0.ready, || self.0.current())?;
        let context = self.0.inputs.shared_surfaces.get(position)?;
        self.0.current().then_some(ReadyNode { position, context })
    }

    /// Release a working-set reservation only after sampling and solving finish.
    pub(crate) fn finished(&self, position: usize) {
        let mut state = self.0.readiness.lock().unwrap_or_else(|e| e.into_inner());
        state.nodes[position].finished = true;
        self.0.ready.notify_all();
    }

    pub(crate) fn download_generation(&self) -> u64 {
        self.0.download_generation
    }
}

impl Drop for CoveragePreparation {
    fn drop(&mut self) {
        self.0.task_active.store(0, Ordering::Relaxed);
        self.0.planning_cancel.store(true, Ordering::Relaxed);
        self.0.ready.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn handoff_fixture() -> (
        tempfile::TempDir,
        Arc<Shared>,
        std::sync::mpsc::Receiver<CoverageUpdate>,
    ) {
        let root = tempfile::tempdir().unwrap();
        let nodes = [1, 2]
            .into_iter()
            .map(|id| {
                crate::graph::models::NodeProfile {
                    id,
                    lat: 43.25,
                    lon: -78.75 + id as f64 * 0.001,
                    ..Default::default()
                }
                .resolve(None)
            })
            .collect();
        let mut propagation = PropagationSettings::default();
        propagation.itm_dsm.land_cover_blobs = false;
        propagation.itm.confidence_percent = 91.0;
        let (tx, rx) = std::sync::mpsc::sync_channel(16);
        let shared = Shared::new(
            PreparationInputs {
                nodes,
                cached: vec![true, true],
                range_m: 100.0,
                land_cover_needed: false,
                land_cover_padding_m: 0.0,
                measured_surface: false,
                propagation,
                terrain: Arc::new(TerrainManager::with_config_prepared(
                    Some(root.path().join("terrain")),
                    crate::engine::terrain::TerrainManagerConfig {
                        enable_3dep: false,
                        enable_3dep_s3_mirror: false,
                        enable_glo30: false,
                        enable_legacy_skadi_fallback: false,
                        ..Default::default()
                    },
                )),
                land_cover: Arc::new(LandCoverManager::new(Some(root.path().join("landcover")))),
                shared_surfaces: Default::default(),
                lidar_storage: Default::default(),
                cancel_flag: Arc::new(AtomicU64::new(7)),
                version: 7,
            },
            tx,
            Wake::noop(),
        );
        (root, shared, rx)
    }

    #[test]
    fn raster_memory_resident_context_overtakes_active_raster_construction() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_root, shared, _updates) = handoff_fixture();
        let plan = shared
            .cached_plan(1)
            .resolve(&shared.planning_cancel, false);
        let binding = shared.inputs.shared_surfaces.binding.get().unwrap();
        let constructing = binding.preparing.lock().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker_shared = shared.clone();
        let worker = std::thread::spawn(move || {
            worker_shared.downloading(|| worker_shared.prepare_context(1, &plan, false));
            done_tx.send(()).unwrap();
        });
        let before_release = done_rx.recv_timeout(std::time::Duration::from_secs(2));
        drop(constructing);
        worker.join().unwrap();
        assert!(
            before_release.is_ok(),
            "resident context waited behind raster construction"
        );
        assert!(shared.inputs.shared_surfaces.get(1).is_some());
    }

    #[test]
    fn ready_handoff_keeps_its_context_and_cancellation_rejects_a_late_worker() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_root, shared, _updates) = handoff_fixture();
        let queue = Arc::new(CoveragePreparation(shared.clone()));
        assert!(
            shared.readiness.lock().unwrap().take_ready().is_none(),
            "a cached grid cannot release a node before its context is frozen"
        );
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let waiting = shared.clone();
        let worker = std::thread::spawn(move || {
            let plan = waiting.cached_plan(0);
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            waiting.downloading(|| waiting.prepare_context(0, &plan, false));
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        shared.downloading(|| shared.prepare_context(1, &shared.cached_plan(1), false));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let consumer_queue = queue.clone();
        let consumer = std::thread::spawn(move || {
            ready_tx.send(consumer_queue.next_ready()).unwrap();
        });
        let ready = ready_rx.recv_timeout(std::time::Duration::from_secs(5));
        shared.inputs.cancel_flag.store(8, Ordering::Release);
        // Release and join before assertions, so failure cannot orphan a worker.
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        consumer.join().unwrap();
        let ready = ready
            .expect("ready handoff stalled")
            .expect("second node overtakes the blocked first node");
        assert_eq!(ready.position, 1);
        assert_eq!(ready.context.settings(), &shared.inputs.propagation);
        assert!(Arc::ptr_eq(
            &ready.context,
            &shared.inputs.shared_surfaces.get(1).unwrap()
        ));
        assert!(
            shared.inputs.shared_surfaces.get(0).is_none(),
            "superseded worker published late"
        );
        assert!(queue.next_ready().is_none());
    }

    #[test]
    fn rejected_cache_context_does_not_prevent_a_later_preparation() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_root, shared, _updates) = handoff_fixture();
        let plan = shared.cached_plan(0);
        let context = plan.prepare(&shared.planning_cancel, false).unwrap();
        let checks = std::cell::Cell::new(0);
        let rejected = shared.inputs.shared_surfaces.publish_if(0, context, |_| {
            checks.set(checks.get() + 1);
            // Simulate a cached context whose identity fails after admission.
            checks.get() == 1
        });
        assert!(rejected.is_none());
        assert!(shared.inputs.shared_surfaces.get(0).is_none());
        shared.downloading(|| shared.prepare_context(0, &plan, false));
        assert!(shared.inputs.shared_surfaces.get(0).is_some());
    }

    #[test]
    fn directional_context_binding_reuses_exact_arcs_but_rejects_moved_nodes_and_new_settings() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_root, shared, _updates) = handoff_fixture();
        shared.prepare_context(0, &shared.cached_plan(0), false);
        let original = shared.inputs.shared_surfaces.get(0).unwrap();
        let reverse = shared
            .inputs
            .shared_surfaces
            .for_run(&shared.inputs.nodes, &shared.inputs.propagation);
        assert!(Arc::ptr_eq(&original, &reverse.get(0).unwrap()));
        let mut moved = shared.inputs.nodes.clone();
        moved[0].lat += 0.01;
        assert!(
            reverse
                .for_run(&moved, &shared.inputs.propagation)
                .get(0)
                .is_none()
        );
        let mut changed = shared.inputs.propagation.clone();
        changed.itm.confidence_percent = 50.0;
        assert!(
            reverse
                .for_run(&shared.inputs.nodes, &changed)
                .get(0)
                .is_none()
        );
        assert_eq!(original.settings(), &shared.inputs.propagation);
    }

    #[test]
    fn cancel_all_releases_cached_context_without_adopting_a_fresh_generation() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_root, shared, _updates) = handoff_fixture();
        let plan = shared.cached_plan(0);
        downloads::cancel_all();
        shared.downloading(|| shared.prepare_context(0, &plan, true));
        let ready = CoveragePreparation(shared.clone()).next_ready().unwrap();
        let node = &shared.inputs.nodes[0];
        let status = ready
            .context
            .status((node.lat, node.lon), (node.lat, node.lon), 1);
        assert!(status.downloads_canceled);
        assert!(ready.context.overlays().is_empty());
        assert_eq!(ready.context.settings(), &shared.inputs.propagation);
    }

    #[test]
    fn node_waiting_for_cache_admission_is_reported_as_queued() {
        let (_root, mut shared, updates) = handoff_fixture();
        Arc::get_mut(&mut shared).unwrap().inputs.cached[0] = false;
        let state = Readiness::new(&[false]);
        shared.report_node(0, &state.nodes[0]);
        assert_eq!(
            updates.try_recv().unwrap().node_progress,
            Some((shared.inputs.nodes[0].id, NodeWorkStage::Queued, 0.0))
        );
    }

    #[test]
    fn coverage_status_distinguishes_cache_checks_downloads_and_surface_builds() {
        let mut state = Readiness::new(&[false]);
        let node = &mut state.nodes[0];
        node.terrain = TerrainReadiness::CheckingCache;
        assert_eq!(node.progress(true), (NodeWorkStage::CheckingLocalData, 0.0));

        node.terrain = TerrainReadiness::NeedsDownloads { done: 1, total: 2 };
        assert_eq!(node.progress(true), (NodeWorkStage::WaitingForData, 0.5));
        assert_eq!(
            node.progress(false),
            (NodeWorkStage::CheckingLocalData, 0.0)
        );

        node.terrain = TerrainReadiness::Ready;
        assert_eq!(node.progress(true), (NodeWorkStage::Queued, 0.0));
        node.surface = SurfaceReadiness::Fetching(0.5);
        assert_eq!(node.progress(true), (NodeWorkStage::FetchingLidar, 0.5));
        node.surface = SurfaceReadiness::Building;
        assert_eq!(node.progress(true), (NodeWorkStage::Surface, 0.0));
    }

    #[test]
    fn ready_nodes_follow_admission_priority_without_waiting_for_blocked_inputs() {
        let mut queue = Readiness::new(&[false; 3]);
        queue.nodes[0].priority = 2;
        queue.nodes[1].priority = 1;
        queue.nodes[2].priority = 0;
        for position in [0, 1] {
            queue.nodes[position].terrain = TerrainReadiness::Ready;
            queue.nodes[position].surface = SurfaceReadiness::Ready;
        }
        assert_eq!(queue.take_ready(), Some(1));
        assert_eq!(queue.take_ready(), Some(0));
        assert_eq!(queue.take_ready(), None);
    }

    #[test]
    fn bounded_preparation_refills_from_disk_without_download_badges() {
        let (root, shared, _updates) = handoff_fixture();
        let mut inputs = Arc::try_unwrap(shared).ok().unwrap().inputs;
        let cache = root.path().join("disk-terrain");
        std::fs::create_dir_all(cache.join("glo30")).unwrap();
        let tile = cache.join("glo30/Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif");
        tiff::encoder::TiffEncoder::new(std::fs::File::create(tile).unwrap())
            .unwrap()
            .write_image::<tiff::encoder::colortype::Gray32Float>(2, 2, &[135.0; 4])
            .unwrap();
        inputs.terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(cache),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: true,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        ));
        let terrain = inputs.terrain.clone();
        assert!(terrain.coverage_resident_jobs().is_empty());
        inputs.nodes = (0..7)
            .map(|id| {
                let mut node = inputs.nodes[0].clone();
                node.id = id;
                node
            })
            .collect();
        inputs.cached = vec![false; 7];
        let (tx, updates) = std::sync::mpsc::sync_channel(256);
        let preparation = CoveragePreparation::start(inputs, tx, Wake::noop());
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut positions = Vec::new();
            while let Some(node) = preparation.next_ready() {
                positions.push(node.position);
                preparation.finished(node.position);
            }
            done_tx.send(positions).unwrap();
        });
        let mut positions = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("completion releases admission for all seven nodes");
        worker.join().unwrap();
        positions.sort_unstable();
        assert_eq!(positions, vec![0, 1, 2, 3, 4, 5, 6]);
        assert!(!terrain.coverage_resident_jobs().is_empty());
        let stages: Vec<_> = updates
            .try_iter()
            .filter_map(|update| update.node_progress.map(|(_, stage, _)| stage))
            .collect();
        assert!(stages.contains(&NodeWorkStage::CheckingLocalData));
        assert!(!stages.contains(&NodeWorkStage::WaitingForData));
        assert!(!stages.contains(&NodeWorkStage::FetchingLidar));
    }

    #[test]
    fn cancellation_releases_a_coordinator_with_a_full_preparation_window() {
        let (_root, shared, _updates) = handoff_fixture();
        let mut inputs = Arc::try_unwrap(shared).ok().unwrap().inputs;
        inputs.nodes = (0..7)
            .map(|id| {
                let mut node = inputs.nodes[0].clone();
                node.id = id;
                node
            })
            .collect();
        inputs.cached = vec![false; 7];
        let cancel = inputs.cancel_flag.clone();
        let version = inputs.version;
        let (tx, _rx) = std::sync::mpsc::sync_channel(256);
        let preparation = CoveragePreparation::start(inputs, tx, Wake::noop());
        for _ in 0..4 {
            assert!(preparation.next_ready().is_some());
        }
        {
            let state = preparation.0.readiness.lock().unwrap();
            assert!(
                state.nodes[4..]
                    .iter()
                    .all(|node| node.terrain == TerrainReadiness::Queued)
            );
        }
        cancel.store(version + 1, Ordering::Relaxed);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            done_tx.send(preparation.next_ready().is_none()).unwrap();
        });
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap()
        );
        worker.join().unwrap();
    }

    #[test]
    fn a_ready_node_does_not_wait_behind_a_downloading_node() {
        let mut queue = Readiness::new(&[false, true, false]);
        queue.nodes[1].surface = SurfaceReadiness::Ready;
        assert_eq!(queue.take_ready(), Some(1));
        assert_eq!(queue.take_ready(), None);
        queue.nodes[2].terrain = TerrainReadiness::Ready;
        assert_eq!(queue.take_ready(), None, "LiDAR is still needed");
        queue.nodes[2].surface = SurfaceReadiness::Ready;
        assert_eq!(queue.take_ready(), Some(2));
        assert_eq!(queue.take_ready(), None, "a node can only be claimed once");
        queue.nodes[0].terrain = TerrainReadiness::Ready;
        queue.nodes[0].surface = SurfaceReadiness::Ready;
        assert_eq!(queue.take_ready(), Some(0));
    }

    #[test]
    fn a_blocked_download_leaves_a_single_calculation_worker_available() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let mut readiness = Readiness::new(&[false, true]);
        readiness.nodes[1].surface = SurfaceReadiness::Ready;
        let state = Arc::new((Mutex::new(readiness), Condvar::new()));
        let (started_tx, started_rx) = channel();
        let (release_tx, release_rx) = channel();
        let downloading = state.clone();
        DOWNLOAD_WORKERS
            .as_ref()
            .expect("download workers")
            .spawn(move || {
                started_tx.send(()).unwrap();
                let _ = release_rx.recv();
                let mut state = downloading.0.lock().unwrap();
                state.nodes[0].terrain = TerrainReadiness::Ready;
                state.nodes[0].surface = SurfaceReadiness::Ready;
                downloading.1.notify_all();
            });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("download started");
        let cpu = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let (finished_tx, finished_rx) = channel();
        let calculating = state.clone();
        cpu.spawn(move || {
            finished_tx
                .send(wait_for_ready(&calculating.0, &calculating.1, || true))
                .unwrap();
            finished_tx
                .send(wait_for_ready(&calculating.0, &calculating.1, || true))
                .unwrap();
        });
        let first = finished_rx.recv_timeout(Duration::from_secs(5));
        // Always release the simulated download, even if the first assertion
        // fails, so the test cannot leave a worker parked indefinitely.
        release_tx.send(()).unwrap();
        assert_eq!(
            first.unwrap(),
            Some(1),
            "cached node calculated during download"
        );
        assert_eq!(
            finished_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Some(0)
        );
    }

    #[test]
    fn cancellation_releases_a_calculation_waiting_for_downloads() {
        let state = Arc::new((Mutex::new(Readiness::new(&[false])), Condvar::new()));
        let active = Arc::new(AtomicBool::new(true));
        let worker_state = state.clone();
        let worker_active = active.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            tx.send(wait_for_ready(&worker_state.0, &worker_state.1, || {
                worker_active.load(Ordering::Relaxed)
            }))
            .unwrap();
        });
        active.store(false, Ordering::Relaxed);
        state.1.notify_all();
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            None
        );
        worker.join().unwrap();
    }
}
