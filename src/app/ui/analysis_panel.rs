//! The `Analysis` menu's window: parameters, background execution, and results.
//!
//! Every analysis runs on a worker thread against an immutable
//! [`NetworkSnapshot`](crate::analysis::snapshot::NetworkSnapshot), even the graph-only ones that finish in microseconds at
//! 150 nodes. That is deliberate: it means one code path carries progress,
//! cancellation, and staleness for all of them, and no analysis can ever block
//! the egui update loop as the heavier phases land.

mod alternatives;
mod areas;
mod comparison;
mod field;
mod jobs;
mod menu;
mod parameters;
mod readiness;
mod reports;
mod results;
mod route_plan;
mod routes;
mod sensitivity;
#[cfg(test)]
mod tests;
mod window;

pub(crate) use results::analysis_result_page;

use crate::analysis::assumptions::{AnalysisProfile, CandidateWeights, DirectedLinkAssumption};
use crate::analysis::builder::{SnapshotOptions, margin_policy};
use crate::analysis::candidates::CandidateEvaluation;
use crate::analysis::connectivity::BackboneConnectivityResult;
use crate::analysis::disjoint::{DisjointMode, IndependentRouteResult};
use crate::analysis::facilities::Facility;
use crate::analysis::jobs::CancellationToken;
use crate::analysis::resilience::ResilienceResult;
use crate::analysis::routing::{RouteObjective, RouteResult, WeakestLinkResult};
use crate::analysis::service::ServiceImpactSummary;
use crate::analysis::snapshot::{LinkPolicy, NodeIx};
use crate::analysis::sweep::{NMinusOneResult, ServiceDirection};
use crate::analysis::throughput::ThroughputResult;
use crate::analysis::warnings::AnalysisWarning;
use crate::graph::models::NodeId;
use parameters::default_phy_rate_kbps;
use results::analysis_page_range;
use std::sync::mpsc::Receiver;
use std::time::Instant;

/// Which analysis a run is producing. Also names the result panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnalysisKindUi {
    RepeaterConflicts,
    RadioCheck,
    BackboneConnectivity,
    CriticalNodes,
    NMinusOneSweep,
    GroupOutage,
    CompareBuilds,
    BestRoute,
    BestPaths,
    IndependentRoutes,
    Throughput,
    NodeFailure,
    PopulationService,
    ServiceArea,
    RouteCoverage,
    FacilityService,
    RankCandidates,
}

impl AnalysisKindUi {
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::RepeaterConflicts => "Repeater Conflicts (experimental)",
            Self::RadioCheck => "Radio Checks (experimental)",
            Self::BackboneConnectivity => "Backbone Connectivity",
            Self::CriticalNodes => "Critical Nodes / Articulation Points",
            Self::NMinusOneSweep => "Single-Node Failure Sweep (N-1, experimental)",
            Self::CompareBuilds => "Compare Builds (experimental)",
            Self::GroupOutage => "Shared Dependency Outages (experimental)",
            Self::BestRoute => "Best Route",
            Self::BestPaths => "Best 5 Routes",
            Self::IndependentRoutes => "Independent Routes",
            Self::Throughput => "End-to-End Throughput",
            Self::NodeFailure => "Selected Node Failure (experimental)",
            Self::PopulationService => "Population Service",
            Self::ServiceArea => "Polygon Service Area",
            Self::RouteCoverage => "Route Coverage (experimental)",
            Self::FacilityService => "Critical Facility Service",
            Self::RankCandidates => crate::analysis::candidates::LEGACY_RANKING_LABEL,
        }
    }

    /// Results only Experimental mode can produce or show.
    fn is_experimental(self) -> bool {
        matches!(
            self,
            Self::RepeaterConflicts
                | Self::CompareBuilds
                | Self::RouteCoverage
                | Self::RadioCheck
                | Self::NMinusOneSweep
                | Self::GroupOutage
                | Self::NodeFailure
        )
    }

    /// Whether the command reads the coverage raster. Building that index is
    /// `O(cells)`, so the graph-only commands must not pay for it.
    fn needs_coverage(self) -> bool {
        matches!(
            self,
            Self::PopulationService
                | Self::ServiceArea
                | Self::RouteCoverage
                | Self::FacilityService
                | Self::RankCandidates
                | Self::NMinusOneSweep
                | Self::GroupOutage
                | Self::CompareBuilds
        )
    }

    /// Whether the command acts on exactly one selected node.
    fn needs_single_node(self) -> bool {
        matches!(
            self,
            Self::NodeFailure | Self::PopulationService | Self::FacilityService
        )
    }

    /// Whether the command needs a source and destination node.
    fn needs_pair(self) -> bool {
        matches!(
            self,
            Self::BestRoute | Self::BestPaths | Self::IndependentRoutes | Self::Throughput
        )
    }
}

