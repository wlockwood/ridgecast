//! Generating a coverage map for one or more transmitters.
//!
//! A coverage run asks, for every cell on a grid around each node, what fade
//! margin a receiver there would see. It is the most expensive operation in
//! RidgeCast: each cell needs a terrain profile, each node needs its own grid,
//! and each node needs its terrain and optional surface inputs prepared.
//!
//! It lives at the crate root rather than in `app` because nothing about it is
//! interactive. The desktop application and a headless caller need identical
//! answers, and a second implementation would be a second set of numbers.
//!
//! # Shape of a run
//!
//! 1. Check the disk cache; a node whose grid is already held is skipped.
//! 2. Estimate the decoded terrain the remaining nodes need, and stop if it would
//!    exceed the cache budget (see [`CoverageRun::on_budget_exceeded`]).
//! 3. Plan the full terrain, land-cover and LiDAR footprints and queue missing
//!    inputs on download workers, separate from calculation workers.
//! 4. Evaluate whichever nodes have their inputs ready while downloads continue,
//!    then merge those onto the output grid in the original node order.
//!
//! Results stream back as [`CoverageUpdate`] batches so a caller can show partial
//! coverage while the rest computes. [`Wake`] is nudged whenever there is
//! something new to look at.
//!
//! # Versioning
//!
//! A run carries a `version` and a shared cancel flag. Starting a newer run bumps
//! the flag, and this run abandons its remaining work at the next check.
//! Superseded preparation stops acquiring inputs; completed cache entries remain
//! available to subsequent runs.

mod grid;
mod palette;
mod preview_gain;
mod profile;
mod solve;

pub use grid::*;
pub use palette::*;
pub use profile::*;

use crate::calc_phases::{CalcPhase, PhaseUpdate};
use crate::engine::ambient_noise::AmbientNoiseConfig;
use crate::engine::coverage_cache::CoverageCache;
use crate::engine::gpu::GpuEngine;
use crate::engine::landcover::{LandCoverConfig, LandCoverManager};
use crate::engine::link_budget::{free_space_budget_db, free_space_snr_db};
use crate::engine::parallel::CoverageGeneration;
use crate::engine::propagation::PropagationSettings;
use crate::engine::terrain::{CoverageCacheEstimate, RasterBounds, TerrainManager};
use crate::graph::models::{NodeId, ResolvedNodeProfile};
use crate::jobs::Wake;
use crate::jobs::{
    BestUnitAdjacency, BestUnitCoverage, CoverageAlgorithm, CoverageMergeMode, CoverageMode,
    CoverageNodeMargin, CoverageNodeSummary, CoverageUpdate, HexCell,
};
use std::collections::HashSet;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};

/// Merged result grid: hex `(q, r)` to `(best fade margin in dB, owning node)`.
pub type CoverageGrid = std::collections::HashMap<(i32, i32), (f64, crate::graph::models::NodeId)>;

/// Reports saturation on the original per-radio grid, before any map merge or resampling.
pub(crate) struct CoverageRangeProbe {
    saturated: std::sync::mpsc::Sender<NodeId>,
    threshold_db: f64,
}

impl CoverageRangeProbe {
    fn is_saturated(&self, primary: &[f32], reverse: Option<&[f32]>) -> bool {
        covered_hex_fraction_reaches_threshold(primary, reverse, self.threshold_db)
    }

    fn report(&self, node: NodeId) {
        let _ = self.saturated.send(node);
    }
}

fn covered_hex_fraction_reaches_threshold(
    primary: &[f32],
    reverse: Option<&[f32]>,
    threshold_db: f64,
) -> bool {
    if primary.is_empty() || reverse.is_some_and(|values| values.len() != primary.len()) {
        return false;
    }
    let covered = |margin: f32| {
        margin.is_finite()
            && margin != COVERAGE_UNAVAILABLE_OFFLINE
            && f64::from(margin) >= threshold_db
    };
    let covered_count = primary
        .iter()
        .enumerate()
        .filter(|&(index, &margin)| {
            covered(margin) && reverse.is_none_or(|values| covered(values[index]))
        })
        .count();
    covered_count >= primary.len() - primary.len() / 5
}

#[cfg(test)]
mod adaptive_range_tests {
    use super::*;

