//! Message vocabulary shared between the engine's background runs and whatever
//! drives them.
//!
//! These types describe *what a link or coverage run reports*, not how anything
//! draws it. They live here rather than in `app` because the engine produces
//! them: `engine::site_finder` sends [`SiteFinderUpdate`], and the link and
//! coverage workers send [`CalcMessage`] and [`CoverageUpdate`]. Keeping them
//! out of `app` is what lets the engine be driven by something other than the
//! desktop UI.
//!
//! Not to be confused with [`crate::analysis::jobs`], which is the cancellation
//! and result-caching vocabulary for network analyses.

use std::sync::Arc;

use crate::calc_phases::PhaseUpdate;
use crate::engine::ambient_noise::NoiseFloorExplanation;
use crate::graph::models::{DirectedLink, NodeId};
use crate::node_work::NodeWorkStage;

/// A nudge to whoever is watching a background run, sent whenever there is
/// something new to see.
///
/// The engine has no opinion on what that means. The desktop application asks
/// egui for a repaint; a non-interactive caller that polls the channel itself
/// wants [`Wake::noop`]. This exists so the engine does not have to name a UI
/// type to say "I have made progress".
#[derive(Clone)]
pub struct Wake(Arc<dyn Fn() + Send + Sync>);

impl Wake {
    pub fn new(notify: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(notify))
    }

    /// A wake that does nothing, for callers that read the channel directly.
    pub fn noop() -> Self {
        Self(Arc::new(|| {}))
    }

    pub fn notify(&self) {
        (self.0)();
    }
}

impl Default for Wake {
    fn default() -> Self {
        Self::noop()
    }
}

impl std::fmt::Debug for Wake {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Wake")
    }
}

/// Messages sent from a background link calculation back to its caller.
pub enum CalcMessage {
    /// Reports progress of the calculation: (completed_links, total_links, status_message)
    Progress(usize, usize, String),
    /// Indicates a chunk of newly calculated links is ready.
    PartialResult(Vec<DirectedLink>),
    /// How far each node's own data has arrived, during a phase that can say
    /// so. Carries real fractions rather than elapsed-time guesses, which is
    /// what makes the estimate on the map worth showing.
    NodeStages(NodeWorkStage, Vec<(NodeId, f32)>),
    /// Nodes that have nothing further to report individually and should stop
    /// being drawn as busy. The link pass speaks per node only while it is
    /// fetching LiDAR; everything after that is per *link*, so without this the
    /// nodes keep the last thing the fetch said about them — "Fetching LiDAR
    /// 100%" — for the whole of a solve that can run for minutes.
    NodesRetired(Vec<NodeId>),
    /// Where the run as a whole has got to, one entry per step it can speak
    /// for. Carried separately from `Progress` because the steps before the
    /// solve have their own denominators — tiles, sites — that a single link
    /// count cannot express.
    Phases(Vec<PhaseUpdate>),
    /// Per-node modeled and selected noise floors, including receivers whose
    /// links did not clear the SNR cutoff, paired with the population data
    /// revision they were sampled against. A later revision means a WorldPop
    /// tile finished downloading after these were computed.
    NoiseResults(
        std::collections::HashMap<NodeId, NoiseFloorExplanation>,
        usize,
    ),
    /// The inputs this run's links were computed for, as
    /// [`crate::engine::link_cache::LinkCache::network_inputs`]. Sent just
    /// before `Finished` on a run that completed; a saved network records it
    /// beside its links so reopening can reuse them.
    LinkInputs(String),
    /// Identifies the sparse evidence stream, including interrupted runs.
    LinkCacheStarted(crate::graph::link_results::NetworkLinkCache),
    /// Bounded directed outcomes; missing pairs remain unknown.
    LinkCacheRecords(Vec<crate::graph::link_results::PairRecord>),
    /// Indicates the calculation has finished.
    Finished,
}

/// Algorithm used for calculating RF coverage areas.
#[derive(PartialEq, Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub enum CoverageAlgorithm {
    /// Evaluates coverage on a grid of hexagonal vertices. Slower but more visually continuous.
    VertexGrid,
    /// Evaluates coverage by casting rays radially from the node. Faster but can have gaps at range.
    RadialSweep,
}

impl CoverageAlgorithm {
    pub const fn label(self) -> &'static str {
        match self {
            Self::VertexGrid => "Vertex Grid",
            Self::RadialSweep => "Radial Sweep",
        }
    }
}

/// Determines whether we are calculating coverage for a transmitter (where can it reach?)
/// or a receiver (who can reach it?).
#[derive(PartialEq, Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub enum CoverageMode {
    TxCoverage,
    RxCoverage,
    /// Per serving site, the lower of its separately evaluated TX and RX margins.
    TwoWayCoverage,
}