/// A finished route, with the bottleneck and throughput work that always
/// accompanies it, so one `Best Route` run answers the best route, its weakest link and its
/// end-to-end throughput.
pub(crate) struct RouteOutcome {
    pub route: RouteResult,
    pub weakest: WeakestLinkResult,
    pub throughput: ThroughputResult,
}

/// The effect of removing one node, composed from the sweep primitives.
pub(crate) struct FailureOutcome {
    pub failed_node: NodeIx,
    pub newly_disconnected: Vec<NodeIx>,
    pub baseline_connected: usize,
    pub surviving_connected: usize,
    pub components_before: usize,
    pub components_after: usize,
    pub largest_component_after: usize,
    pub backbone_remaining: usize,
}

/// Whole-result directional totals prepared on the analysis worker.
pub(crate) struct ConnectivityDisplay {
    raw: BackboneConnectivityResult,
    disconnected: [usize; 3],
}

impl ConnectivityDisplay {
    fn prepare(raw: BackboneConnectivityResult) -> Self {
        let mut disconnected = [0; 3];
        for status in &raw.statuses {
            disconnected[0] += usize::from(!status.downlink_reachable);
            disconnected[1] += usize::from(!status.uplink_reachable);
            disconnected[2] += usize::from(!status.two_way_reachable);
        }
        Self { raw, disconnected }
    }

    fn disconnected_count(&self, direction: ServiceDirection) -> usize {
        self.disconnected[match direction {
            ServiceDirection::Downlink => 0,
            ServiceDirection::Uplink => 1,
            ServiceDirection::TwoWay => 2,
        }]
    }
}

impl std::ops::Deref for ConnectivityDisplay {
    type Target = BackboneConnectivityResult;
    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

/// Display-only metadata; the analysis model and CSV retain failed-node order.
pub(crate) struct SweepDisplay {
    raw: NMinusOneResult,
    order: Vec<usize>,
    worst: Option<usize>,
    has_demand: bool,
}

impl SweepDisplay {
    fn prepare(raw: NMinusOneResult) -> Self {
        let mut order: Vec<_> = (0..raw.rows.len()).collect();
        order.sort_unstable_by(|&a, &b| {
            raw.rows[b]
                .severity
                .total_cmp(&raw.rows[a].severity)
                .then_with(|| raw.rows[a].failed_node.cmp(&raw.rows[b].failed_node))
        });
        let worst = order.first().copied();
        let has_demand = raw.rows.iter().any(|row| {
            row.service.study_cells.is_some()
                || row.coverage_cells_lost.is_some()
                || row.population_lost.is_some()
        });
        Self {
            order,
            worst,
            has_demand,
            raw,
        }
    }