    #[test]
    fn saturation_requires_at_least_eighty_percent_of_all_hexes() {
        let saturated =
            |margins: &[f32]| covered_hex_fraction_reaches_threshold(margins, None, 2.0);
        assert!(saturated(&[
            2.0,
            2.0,
            2.0,
            2.0,
            COVERAGE_UNAVAILABLE_OFFLINE
        ]));
        assert!(!saturated(&[
            2.0,
            2.0,
            2.0,
            COVERAGE_UNAVAILABLE_OFFLINE,
            -1.0
        ]));
        assert!(!saturated(&[2.0, 2.0, 2.0, 2.0, -1.0, f32::NEG_INFINITY]));
        assert!(!saturated(&[]));
    }

    #[test]
    fn two_way_saturation_requires_both_directions_on_the_same_hex() {
        let tx = [2.0, 2.0, 2.0, 2.0, -1.0];
        let rx = [2.0, 2.0, 2.0, -1.0, 2.0];
        assert!(covered_hex_fraction_reaches_threshold(&tx, Some(&tx), 2.0));
        assert!(!covered_hex_fraction_reaches_threshold(&tx, Some(&rx), 2.0));
    }
}

/// Picks which node owns a cell: the higher fade margin, with an exact tie going to the node
/// earlier in the selection so the result does not depend on which node finished first.
fn preferred_coverage_owner(
    current: (f64, NodeId),
    candidate: (f64, NodeId),
    node_positions: &std::collections::HashMap<NodeId, usize>,
) -> (f64, NodeId) {
    let candidate_first = node_positions
        .get(&candidate.1)
        .copied()
        .unwrap_or(usize::MAX)
        < node_positions
            .get(&current.1)
            .copied()
            .unwrap_or(usize::MAX);
    if candidate.0 > current.0 || (candidate.0 == current.0 && candidate_first) {
        candidate
    } else {
        current
    }
}

/// Coverage keeps full per-node margins for analysis and hover details. Keep
/// their total bounded as well as the number of cells: otherwise a dense
/// Best Unit run grows with `cells × selected_nodes` and can exhaust memory.
pub const MAX_RETAINED_COVERAGE_MARGINS: f64 = 4_000_000.0;

/// How many cells are published per batch. Larger batches amortize channel overhead
/// across high-resolution runs without letting UI frames accumulate unboundedly.
const COVERAGE_RESULT_CHUNK_SIZE: usize = 4_000;

/// Maximum cached nodes validated and folded per parallel Rayon batch.
const CACHED_NODE_BATCH_SIZE: usize = 32;

/// Minimum interval between progress-only updates emitted while folding cached nodes.
const CACHED_PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(33);

/// Upper bound on rays in the radial sweep, so a fine angular resolution over a
/// long range cannot become unbounded work.
const MAX_RADIAL_RAYS: usize = 720;

/// How a run treats the coverage cache and the decoded-terrain budget check.
///
/// `Normal` reads the cache and stops for confirmation if the misses would exceed the budget.
/// `BudgetConfirmed` reads the cache but skips the budget check. `Recompute` ignores cached
/// grids (it also skips the budget check, which only applies to `Normal`).
#[derive(Clone, Copy, PartialEq)]
pub enum CoverageRunPolicy {
    Normal,
    Recompute,
    BudgetConfirmed,
    /// Exact requested headless grid with a separately admitted workload.
    Headless {
        cell_budget: usize,
        accept_terrain_budget: bool,
    },
    /// Use only local source data. Enforce the terrain budget, bypass both RF
    /// cache reads and writes and never clear shared surface evidence.
    Verify,
}

impl CoverageRunPolicy {
    fn cell_budget(self) -> Option<usize> {
        match self {
            Self::Headless { cell_budget, .. } => Some(cell_budget),
            _ => None,
        }
    }

    fn checks_terrain_budget(self) -> bool {
        matches!(
            self,
            Self::Normal
                | Self::Verify
                | Self::Headless {
                    accept_terrain_budget: false,
                    ..
                }
        )
    }
}

/// Whether preflight can bypass preparation. With node-blob LiDAR on, a
/// revision-zero hit must first give preparation a chance to obtain a measured
/// surface. The solver can reuse that hit if the prepared revision is still zero.
pub fn coverage_cache_entry_is_usable(
    entry_exists: bool,
    measured_node_surface_enabled: bool,
    surface_revision: u64,
) -> bool {
    entry_exists && (!measured_node_surface_enabled || surface_revision != 0)
}