/// How overlapping per-node coverage is combined into one value per cell.
#[derive(PartialEq, Eq, Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub enum CoverageMergeMode {
    MaxFadeMargin,
    BestUnit,
    Redundancy,
    UniqueCoverage,
}

/// A node and the color chosen to represent it in a Best Unit coverage map.
pub type NodeColorRgba = (NodeId, (u8, u8, u8, u8));

/// Which Best Unit owners border which, keyed by node, counting shared cell
/// boundaries. Retained so a palette edit can re-color finished coverage
/// without recalculating it.
pub type BestUnitAdjacency =
    std::collections::HashMap<NodeId, std::collections::HashMap<NodeId, usize>>;

/// Only a completed, full, two-way join can attest to the sparse path convention.
/// Schema 2 binds each node to the data used in the solve and records every in-range path, using None for each unavailable direction.
/// Sites absent from a cell are outside its study range.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct ServiceReceipt {
    pub schema: u32,
    pub version: u64,
    pub input_digest: [u8; 32],
    #[serde(default)]
    pub data_digest: [u8; 32],
    pub method: CoverageAlgorithm,
    pub requested_radius_m: f64,
    pub radius_m: f64,
    pub cells: usize,
    /// Live revisions are process-local. Durable archives validate their source fingerprint.
    #[serde(skip)]
    pub live_data: Option<[u64; 4]>,
}

/// Result counts before display-only smoothing or filtering.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct CoverageOutcome {
    #[serde(default)]
    pub service: Option<ServiceReceipt>,
    pub visible_cells: usize,
    /// Missing radio-to-cell evaluations, including when another radio serves the cell.
    pub unavailable_paths: usize,
    pub surface_fallback_radios: usize,
    /// Profile evaluations that sampled the mixed-source estimate.
    pub modeled_obstruction_paths: usize,
    /// Profile evaluations retaining categorical clutter due to missing or invalid modeled data.
    pub modeled_obstruction_missing_paths: usize,
    /// Profile evaluations that suppressed extra clutter above GLO terrain.
    pub glo_surface_suppressed_paths: usize,
}

/// A chunk of calculated coverage data sent from a background run to its caller.
pub struct CoverageUpdate {
    pub hexes: Vec<HexCell>,
    /// Effective merged grid used to construct result polygons, after any
    /// adaptive coarsening. Progress-only updates leave this unchanged.
    pub grid_resolution_m: Option<f64>,
    pub is_finished: bool,
    /// Set on the finishing update of a full (non-preview) run that solved at
    /// least one node instead of reading its coverage from the cache. Coverage
    /// solved this way is new work, so the selection that produced it is worth
    /// saving with the network.
    pub solved_new_coverage: bool,
    pub is_preview: bool,
    pub version: u64,
    /// Cumulative completed nodes. Zero on phase-only updates.
    pub processed_units: usize,
    /// Total nodes in the run. Zero leaves progress unchanged.
    pub total_units: usize,
    /// Node this update speaks for, and how far through its own work it is.
    /// Progress-only updates carry this so the map can mark that one node busy
    /// rather than implying the whole run is uniformly in flight.
    pub node_progress: Option<(NodeId, NodeWorkStage, f32)>,
    /// Node that has just finished and should stop being drawn as busy.
    pub finished_node: Option<NodeId>,
    /// Where the run as a whole has got to. Empty on updates that only carry
    /// results; downloading inputs and evaluating ready nodes can advance
    /// several phases together.
    pub phases: Vec<PhaseUpdate>,
    pub duration_ms: Option<u64>,
    /// Sent with completion only.
    pub outcome: Option<CoverageOutcome>,
    /// Uncached CPU work only; previews and cache hits never train the ETA.
    pub timing: Option<crate::coverage_eta::CoverageTimingSample>,
    pub best_unit_node_colors: Option<Vec<NodeColorRgba>>,
    /// Owner boundary graph behind `best_unit_node_colors`, retained so a palette edit can
    /// re-color the finished coverage without recalculating it.
    pub best_unit_adjacency: Option<BestUnitAdjacency>,
    /// `(lat, lon)` centers of the cells this run would have reached on free-space
    /// path loss alone. Computed on the same hex grid as `hexes` so the two can be
    /// compared cell-for-cell, and sent only with the finishing update.
    pub free_space_centers: Option<Vec<(f64, f64)>>,
}