    fn page_range(&self, page: usize) -> std::ops::Range<usize> {
        analysis_page_range(self.order.len(), page)
    }
}

impl std::ops::Deref for SweepDisplay {
    type Target = NMinusOneResult;
    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

/// The result payload for each analysis kind; boxed where large so the enum stays small.
pub(crate) enum AnalysisOutcome {
    Repeaters(Box<crate::analysis::repeater_conflicts::Conflicts>),
    Radio(Box<crate::analysis::radio_check::RadioCheck>),
    Connectivity(Box<ConnectivityDisplay>),
    Critical(Box<ResilienceResult>),
    Sweep(Box<SweepDisplay>),
    Builds(Box<comparison::Display>),
    Outages(Box<crate::analysis::group_outage::OutageReport>),
    Area(Box<crate::analysis::areas::AreaStudy>),
    RouteCoverage(Box<crate::analysis::routes::RouteStudy>),
    Route(Box<RouteOutcome>),
    Routes(Vec<RouteResult>),
    Independent(Box<IndependentRouteResult>),
    Failure(Box<FailureOutcome>),
    Service(Box<ServiceImpactSummary>),
    Candidates(Vec<CandidateEvaluation>),
}

#[derive(serde::Serialize)]
struct RouteEndpoints {
    source_id: NodeId,
    source_name: String,
    destination_id: NodeId,
    destination_name: String,
}

impl RouteEndpoints {
    fn label(&self) -> String {
        format!("{} → {}", self.source_name, self.destination_name)
    }
}

/// Sent from the worker thread to the UI over `AnalysisUiState::rx` and drained by
/// `poll_analysis`. `Done` carries everything the result view needs so the UI never has to read
/// the live mesh to render it.
enum AnalysisMessage {
    Progress {
        phase: &'static str,
        completed: u64,
        total: Option<u64>,
    },
    Done {
        outcome: Box<AnalysisOutcome>,
        names: Vec<String>,
        route_endpoints: Option<RouteEndpoints>,
        warnings: Vec<AnalysisWarning>,
        duration_ms: u128,
        csv: std::sync::Arc<String>,
        json: std::sync::Arc<String>,
    },
    Failed(String),
}

/// Everything the Analysis window owns. Held as a single field on
/// [`RidgeCastApp`](crate::app::RidgeCastApp) so this feature adds one line to the app struct.
pub(crate) struct AnalysisUiState {
    area_layer: Option<String>,
    study_line: Option<(String, usize)>,
    pub(super) route_plan: route_plan::RoutePlan,
    route_catalog: routes::Eligibility,
    route_focus: Option<usize>,
    area_catalog: areas::AreaCatalog,
    pending_area: Option<Box<jobs::AreaKey>>,
    outcome_area: Option<Box<jobs::AreaKey>>,
    outage: parameters::OutageControls,
    builds: comparison::Controls,
    alternatives: alternatives::Controls,
    field: field::Controls,
    restored_profile: Option<AnalysisProfile>,
    repeater_fallback_km: f64,
    pub latency_ms_per_hop: Option<f32>,
    profile_name: String,
    candidate_weights: CandidateWeights,
    candidate_route_source: Option<crate::graph::models::NodeId>,
    candidate_route_destination: Option<crate::graph::models::NodeId>,
    editing_inputs: bool,
    link_inputs_json: std::sync::Arc<String>,
    facility_inputs_json: std::sync::Arc<String>,
    input_import_rx: Option<Receiver<AuthoredInputsMessage>>,
    input_import_cancel: Option<CancellationToken>,
    clipboard_rx: Option<Receiver<Result<(), String>>>,
    outcome_csv: std::sync::Arc<String>,
    outcome_json: std::sync::Arc<String>,
    pending_profile: Option<AnalysisProfile>,
    outcome_profile: Option<AnalysisProfile>,
    pending_propagation: Option<crate::engine::propagation::PropagationSettings>,
    pending_land_cover: Option<crate::engine::landcover::LandCoverConfig>,
    outcome_propagation: Option<crate::engine::propagation::PropagationSettings>,
    outcome_land_cover: Option<crate::engine::landcover::LandCoverConfig>,
    pub show_window: bool,
    pub show_best_paths_dialog: bool,