/// Preflight cache admission for measured-surface coverage: reuses cached grids
/// immediately when a measured surface matches, when no blob surface is needed,
/// when online discovery already confirmed `NoAcquisitionCoverage` in this
/// session, or while `Work Offline` is enabled.
pub(crate) fn coverage_preflight_entry_is_usable(
    entry_exists: bool,
    measured_node_surface_enabled: bool,
    surface_status: crate::engine::itm_dsm::CachedNodeSurfaceStatus,
    downloads_offline: bool,
) -> bool {
    if !entry_exists {
        return false;
    }
    if !measured_node_surface_enabled || downloads_offline {
        return true;
    }
    matches!(
        surface_status,
        crate::engine::itm_dsm::CachedNodeSurfaceStatus::NoSurfaceNeeded
            | crate::engine::itm_dsm::CachedNodeSurfaceStatus::ConfirmedUncovered
            | crate::engine::itm_dsm::CachedNodeSurfaceStatus::Measured(_)
    )
}

/// Called when a run would need more decoded terrain than the cache budget
/// allows, instead of silently thrashing the cache or exhausting memory.
///
/// The run stops without computing anything. A caller that wants to proceed
/// anyway re-submits with [`CoverageRunPolicy::BudgetConfirmed`].
pub type BudgetCallback = Box<dyn FnOnce(&CoverageCacheEstimate, &[ResolvedNodeProfile]) + Send>;
/// Called after available coverage is published, when a disabled terrain dataset could fill
/// remaining gaps. Only reports; it never enables a source itself.
pub type MissingTerrainCallback =
    Box<dyn FnOnce(crate::coverage_terrain::CoverageTerrainNotice, &[ResolvedNodeProfile]) + Send>;

/// One coverage run, owning everything it needs.
///
/// Every field is owned or an `Arc`, so a run borrows nothing from its caller and
/// can be handed to a thread wholesale.
pub struct CoverageRun {
    /// Both directions retain the same immutable context for each ready node.
    pub shared_surface_context: Arc<crate::coverage_queue::SharedSurfaceContexts>,
    /// Resolved transmitters, already filtered to the selection to compute.
    pub nodes: Vec<ResolvedNodeProfile>,
    /// A preview is re-fired while panning, is clamped to `visible_bounds`, and
    /// skips the cache, the phase reporting and the LiDAR plan entirely.
    pub is_preview: bool,
    /// For Unique Coverage: which nodes the question is about.
    pub target_nodes: Option<HashSet<NodeId>>,
    pub policy: CoverageRunPolicy,
    /// The receiver assumed in every cell. Coverage is a statement about a
    /// particular radio standing there, not about the ground alone.
    pub test_node: ResolvedNodeProfile,
    pub mode: CoverageMode,
    pub merge_mode: CoverageMergeMode,
    pub algorithm: CoverageAlgorithm,
    pub frequency_mhz: f64,
    pub snr_threshold: f64,
    pub best_unit_threshold: f64,
    /// Band cut points: good, fair and marginal fade margin in dB.
    pub snr_good: f64,
    pub snr_fair: f64,
    pub snr_marginal: f64,
    pub smooth_coverage_colors: bool,
    pub hex_resolution_m: f64,
    pub range_m: f64,
    pub angular_resolution_deg: f64,
    /// Clamps a preview to what is on screen; ignored for a full run.
    pub visible_bounds: Option<(f64, f64, f64, f64)>,
    pub best_unit_palette: Vec<Rgba>,
    pub land_cover_config: LandCoverConfig,
    pub propagation: PropagationSettings,
    pub ambient_noise: AmbientNoiseConfig,
    pub terrain: Arc<TerrainManager>,
    pub land_cover: Arc<LandCoverManager>,
    pub cache: Arc<Mutex<CoverageCache>>,
    pub gpu: Option<Arc<GpuEngine>>,
    /// Only the ITM shader exists, so other models stay on the CPU path rather
    /// than silently mixing approximations.
    pub use_gpu_acceleration: bool,
    /// Filled with a description of the LiDAR the run needs.
    pub lidar_storage: Arc<Mutex<Option<String>>>,
    /// Shared generation counter. The run stops once this no longer matches
    /// `version`.
    pub cancel_flag: Arc<AtomicU64>,
    pub version: u64,
    /// Whether a height study is driving this run. A study compares two heights,
    /// so it counts a cell as reached at the run's own threshold rather than at
    /// the marginal floor, and it skips the per-node progress badges.
    pub is_height_study: bool,
    /// Receives the decoded-terrain estimate when a height study drives the run
    /// and reports it separately.
    pub study_budget: Option<std::sync::mpsc::Sender<CoverageCacheEstimate>>,
    /// See [`BudgetCallback`].
    pub on_budget_exceeded: Option<BudgetCallback>,
    /// Reports a disabled dataset that may fill remaining gaps, after the
    /// available coverage has been published. Never enables a source itself.
    pub on_missing_terrain: Option<MissingTerrainCallback>,
}