/// Represents a single hexagonal cell of calculated RF coverage on the map.
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct HexCell {
    /// Corner vertices as `(latitude, longitude)` pairs. Stated explicitly
    /// because the order is not inferable from the type and getting it backwards
    /// silently moves a cell to the wrong place on Earth.
    pub polygon: Vec<(f64, f64)>,
    /// Source fill. Solid cells use alpha 255, and masked cells use zero.
    /// Display opacity scales this alpha before blending.
    pub color_rgba: (u8, u8, u8, u8),
    pub snr_db: f64,
    /// Terrain was missing; no signal estimate exists. The serialized field
    /// name is retained for compatibility with earlier offline coverage.
    #[serde(default)]
    pub unavailable_offline: bool,
    /// Hover-only details are not part of persisted/exported coverage data.
    #[serde(skip)]
    pub best_unit: Option<BestUnitCoverage>,
}

/// Ground area of one cell, in square kilometers.
///
/// An equirectangular shoelace over the cell's own polygon rather than a
/// nominal figure derived from the hex resolution: cells at the top and bottom
/// of a tall export cover measurably different ground, and the polygon is the
/// only thing that knows it.
pub fn cell_area_km2(cell: &HexCell) -> f64 {
    if cell.polygon.len() < 3 {
        return 0.0;
    }
    let mean_lat =
        cell.polygon.iter().map(|point| point.0).sum::<f64>() / cell.polygon.len() as f64;
    let lon_scale = 111_320.0 * mean_lat.to_radians().cos();
    let lat_scale = 111_320.0;
    let origin = cell.polygon[0];
    let mut twice_area = 0.0;
    for index in 0..cell.polygon.len() {
        let a = cell.polygon[index];
        let b = cell.polygon[(index + 1) % cell.polygon.len()];
        twice_area += (a.1 - origin.1) * lon_scale * (b.0 - origin.0) * lat_scale
            - (b.1 - origin.1) * lon_scale * (a.0 - origin.0) * lat_scale;
    }
    twice_area.abs() / 2.0 / 1_000_000.0
}