    // --- Parameters ---
    /// Minimum fade margin a link needs before analysis will route over it.
    pub minimum_margin_db: f64,
    pub direction: ServiceDirection,
    route_swap: Option<(u64, (NodeId, NodeId))>,
    pub objective: RouteObjective,
    pub disjoint_mode: DisjointMode,
    /// Assumed PHY payload rate in kbit/s. Zero means "unknown", which makes
    /// every throughput figure report Not available instead of a made-up number.
    pub phy_rate_kbps: f64,
    pub exact_contention: bool,
    pub sweep_articulation_only: bool,

    // --- Run state ---
    rx: Option<Receiver<AnalysisMessage>>,
    cancel: Option<CancellationToken>,
    pub running: Option<AnalysisKindUi>,
    progress: Option<(&'static str, u64, Option<u64>)>,
    started_at: Option<Instant>,

    // --- Last result ---
    pub outcome: Option<AnalysisOutcome>,
    pub outcome_kind: Option<AnalysisKindUi>,
    /// Names arrive with the successful worker result, so a failed run cannot
    /// leave the previous result rendered against another snapshot's names.
    outcome_names: Vec<String>,
    outcome_route_endpoints: Option<RouteEndpoints>,
    outcome_direction: ServiceDirection,
    pending_direction: ServiceDirection,
    /// Fingerprint and policy text are held pending for the same reason as the
    /// names: a run that fails must not relabel the result still on screen with
    /// its own assumptions, nor clear that result's stale badge.
    outcome_fingerprint: u64,
    pending_fingerprint: u64,
    outcome_coverage_version: Option<(bool, u64)>,
    pending_coverage_version: Option<(bool, u64)>,
    repair: jobs::ServiceRepair,
    outcome_duration_ms: u128,
    outcome_policy: String,
    pending_policy: String,
    warnings: Vec<AnalysisWarning>,
    error: Option<String>,
}

impl Default for AnalysisUiState {
    fn default() -> Self {
        Self {
            restored_profile: None,
            outage: Default::default(),
            builds: Default::default(),
            alternatives: Default::default(),
            field: Default::default(),
            area_layer: None,
            study_line: None,
            route_plan: Default::default(),
            route_catalog: Default::default(),
            route_focus: None,
            area_catalog: Default::default(),
            pending_area: None,
            outcome_area: None,
            repeater_fallback_km: 50.,
            latency_ms_per_hop: None,
            profile_name: "Network assumptions".into(),
            candidate_weights: CandidateWeights::default(),
            candidate_route_source: None,
            candidate_route_destination: None,
            editing_inputs: false,
            link_inputs_json: Default::default(),
            facility_inputs_json: Default::default(),
            input_import_rx: None,
            input_import_cancel: None,
            clipboard_rx: None,
            outcome_csv: Default::default(),
            outcome_json: Default::default(),
            pending_profile: None,
            outcome_profile: None,
            pending_propagation: None,
            pending_land_cover: None,
            outcome_propagation: None,
            outcome_land_cover: None,
            show_window: false,
            show_best_paths_dialog: false,
            minimum_margin_db: 0.0,
            direction: ServiceDirection::TwoWay,
            route_swap: None,
            objective: RouteObjective::FewestHops,
            disjoint_mode: DisjointMode::Node,
            phy_rate_kbps: default_phy_rate_kbps(),
            exact_contention: false,
            sweep_articulation_only: false,
            rx: None,
            cancel: None,
            running: None,
            progress: None,
            started_at: None,
            outcome: None,
            outcome_kind: None,
            outcome_names: Vec::new(),
            outcome_route_endpoints: None,
            outcome_direction: ServiceDirection::TwoWay,
            pending_direction: ServiceDirection::TwoWay,
            outcome_fingerprint: 0,
            pending_fingerprint: 0,
            outcome_coverage_version: None,
            pending_coverage_version: None,
            repair: Default::default(),
            outcome_duration_ms: 0,
            outcome_policy: String::new(),
            pending_policy: String::new(),
            warnings: Vec::new(),
            error: None,
        }
    }
}

impl AnalysisUiState {
    /// The link-eligibility rule derived from the minimum margin setting.
    fn policy(&self) -> LinkPolicy {
        margin_policy(self.minimum_margin_db)
    }