/// Directional grids produced together, then consumed by the existing RX merge path.
/// Only margins are retained: terrain and clutter profiles stay bounded to one node/chunk.
#[derive(Default)]
pub(crate) struct JointCoverageResults {
    state: Mutex<JointCoverageState>,
    /// The producer records each contributing grid once. An unstable or
    /// unreadable grid has no entry, including after the last permitted retry.
    identities: Mutex<std::collections::BTreeMap<usize, NodeDataIdentity>>,
    changed: std::sync::Condvar,
}

#[derive(Default)]
struct JointCoverageState {
    pending: std::collections::VecDeque<(usize, Vec<f32>)>,
    bytes: usize,
    finished: bool,
    receiver_stopped: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NodeDataIdentity {
    fingerprint: [u8; 32],
    surface_revision: u64,
}

impl JointCoverageResults {
    fn record_data(
        &self,
        position: usize,
        initial: Option<[u8; 32]>,
        final_data: Option<[u8; 32]>,
        surface_revision: u64,
    ) {
        let mut identities = self
            .identities
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(fingerprint) = initial.filter(|_| initial == final_data) {
            identities.insert(
                position,
                NodeDataIdentity {
                    fingerprint,
                    surface_revision,
                },
            );
        } else {
            identities.remove(&position);
        }
    }

    fn publish(&self, position: usize, snrs: Vec<f32>, generation: &CoverageGeneration) {
        const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;
        let bytes = snrs.len() * std::mem::size_of::<f32>();
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        while generation.is_current()
            && !state.receiver_stopped
            && !state.pending.is_empty()
            && state.bytes.saturating_add(bytes) > MAX_PENDING_BYTES
        {
            state = self
                .changed
                .wait_timeout(state, std::time::Duration::from_millis(100))
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
        if generation.is_current() && !state.receiver_stopped {
            state.bytes += bytes;
            state.pending.push_back((position, snrs));
            self.changed.notify_all();
        }
    }

    fn next(&self, generation: &CoverageGeneration) -> Option<(usize, Vec<f32>)> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            if !generation.is_current() {
                return None;
            }
            if let Some((position, snrs)) = state.pending.pop_front() {
                state.bytes -= snrs.len() * std::mem::size_of::<f32>();
                self.changed.notify_all();
                return Some((position, snrs));
            }
            if state.finished {
                return None;
            }
            state = self
                .changed
                .wait_timeout(state, std::time::Duration::from_millis(100))
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
    }
}

struct JointCoverageEndpoint(JointCoveragePass);

impl Drop for JointCoverageEndpoint {
    fn drop(&mut self) {
        let mut state = self
            .0
            .results
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.0.produce {
            state.finished = true;
        } else {
            state.receiver_stopped = true;
        }
        self.0.results.changed.notify_all();
    }
}

#[derive(Clone)]
pub(crate) struct JointCoveragePass {
    pub results: Arc<JointCoverageResults>,
    pub produce: bool,
}

type ReceiverNoiseKey = (usize, u64, u64, usize);

/// Shared across node grids and free-space folding. OnceLock avoids duplicate histograms
/// when parallel cells ask for the same receiver concurrently.
struct CoverageReceiverNoise {
    values:
        Mutex<std::collections::HashMap<ReceiverNoiseKey, Arc<std::sync::OnceLock<Option<f64>>>>>,
    max_entries: usize,
}

impl Default for CoverageReceiverNoise {
    fn default() -> Self {
        Self {
            values: Mutex::default(),
            max_entries: 2 * MAX_HEXES_PER_NODE as usize,
        }
    }
}

impl CoverageReceiverNoise {
    fn prepare_for_node(&self, expected_entries: usize) {
        let mut values = self
            .values
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if values.len().saturating_add(expected_entries) > self.max_entries {
            values.clear();
        }
    }