impl HexCell {
    /// Geographic center of the cell, as `(latitude, longitude)`.
    ///
    /// Centralised because `polygon`'s coordinate order is exactly the kind of
    /// detail callers get backwards — four separate call sites once bound its
    /// first element to a variable named `lon`, which silently placed every cell
    /// on the wrong part of the globe. An empty polygon yields the origin;
    /// callers that care check `polygon.is_empty()` first.
    pub fn center(&self) -> (f64, f64) {
        let count = self.polygon.len().max(1) as f64;
        (
            self.polygon.iter().map(|point| point.0).sum::<f64>() / count,
            self.polygon.iter().map(|point| point.1).sum::<f64>() / count,
        )
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct BestUnitCoverage {
    pub nodes: std::sync::Arc<[CoverageNodeSummary]>,
    /// Index into `nodes` of the node with the best margin at this cell.
    pub winner_index: u32,
    pub margins: Vec<CoverageNodeMargin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub directional_margins: Vec<CoverageNodeDirectionalMargins>,
}

/// Keep completed-node progress monotonic within a run. Map assembly has its
/// own phase, so a different denominator cannot reset this counter.
pub fn coverage_progress_after(current: (usize, usize), report: (usize, usize)) -> (usize, usize) {
    if report.1 == 0 || (current.1 != 0 && current.1 != report.1) {
        return current;
    }
    let completed = current.0.max(report.0);
    (completed.min(report.1), report.1)
}

#[cfg(test)]
mod coverage_progress_tests {
    use super::coverage_progress_after;

    #[test]
    fn cumulative_reports_do_not_count_finished_nodes_twice() {
        let progress = coverage_progress_after((0, 3), (1, 3));
        assert_eq!(coverage_progress_after(progress, (2, 3)), (2, 3));
        assert_eq!(coverage_progress_after((2, 3), (0, 3)), (2, 3));
    }

    #[test]
    fn different_denominator_does_not_reset_completed_nodes() {
        assert_eq!(coverage_progress_after((3, 3), (100, 1000)), (3, 3));
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct CoverageNodeSummary {
    pub id: NodeId,
    pub name: String,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct CoverageNodeMargin {
    /// Index into [`BestUnitCoverage::nodes`], not a `NodeId`.
    pub node_index: u32,
    pub fade_margin_db: f32,
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct CoverageNodeDirectionalMargins {
    pub node_index: u32,
    /// None means that this exact directional evaluation is unavailable.
    pub tx_margin_db: Option<f32>,
    pub rx_margin_db: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TargetPointMargin {
    pub target_index: usize,
    pub fade_margin_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downlink_margin_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uplink_margin_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noise_floor_dbm: Option<f64>,
    pub distance_m: f64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TargetPointsCalculation {
    pub mode: crate::engine::site_assumptions::TargetScoringMode,
    #[serde(default)]
    pub direction: crate::engine::site_assumptions::SiteTargetDirection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_fade_margin_db: Option<f64>,
    pub targets: Vec<TargetPointMargin>,
    pub raw_score: f64,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct SiteExplanation {
    /// Actual weighted terms captured by the scoring worker. Older imports
    /// cannot recover these from their unweighted grade counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calculation: Option<SiteScoreCalculation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_points: Option<TargetPointsCalculation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diversity: Option<SiteDiversityCalculation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluated_origin: Option<crate::engine::site_assumptions::EvaluatedSiteOrigin>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SiteFinderResult {
    /// Explanations stay outside the hot geometry/score rows. Flattening keeps
    /// the established export format, including full f64 calculation precision.
    #[serde(flatten)]
    pub explanation: std::sync::Arc<SiteExplanation>,
    pub lat: f64,
    pub lon: f64,
    /// Display score: `base_score` with cluster suppression applied.
    pub score: f32,
    /// Raw score from the scan, before cluster suppression. Kept so the
    /// cluster slider can re-suppress without rescanning.
    #[serde(default)]
    pub base_score: f32,
    pub count_good: u32,
    pub count_fair: u32,
    pub count_marg: u32,
    pub count_none: u32,
    #[serde(default)]
    pub count_unavailable: u32,
    pub resolution_m: f64,
}

impl std::ops::Deref for SiteFinderResult {
    type Target = SiteExplanation;
    fn deref(&self) -> &Self::Target {
        &self.explanation
    }
}

impl std::ops::DerefMut for SiteFinderResult {
    fn deref_mut(&mut self) -> &mut Self::Target {
        std::sync::Arc::make_mut(&mut self.explanation)
    }
}

impl SiteFinderResult {
    /// Stable across chunk publications, score changes and JSON round trips.
    pub fn candidate_key(&self) -> (u64, u64, u64) {
        (
            self.lat.to_bits(),
            self.lon.to_bits(),
            self.resolution_m.to_bits(),
        )
    }
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct SiteScoreCalculation {
    /// Sums of water/shore weights in good, fair, and marginal grades.
    pub weighted_samples: [f64; 3],
    /// Area-weighted population sums, when that data was actually available.
    pub population: Option<[f64; 3]>,
    pub noise_floor_min_dbm: Option<f64>,
    pub noise_floor_max_dbm: Option<f64>,
}

impl SiteScoreCalculation {
    /// Area score: good + 0.5 * fair + 0.1 * marginal weighted samples, minus 0.1 per
    /// unserved sample. Comparable only within one scan.
    pub fn geographic_score(self, unserved: u32) -> f64 {
        self.weighted_samples[0] + 0.5 * self.weighted_samples[1] + 0.1 * self.weighted_samples[2]
            - 0.1 * f64::from(unserved)
    }

    /// The pre-suppression score (`SiteFinderResult::base_score`). When population data was
    /// available it uses the same 1 / 0.5 / 0.1 grade weights on population, with the
    /// geographic score at 0.001 as a tie-breaker between equally populated sites.
    pub fn raw_score(self, unserved: u32) -> f64 {
        let geographic = self.geographic_score(unserved);
        self.population.map_or(geographic, |population| {
            population[0] + 0.5 * population[1] + 0.1 * population[2] + 0.001 * geographic
        })
    }
}

/// The strongest better neighbor and the exact factor used in live ranking.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct SiteDiversityCalculation {
    pub radius: u32,
    pub jealousy: f32,
    pub neighbor_score: f32,
    pub neighbor_hex: [i32; 2],
    pub distance: u32,
    pub falloff: f32,
    pub contrast: f32,
    pub factor: f32,
}

/// One message from a running site scan to its consumer.
///
/// Intermediate updates carry newly scored `results`; the finishing update (`is_finished`)
/// carries the final set, as `snapshot` for the desktop and as `results` for headless callers.
pub struct SiteFinderUpdate {
    /// Complete immutable desktop view, assembled on the scoring worker.
    /// Publishing it replaces an Arc rather than appending/reallocating on UI.
    pub snapshot: Option<std::sync::Arc<crate::site_results::SiteResults>>,
    pub refinement_seeds: Vec<SiteFinderResult>,
    pub assumptions: Option<crate::engine::site_assumptions::SiteScanAssumptions>,
    pub results: Vec<SiteFinderResult>,
    pub evaluated_cells: usize,
    pub total_cells: usize,
    pub is_finished: bool,
    pub phase: Option<SiteFinderPhase>,
}

/// Where a site scan is, for a status line. `Failed` ends the scan; results gathered before
/// it remain usable.
pub enum SiteFinderPhase {
    LocatingCandidates,
    WaitingForTerrain(crate::engine::terrain::TerrainRequestEstimate),
    Evaluating(std::time::Instant),
    Failed(String),
}