    /// Snapshot settings for a run. A zero PHY rate becomes `None`, which is what makes
    /// throughput report Not available rather than a number derived from zero.
    fn snapshot_options(&self, fingerprint: u64) -> SnapshotOptions {
        SnapshotOptions {
            nominal_phy_rate_bps: (self.phy_rate_kbps > 0.0)
                .then_some(self.phy_rate_kbps * 1_000.0),
            latency_ms_per_hop: self.latency_ms_per_hop,
            ..SnapshotOptions::at_revision(fingerprint)
        }
    }

    /// One-line statement of the assumptions a result was computed under, shown with it.
    fn describe_policy(&self) -> String {
        let rate = if self.phy_rate_kbps > 0.0 {
            format!("{:.2} kbit/s assumed PHY rate", self.phy_rate_kbps)
        } else {
            "no PHY rate".to_string()
        };
        format!(
            "profile {:?}: links ≥ {:.1} dB margin, {} service, {rate}, delay {}",
            self.profile_name,
            self.minimum_margin_db,
            match self.direction {
                ServiceDirection::Downlink => "downlink",
                ServiceDirection::Uplink => "uplink",
                ServiceDirection::TwoWay => "two-way",
            },
            self.latency_ms_per_hop
                .map(|delay| format!("{delay} ms/hop"))
                .unwrap_or_else(|| "per link or LoRa where available".into())
        )
    }

    /// Display name from the names captured with the shown result, not the live mesh.
    fn name_of(&self, node: NodeIx) -> &str {
        self.outcome_names
            .get(usize::from(node))
            .map(String::as_str)
            .unwrap_or("<unknown>")
    }

    /// The saved form of the current parameters. Unlike `snapshot_options`, an unknown rate is
    /// stored as `Some(0.0)` rather than `None`.
    fn profile(&self) -> AnalysisProfile {
        AnalysisProfile {
            name: self.profile_name.clone(),
            minimum_margin_db: self.minimum_margin_db,
            direction: self.direction,
            objective: self.objective,
            disjoint_mode: self.disjoint_mode,
            // 0 is the "Unknown" preset; store it as no rate, as `snapshot_options` does.
            phy_rate_bps: (self.phy_rate_kbps > 0.0).then_some(self.phy_rate_kbps * 1000.0),
            latency_ms_per_hop: self.latency_ms_per_hop,
            exact_contention: self.exact_contention,
            sweep_articulation_only: self.sweep_articulation_only,
            candidate_weights: self.candidate_weights,
            ..Default::default()
        }
    }
}

/// Result of the background work on user-authored link/facility JSON: `Editor` is text to load
/// into the editor, `Applied` is validated data to install on the mesh.
enum AuthoredInputsReply {
    Editor {
        links: std::sync::Arc<String>,
        facilities: std::sync::Arc<String>,
    },
    Applied {
        links: std::sync::Arc<Vec<DirectedLinkAssumption>>,
        facilities: Option<std::sync::Arc<Vec<Facility>>>,
    },
}
/// Largest analysis input JSON (links or facilities) the panel will read or edit.
const MAX_ANALYSIS_JSON_BYTES: usize = 16 * 1024 * 1024;

/// `(network document epoch, revision, reply)`; `poll_analysis` discards the reply if the
/// document has moved on since the work was requested.
type AuthoredInputsMessage = (u64, u64, Result<AuthoredInputsReply, String>);