    fn get_or_evaluate(
        &self,
        location: crate::engine::ambient_noise::ReceiverNoiseLocation<'_>,
        revision: usize,
        evaluate: impl FnOnce() -> Option<f64>,
    ) -> Option<f64> {
        let key = (
            std::ptr::from_ref(location.radio) as usize,
            location.coordinate.0.to_bits(),
            location.coordinate.1.to_bits(),
            revision,
        );
        let value = {
            let mut values = self
                .values
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(value) = values.get(&key) {
                Some(value.clone())
            } else if values.len() < self.max_entries {
                Some(values.entry(key).or_default().clone())
            } else {
                None
            }
        };
        match value {
            Some(value) => *value.get_or_init(evaluate),
            None => evaluate(),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub enum CoverageBackend {
    #[default]
    Cpu,
    CpuFallback(&'static str),
    GpuPreview,
}

impl CoverageBackend {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::CpuFallback(reason) => reason,
            Self::GpuPreview => "GPU approximation",
        }
    }

    pub fn algorithm(self, configured: CoverageAlgorithm) -> CoverageAlgorithm {
        match self {
            Self::GpuPreview => CoverageAlgorithm::RadialSweep,
            Self::Cpu | Self::CpuFallback(_) => configured,
        }
    }
}

/// Footprint of the source inventory used for node cache keys. Recheck
/// this same footprint at publication and when binding a retained run.
pub struct ServiceData<'a> {
    pub terrain: &'a TerrainManager,
    pub land_cover: &'a LandCoverManager,
    pub settings: &'a PropagationSettings,
    pub noise: &'a AmbientNoiseConfig,
    pub range_m: f64,
}

impl ServiceData<'_> {
    fn fingerprint_range(&self, node: &ResolvedNodeProfile, effective_noise: bool) -> f64 {
        node.coverage_range_m
            .unwrap_or(self.range_m)
            .max(self.settings.itm_dsm.blob_max_range_m)
            + self.settings.itm_dsm.surface_context_m
            + coverage_land_cover_padding(self.noise, effective_noise)
    }

    /// This runs only on workers. Bracket the inventory walk with live
    /// revisions so a concurrent publication cannot relabel an older grid.
    pub fn digest(
        &self,
        nodes: &[ResolvedNodeProfile],
        current: impl Fn() -> bool,
    ) -> Option<[u8; 32]> {
        self.checked_digest(nodes, current, None)
    }

    fn checked_digest(
        &self,
        nodes: &[ResolvedNodeProfile],
        current: impl Fn() -> bool,
        solved: Option<&JointCoverageResults>,
    ) -> Option<[u8; 32]> {
        self.digest_with_cancel(
            nodes,
            current,
            solved,
            &Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
    }

    pub(crate) fn analysis_digest(
        &self,
        nodes: &[ResolvedNodeProfile],
        cancel: &crate::analysis::jobs::CancellationToken,
    ) -> Result<[u8; 32], crate::analysis::jobs::AnalysisError> {
        cancel.check()?;
        let actual = self.digest_with_cancel(nodes, || !cancel.is_canceled(), None, cancel.flag());
        cancel.check()?;
        actual.ok_or_else(|| {
            crate::analysis::jobs::AnalysisError::MissingData(
                "Cannot verify local terrain and surface data. Check sources and retry.".into(),
            )
        })
    }

    /// Re-read each contributor footprint once before publishing a comparison.
    /// An external writer may replace cached files without changing a manager
    /// revision. This checks source metadata and surface status, never cell masks.
    pub fn recheck_analysis_sources(
        &self,
        nodes: &[ResolvedNodeProfile],
        expected: [u8; 32],
        cancel: &crate::analysis::jobs::CancellationToken,
    ) -> Result<(), crate::analysis::jobs::AnalysisError> {
        if self.analysis_digest(nodes, cancel)? != expected {
            return Err(crate::analysis::jobs::AnalysisError::MissingData("The coverage sources changed or became unavailable. Refresh coverage and any required links before comparing again.".into()));
        }
        Ok(())
    }

    fn digest_with_cancel(
        &self,
        nodes: &[ResolvedNodeProfile],
        current: impl Fn() -> bool,
        solved: Option<&JointCoverageResults>,
        cancel: &Arc<std::sync::atomic::AtomicBool>,
    ) -> Option<[u8; 32]> {
        use crate::analysis::evidence::live_data;
        use sha2::{Digest, Sha256};
        let before = live_data(self.terrain, self.land_cover);
        let inventory = crate::engine::coverage_cache::data_fingerprints(
            self.terrain,
            self.land_cover,
            nodes,
            |node| self.fingerprint_range(node, self.noise.atmospheric.is_some()),
            &current,
        );
        let mut digest = Sha256::new();
        let solved = solved.map(|results| {
            results
                .identities
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        });
        if inventory.len() != nodes.len()
            || solved
                .as_ref()
                .is_some_and(|entries| entries.len() != nodes.len())
        {
            return None;
        }
        for (position, (node, fingerprint)) in nodes.iter().zip(inventory).enumerate() {
            if !current() {
                return None;
            }
            let surface_revision = crate::engine::itm_dsm::cached_node_surface_status(
                &crate::engine::itm_dsm::Site::new(node),
                self.land_cover,
                self.settings,
                cancel,
            )
            .revision();
            let live = NodeDataIdentity {
                fingerprint: fingerprint?,
                surface_revision,
            };
            if solved
                .as_ref()
                .is_some_and(|entries| entries.get(&position) != Some(&live))
            {
                return None;
            }
            digest.update(node.id.to_le_bytes());
            digest.update(live.fingerprint);
            digest.update(surface_revision.to_le_bytes());
        }
        (current() && before == live_data(self.terrain, self.land_cover))
            .then(|| digest.finalize().into())
    }
}

impl CoverageRun {
    /// Called by the joint worker before its final publication. No display or
    /// selection state enters the identity of a service calculation.
    pub(crate) fn service_receipt(
        &self,
        terrain_revision: u64,
        solved: &JointCoverageResults,
        radius_m: f64,
        cells: usize,
    ) -> Option<crate::jobs::ServiceReceipt> {
        use crate::analysis::evidence::{ServiceSettings, live_data};
        let data = live_data(&self.terrain, &self.land_cover);
        if self.is_preview
            || self.is_height_study
            || self.mode != CoverageMode::TwoWayCoverage
            || !terrain_revision.is_multiple_of(2)
            || terrain_revision != data[0]
        {
            return None;
        }
        let settings = ServiceSettings {
            receiver: &self.test_node,
            method: self.algorithm,
            frequency_mhz: self.frequency_mhz,
            range_m: self.range_m,
            requested_radius_m: self.hex_resolution_m,
            angular_resolution_deg: self.angular_resolution_deg,
            propagation: &self.propagation,
            land_cover: &self.land_cover_config,
            noise: &self.ambient_noise,
        };
        let input_digest = settings.digest(self.nodes.iter().map(Some), || {
            self.cancel_flag.load(std::sync::atomic::Ordering::Relaxed) == self.version
        })?;
        let data_digest = ServiceData {
            terrain: &self.terrain,
            land_cover: &self.land_cover,
            settings: &self.propagation,
            noise: &self.ambient_noise,
            range_m: self.range_m,
        }
        .checked_digest(
            &self.nodes,
            || self.cancel_flag.load(std::sync::atomic::Ordering::Relaxed) == self.version,
            Some(solved),
        )?;
        if live_data(&self.terrain, &self.land_cover) != data {
            return None;
        }
        Some(crate::jobs::ServiceReceipt {
            schema: 2,
            data_digest,
            version: self.version,
            input_digest,
            method: self.algorithm,
            requested_radius_m: self.hex_resolution_m,
            radius_m,
            cells,
            live_data: Some(data),
        })
    }

    fn grid_limits(&self) -> CoverageGridLimits {
        let merge_mode = if self.mode == CoverageMode::TwoWayCoverage {
            crate::two_way_coverage::DIRECTIONAL_MERGE_MODE
        } else {
            self.merge_mode
        };
        coverage_grid_limits(
            &self.nodes,
            self.range_m,
            merge_mode,
            self.is_preview,
            self.visible_bounds,
        )
    }

    pub fn minimum_map_cell_radius_m(&self) -> Option<f64> {
        (!self.is_preview && !self.nodes.is_empty()).then(|| self.grid_limits().min_map_radius_m)
    }

    /// Allowed full-map cell radii for this run's evaluation areas and merge mode.
    pub fn map_cell_radius_bounds_m(&self) -> Option<std::ops::RangeInclusive<f64>> {
        let minimum = self.minimum_map_cell_radius_m()?;
        let shortest_range = self
            .nodes
            .iter()
            .map(|node| node.coverage_range_m.unwrap_or(self.range_m))
            .fold(f64::INFINITY, f64::min);
        Some(hex_radius_bounds_m(shortest_range, minimum))
    }

    pub fn backend(&self, uses_packet_noise: bool) -> CoverageBackend {
        if !self.is_preview || !self.use_gpu_acceleration {
            return CoverageBackend::Cpu;
        }
        let unsupported_radio = |node: &ResolvedNodeProfile| {
            node.antenna_vertical_response.is_some()
                && node
                    .antenna_pattern
                    .as_ref()
                    .is_none_or(|pattern| pattern.elevation.is_empty())
        };
        let reason = if self.mode == CoverageMode::TwoWayCoverage {
            "CPU (Two-way preview)"
        } else if self.gpu.is_none() {
            "CPU (GPU unavailable)"
        } else if !self.propagation.supports_gpu() {
            "CPU (selected propagation model)"
        } else if uses_packet_noise || self.ambient_noise.atmospheric.is_some() {
            "CPU (receiver noise calculation)"
        } else if unsupported_radio(&self.test_node) || self.nodes.iter().any(unsupported_radio) {
            "CPU (antenna pattern)"
        } else {
            return CoverageBackend::GpuPreview;
        };
        CoverageBackend::CpuFallback(reason)
    }
    /// Computes the coverage, publishing batches on `tx` until it finishes.
    ///
    /// Blocks for the whole run, so callers put it on a thread of its own.
    /// Full runs execute in cached-downloads-only mode: new data is fetched by the preparation
    /// queue, never by calculation workers. Previews may fetch on demand.
    pub fn run(self, tx: SyncSender<CoverageUpdate>, wake: Wake) {
        self.run_with_range_probe(tx, wake, None);
    }

    /// Optionally report radios with coverage in at least 80% of their evaluated hexes.
    pub fn run_with_range_probe(
        mut self,
        tx: SyncSender<CoverageUpdate>,
        wake: Wake,
        saturated: Option<std::sync::mpsc::Sender<NodeId>>,
    ) {
        let probe = saturated.map(|saturated| CoverageRangeProbe {
            saturated,
            threshold_db: if self.merge_mode == CoverageMergeMode::MaxFadeMargin {
                self.snr_threshold
            } else {
                self.best_unit_threshold
            },
        });
        // The palette supplies owner hues. Visibility and opacity belong to the cells
        // and their renderer. Use the same source alpha in every direction.
        for color in &mut self.best_unit_palette {
            color.3 = crate::coverage_bands::STANDARD_COVERAGE_ALPHA;
        }
        self.run_direction(tx, wake, None, probe);
    }

    pub(crate) fn run_direction(
        self,
        tx: SyncSender<CoverageUpdate>,
        wake: Wake,
        joint: Option<JointCoveragePass>,
        probe: Option<CoverageRangeProbe>,
    ) {
        let _endpoint = joint.as_ref().cloned().map(JointCoverageEndpoint);
        if self.is_preview {
            self.run_inner(tx, wake, joint, None, None);
        } else {
            crate::engine::download_tracker::with_cached_downloads_only(|| {
                self.run_inner(tx, wake, joint, None, probe)
            });
        }
    }

    pub fn run_packet_delivery(self, tx: SyncSender<CoverageUpdate>) {
        crate::engine::download_tracker::with_cached_downloads_only(|| {
            self.run_inner(tx, Wake::noop(), None, None, None)
        });
    }
}

#[cfg(test)]
mod best_unit_color_tests;

#[cfg(test)]
mod lidar_coverage_cache_tests;

#[cfg(test)]
mod offline_coverage_tests;

#[cfg(test)]
mod missing_terrain_run_tests;

#[cfg(test)]
mod coverage_grid_tests;
