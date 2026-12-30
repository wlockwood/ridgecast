//! Network-level analysis: reachability, critical sites, routes and resilience.
//!
//! The analyses themselves live in [`crate::analysis`], which is already free of
//! any user-interface concern. This module supplies the two things an automated
//! caller needs on top:
//!
//! - **Names instead of indices.** A snapshot addresses nodes by position in its
//!   own arrays. A bare `NodeIx` of `7` is meaningless to a caller, so every
//!   result here is translated back to node IDs and display names.
//! - **A refusal when the inputs are not there.** Every analysis needs calculated
//!   links, and most need at least one backbone hub. Running one on a network
//!   without them produces a confident-looking empty answer, so this reports the
//!   missing precondition instead.

use super::session::Session;
use crate::analysis::builder::{SnapshotOptions, build_snapshot_cancellable, margin_policy};
use crate::analysis::jobs::CancellationToken;
use crate::analysis::readiness::{self, AnalysisNeed};
use crate::analysis::routing::{RouteObjective, RouteRequest, RouteResult};
use crate::analysis::snapshot::{LinkPolicy, NetworkSnapshot, NodeIx};
use crate::analysis::{
    assumptions::AnalysisProfile, disjoint::DisjointMode, sweep::ServiceDirection,
};
use crate::graph::models::NodeId;

/// Which analysis to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisKind {
    /// Which nodes can reach a backbone hub, and how far away it is.
    BackboneConnectivity,
    /// Nodes whose loss would split the network.
    CriticalNodes,
    /// Links whose loss alone would split the network.
    CriticalLinks,
    /// The single best route between two nodes.
    BestRoute,
    /// Routes between two nodes that share no node, so one failure cannot take
    /// both.
    IndependentRoutes,
    /// What losing one named node would do.
    NodeFailure,
    /// Every node's failure in turn, ranked by impact. Slow.
    FullNMinusOne,
    /// One row per named dependency or one incident covering their union.
    GroupOutage,
    /// Compare the empty build and all singles and pairs on the same full solve.
    CompareBuilds,
    /// End-to-end throughput along a route, accounting for contention.
    Throughput,
    /// Which facilities in the authored inventory stay served by the backbone, optionally with
    /// one named node failed.
    FacilityService,
    /// Scores proposed new sites (`candidate_ids`) by what adding them would improve.
    RankCandidates,
}

impl AnalysisKind {
    pub const ALL: [Self; 12] = [
        Self::CompareBuilds,
        Self::GroupOutage,
        Self::FacilityService,
        Self::RankCandidates,
        Self::BackboneConnectivity,
        Self::CriticalNodes,
        Self::CriticalLinks,
        Self::BestRoute,
        Self::IndependentRoutes,
        Self::NodeFailure,
        Self::FullNMinusOne,
        Self::Throughput,
    ];

    pub fn slug(self) -> &'static str {
        match self {
            Self::BackboneConnectivity => "backbone_connectivity",
            Self::CriticalNodes => "critical_nodes",
            Self::CriticalLinks => "critical_links",
            Self::BestRoute => "best_route",
            Self::IndependentRoutes => "independent_routes",
            Self::NodeFailure => "node_failure",
            Self::FullNMinusOne => "full_n_minus_one",
            Self::GroupOutage => "group_outage",
            Self::CompareBuilds => "compare_builds",
            Self::Throughput => "throughput",
            Self::FacilityService => "facility_service",
            Self::RankCandidates => "rank_candidates",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.slug() == slug.trim().to_ascii_lowercase())
    }

    /// Whether this analysis needs at least one node marked as a backbone hub.
    ///
    /// Reachability is defined relative to the backbone, so without a hub the
    /// question has no answer rather than a trivial one.
    pub fn needs_backbone(self) -> bool {
        matches!(
            self,
            Self::BackboneConnectivity
                | Self::FacilityService
                | Self::RankCandidates
                | Self::CriticalNodes
                | Self::CriticalLinks
                | Self::NodeFailure
                | Self::FullNMinusOne
                | Self::GroupOutage
                | Self::CompareBuilds
        )
    }

    /// Whether this analysis needs a source and a destination.
    pub fn needs_endpoints(self) -> bool {
        matches!(
            self,
            Self::BestRoute | Self::IndependentRoutes | Self::Throughput
        )
    }

    /// Whether coverage improves this analysis when supplied.
    ///
    /// The sweep ranks failures by how many nodes they strand whether or not
    /// coverage is given; with it, each row also reports the population and cells
    /// that lose service, which is usually the number people actually care about.
    pub fn uses_coverage(self) -> bool {
        matches!(
            self,
            Self::FullNMinusOne
                | Self::RankCandidates
                | Self::FacilityService
                | Self::GroupOutage
                | Self::CompareBuilds
        )
    }

    /// Whether this analysis is slow enough to be worth running as a job.
    ///
    /// The sweep re-runs reachability once per candidate failure, so it scales
    /// with the node count and can take minutes on a real network.
    pub fn is_slow(self) -> bool {
        matches!(
            self,
            Self::FullNMinusOne
                | Self::FacilityService
                | Self::RankCandidates
                | Self::GroupOutage
                | Self::CompareBuilds
        )
    }
}

/// What to optimise a route for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteGoal {
    FewestHops,
    LowestAirtime,
    Hybrid,
    HighestReliability,
    /// The route whose weakest hop is strongest, which is usually what "most
    /// robust" means in practice.
    StrongestWeakestHop,
    LowestLatency,
}

impl RouteGoal {
    pub const ALL: [Self; 6] = [
        Self::FewestHops,
        Self::LowestAirtime,
        Self::Hybrid,
        Self::HighestReliability,
        Self::StrongestWeakestHop,
        Self::LowestLatency,
    ];

    pub fn slug(self) -> &'static str {
        match self {
            Self::FewestHops => "fewest_hops",
            Self::LowestAirtime => "lowest_airtime",
            Self::Hybrid => "hybrid",
            Self::HighestReliability => "highest_reliability",
            Self::StrongestWeakestHop => "strongest_weakest_hop",
            Self::LowestLatency => "lowest_latency",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|goal| goal.slug() == slug.trim().to_ascii_lowercase())
    }

    fn objective(self) -> RouteObjective {
        match self {
            Self::FewestHops => RouteObjective::FewestHops,
            Self::LowestAirtime => RouteObjective::LowestAirtime,
            Self::Hybrid => RouteObjective::Hybrid,
            Self::HighestReliability => RouteObjective::HighestReliability,
            Self::StrongestWeakestHop => RouteObjective::HighestBottleneckMargin,
            Self::LowestLatency => RouteObjective::LowestLatency,
        }
    }
}

/// What an analysis was asked to do.
#[derive(Clone)]
pub struct AnalysisRequest {
    pub builds: crate::analysis::build_options::BuildSettings,
    pub placement: crate::engine::site_finder::constraints::PlacementInput,
    pub risk_groups: Vec<String>,
    pub joint_outage: bool,
    pub candidate_ids: Vec<NodeId>,
    pub overrides: AnalysisOverrides,
    pub disjoint_mode: DisjointMode,
    pub ignore_endpoint_risk: bool,
    pub risk_pool_cap: usize,
    pub latency_ms_per_hop: Option<f32>,
    pub direction: ServiceDirection,
    pub exact_contention: bool,
    pub sweep_articulation_only: bool,
    pub kind: AnalysisKind,
    /// Fade margin a link must have to count as usable. The single most
    /// consequential parameter: raising it prunes marginal links and can split a
    /// network that looked connected.
    pub minimum_margin_db: f64,
    pub source: Option<NodeId>,
    pub destination: Option<NodeId>,
    /// The node whose failure to simulate.
    pub failed_node: Option<NodeId>,
    pub route_goal: RouteGoal,
    /// How many independent routes to look for.
    pub route_limit: usize,
    /// Nominal PHY rate in bits per second, for the throughput model. Without it
    /// airtime and goodput report unavailable rather than zero.
    pub phy_rate_bps: Option<f64>,
    /// Coverage to measure service loss against, for the sweep.
    pub coverage: Option<std::sync::Arc<super::artifacts::CoverageArtifact>>,
    /// Population data to price that service loss in people.
    ///
    /// Must be the engine's own manager, which has tiles loaded. A freshly
    /// constructed `PopulationManager` starts with an empty tile list and never
    /// fetches on the summing path, so it answers 0 for everywhere on earth —
    /// which is far worse than answering nothing, because 0 reads as a measured
    /// result. Leaving this `None` reports `population_lost: None` instead,
    /// which is the truth when nobody has been counted.
    pub population: Option<std::sync::Arc<crate::engine::population::PopulationManager>>,
}

/// Explicit options win over a saved profile even when their value is zero or unknown.
///
/// `Some(None)` on `phy_rate_bps` / `latency_ms_per_hop` means "explicitly unset", which is
/// different from `None` ("no override, fall back to the profile").
#[derive(Clone, Debug, Default)]
pub struct AnalysisOverrides {
    pub minimum_margin_db: Option<f64>,
    pub route_goal: Option<RouteGoal>,
    pub disjoint_mode: Option<DisjointMode>,
    pub phy_rate_bps: Option<Option<f64>>,
    pub latency_ms_per_hop: Option<Option<f32>>,
    pub direction: Option<ServiceDirection>,
    pub exact_contention: Option<bool>,
    pub sweep_articulation_only: Option<bool>,
}

// Hand-written because `PopulationManager` is not `Debug`, and printing a tile
// cache would be noise anyway: whether one is attached is the part that explains
// a `population_lost` of `None`.
impl std::fmt::Debug for AnalysisRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AnalysisRequest")
            .field("kind", &self.kind)
            .field("minimum_margin_db", &self.minimum_margin_db)
            .field("source", &self.source)
            .field("destination", &self.destination)
            .field("failed_node", &self.failed_node)
            .field("route_goal", &self.route_goal)
            .field("route_limit", &self.route_limit)
            .field("phy_rate_bps", &self.phy_rate_bps)
            .field("coverage", &self.coverage.is_some())
            .field("population", &self.population.is_some())
            .finish()
    }
}

impl AnalysisRequest {
    fn need(&self, session: &Session) -> AnalysisNeed<'_> {
        let candidates = self.kind == AnalysisKind::RankCandidates;
        let failure = self.kind == AnalysisKind::NodeFailure;
        let facilities = self.kind == AnalysisKind::FacilityService;
        AnalysisNeed {
            backbone: self.kind.needs_backbone()
                && (self.kind != AnalysisKind::CompareBuilds
                    || self.builds.service
                        == crate::analysis::assumptions::ServiceObjective::HubConnected),
            require_target: failure,
            target: self.failed_node.filter(|_| failure || facilities),
            candidates: candidates.then_some(&self.candidate_ids),
            require_route: self.kind.needs_endpoints(),
            route: if self.kind.needs_endpoints() || candidates {
                (self.source, self.destination)
            } else {
                (None, None)
            },
            service: self.kind.uses_coverage() && (!facilities || self.failed_node.is_some()),
            facilities: (facilities
                || candidates
                || matches!(
                    self.kind,
                    AnalysisKind::GroupOutage | AnalysisKind::CompareBuilds
                ))
            .then_some(session.mesh.config.facilities.is_some()),
            coverage: None,
        }
    }

    /// Check stable IDs before allocating a frozen job. The worker repeats
    /// these checks on the actual, potentially truncated graph.
    pub fn preflight(&self, session: &Session) -> Result<(), String> {
        self.validate_study_selection(session, &CancellationToken::new())?;
        readiness::preflight(&session.mesh, &self.need(session))
            .map_err(|issues| readiness::describe(&issues))
    }

    fn validate_study_selection(
        &self,
        session: &Session,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        if self.kind == AnalysisKind::CompareBuilds {
            self.builds
                .preflight(&session.mesh, &self.candidate_ids)
                .map_err(|e| e.to_string())?;
        } else if self.placement.settings().active() {
            return Err("Placement settings require compare_builds.".into());
        }
        if self.kind == AnalysisKind::GroupOutage {
            crate::analysis::group_outage::validate_selection(&self.risk_groups)
                .map_err(|e| e.to_string())?;
            crate::analysis::group_outage::validate_assignments(&session.mesh, cancel)
                .map_err(|e| e.to_string())?;
        } else if self.joint_outage || !self.risk_groups.is_empty() {
            return Err("Risk groups require group_outage.".into());
        }
        Ok(())
    }

    pub fn new(kind: AnalysisKind) -> Self {
        Self {
            builds: Default::default(),
            placement: Default::default(),
            candidate_ids: Vec::new(),
            risk_groups: Vec::new(),
            joint_outage: false,
            overrides: AnalysisOverrides::default(),
            disjoint_mode: DisjointMode::Node,
            ignore_endpoint_risk: true,
            risk_pool_cap: 64,
            latency_ms_per_hop: None,
            direction: ServiceDirection::TwoWay,
            exact_contention: false,
            sweep_articulation_only: false,
            kind,
            minimum_margin_db: 0.0,
            source: None,
            destination: None,
            failed_node: None,
            route_goal: RouteGoal::FewestHops,
            route_limit: 3,
            phy_rate_bps: None,
            coverage: None,
            population: None,
        }
    }
}

/// One node, named rather than indexed.
#[derive(Clone, Debug, serde::Serialize)]
pub struct NamedNode {
    pub node_id: NodeId,
    pub name: String,
}

/// How one node relates to the backbone.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ConnectivityStatus {
    #[serde(flatten)]
    pub node: NamedNode,
    /// Reachable from a hub, so it can receive.
    pub downlink_reachable: bool,
    /// Can reach a hub, so it can send.
    pub uplink_reachable: bool,
    /// Both, which is the only state that means "connected" in practice.
    pub two_way_reachable: bool,
    pub hops_to_backbone: Option<u16>,
    pub nearest_backbone: Option<NamedNode>,
}

/// A node whose loss would split the network.
#[derive(Clone, Debug, serde::Serialize)]
pub struct CriticalNode {
    #[serde(flatten)]
    pub node: NamedNode,
    /// Nodes that would lose backbone service.
    pub newly_disconnected_nodes: usize,
    /// Fragments the network would break into.
    pub components_created: usize,
    pub impact_score: usize,
}

/// A link whose loss alone would split the network.
#[derive(Clone, Debug, serde::Serialize)]
pub struct CriticalLink {
    pub from: NamedNode,
    pub to: NamedNode,
    /// Fade margin in dB. A bridge that is also marginal is doubly a problem:
    /// it is the only path *and* the one most likely to fail.
    pub fade_margin_db: f32,
}

/// One route, as a sequence of named nodes.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Route {
    pub hops: Vec<NamedNode>,
    pub hop_count: u16,
    /// Fade margin of the weakest link on the route, which limits it.
    pub weakest_hop_margin_db: Option<f32>,
    /// Which hop that is. A margin with no hop attached cannot be acted on.
    pub weakest_hop: Option<String>,
    /// Probability every hop succeeds, when the model can say.
    pub expected_reliability: Option<f64>,
    pub total_latency_ms: Option<f64>,
}

/// What an analysis produced.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AnalysisOutcome {
    CompareBuilds {
        report: Box<crate::analysis::build_options::ComparisonTable>,
    },
    GroupOutage {
        report: Box<crate::analysis::group_outage::OutageReport>,
    },
    FacilityService {
        service: Box<crate::analysis::service::ServiceTotals>,
        failed_node: Option<NamedNode>,
        /// None is an absent inventory; [] is a supplied empty inventory.
        facilities: Option<Vec<crate::analysis::facilities::FacilityStatus>>,
        facilities_lost: Vec<String>,
        /// Name table for every network node, so the `NodeIx` values in each facility's
        /// `baseline_serving_sites` / `surviving_serving_sites` can be read as names.
        serving_site_names: Vec<NamedNode>,
    },
    RankCandidates {
        candidates: Vec<crate::analysis::candidates::CandidateEvaluation>,
    },
    BackboneConnectivity {
        all_connected: bool,
        backbone_components: usize,
        /// Nodes with no two-way path to a hub, which is the actionable part.
        unreachable: Vec<ConnectivityStatus>,
        statuses: Vec<ConnectivityStatus>,
    },
    CriticalNodes {
        /// Highest impact first.
        critical_nodes: Vec<CriticalNode>,
        /// Links whose loss alone would split the network. Use `critical_links`
        /// to see which.
        bridge_count: usize,
    },
    CriticalLinks {
        /// Links whose loss alone would split the network, weakest first: a
        /// bridge that is also marginal is the one to reinforce.
        critical_links: Vec<CriticalLink>,
    },
    BestRoute {
        route: Option<Route>,
    },
    IndependentRoutes {
        mode: DisjointMode,
        max_route_count: usize,
        count_is_exact: bool,
        search_bound_reached: bool,
        truncated: bool,
        min_cut_nodes: Vec<NamedNode>,
        min_cut_links: Vec<NamedLink>,
        shared_nodes: Vec<NamedNode>,
        shared_risk_groups: Vec<String>,
        ignore_endpoint_risk: bool,
        risk_pool_cap: usize,
        warnings: Vec<String>,
        /// Routes sharing no intermediate node.
        routes: Vec<Route>,
        /// How many were asked for.
        requested: usize,
    },
    NodeFailure {
        failed_node: NamedNode,
        newly_disconnected: Vec<NamedNode>,
    },
    FullNMinusOne {
        /// Highest impact first.
        rows: Vec<FailureImpact>,
        /// Nodes the sweep covered.
        scope_size: usize,
        /// The sweep stopped early; the rows are what it managed.
        canceled: bool,
        /// Whether service loss was measured, which needs coverage.
        measured_service_loss: bool,
    },
    Throughput {
        route: Option<Route>,
        /// The estimate for the chosen model, or `None` when an input it needs is
        /// unavailable. Never zero standing in for unknown.
        estimated_bps: Option<f64>,
        /// Optimistic: the single slowest hop, ignoring contention.
        bottleneck_bps: Option<f64>,
        /// Conservative: every hop transmitting in turn.
        serial_bps: Option<f64>,
        /// The hop that limits the bottleneck bound.
        limiting_hop: Option<String>,
    },
}

/// What losing one node would cost.
#[derive(Clone, Debug, serde::Serialize)]
pub struct FailureImpact {
    pub service: crate::analysis::service::ServiceTotals,
    #[serde(flatten)]
    pub node: NamedNode,
    /// Nodes that lose backbone service purely because of this failure.
    pub newly_disconnected: usize,
    pub largest_component_after: usize,
    pub components_after: usize,
    /// Ranking score. Exists to give the table a default order, nothing more.
    pub severity: f64,
    /// People who lose service, when coverage was supplied.
    pub population_lost: Option<f64>,
    pub coverage_cells_lost: Option<u64>,
}

/// An analysis result together with what it assumed.
#[derive(Clone, Debug, serde::Serialize)]
pub struct AnalysisReport {
    pub service_study: Option<readiness::ServiceStudy>,
    pub directed_link_assumptions:
        std::sync::Arc<Vec<crate::analysis::assumptions::DirectedLinkAssumption>>,
    pub resolved_profile: AnalysisProfile,
    pub analysis: &'static str,
    /// Nodes and links the snapshot actually contained.
    pub nodes_analyzed: usize,
    pub links_analyzed: usize,
    #[serde(flatten)]
    pub outcome: AnalysisOutcome,
    /// Warnings the snapshot builder raised, such as a missing PHY rate.
    pub warnings: Vec<String>,
    pub assumptions: Vec<String>,
    pub summary: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct NamedLink {
    pub from: NamedNode,
    pub to: NamedNode,
}

/// Merges the saved analysis profile and the request's explicit `overrides` into the request that
/// will actually run, and the profile that records what was used.
///
/// Precedence is overrides, then the saved profile, then the request's own fields. A request
/// field still holding its `AnalysisRequest::new` default (margin 0, fewest hops, node-disjoint,
/// two-way, no rate/latency) is treated as unset and replaced by the saved profile's value, so a
/// caller cannot ask for those defaults explicitly without using `overrides`. Errors if the
/// resulting profile is invalid or `risk_pool_cap` is outside 1..=128.
pub fn resolve_request(
    request: &AnalysisRequest,
    saved: Option<&AnalysisProfile>,
) -> Result<(AnalysisRequest, AnalysisProfile), String> {
    let mut resolved = request.clone();
    let mut profile = saved.cloned().unwrap_or_default();
    profile.validate()?;
    if saved.is_some() {
        if request.minimum_margin_db == 0.0 {
            resolved.minimum_margin_db = profile.minimum_margin_db;
        }
        if request.route_goal == RouteGoal::FewestHops {
            resolved.route_goal = match profile.objective {
                RouteObjective::HighestReliability => RouteGoal::HighestReliability,
                RouteObjective::HighestBottleneckMargin => RouteGoal::StrongestWeakestHop,
                RouteObjective::LowestLatency => RouteGoal::LowestLatency,
                RouteObjective::LowestAirtime => RouteGoal::LowestAirtime,
                RouteObjective::Hybrid => RouteGoal::Hybrid,
                RouteObjective::FewestHops => RouteGoal::FewestHops,
            };
        }
        if request.disjoint_mode == DisjointMode::Node {
            resolved.disjoint_mode = profile.disjoint_mode;
        }
        if request.phy_rate_bps.is_none() {
            resolved.phy_rate_bps = profile.phy_rate_bps;
        }
        if request.latency_ms_per_hop.is_none() {
            resolved.latency_ms_per_hop = profile.latency_ms_per_hop;
        }
        if request.direction == ServiceDirection::TwoWay {
            resolved.direction = profile.direction;
        }
        resolved.exact_contention |= profile.exact_contention;
        resolved.sweep_articulation_only |= profile.sweep_articulation_only;
    }
    let overrides = &request.overrides;
    if let Some(value) = overrides.minimum_margin_db {
        resolved.minimum_margin_db = value;
    }
    if let Some(value) = overrides.route_goal {
        resolved.route_goal = value;
    }
    if let Some(value) = overrides.disjoint_mode {
        resolved.disjoint_mode = value;
    }
    if let Some(value) = overrides.phy_rate_bps {
        resolved.phy_rate_bps = value;
    }
    if let Some(value) = overrides.latency_ms_per_hop {
        resolved.latency_ms_per_hop = value;
    }
    if let Some(value) = overrides.direction {
        resolved.direction = value;
    }
    if let Some(value) = overrides.exact_contention {
        resolved.exact_contention = value;
    }
    if let Some(value) = overrides.sweep_articulation_only {
        resolved.sweep_articulation_only = value;
    }
    profile.minimum_margin_db = resolved.minimum_margin_db;
    profile.direction = resolved.direction;
    profile.objective = resolved.route_goal.objective();
    profile.disjoint_mode = resolved.disjoint_mode;
    profile.phy_rate_bps = resolved.phy_rate_bps;
    profile.latency_ms_per_hop = resolved.latency_ms_per_hop;
    profile.exact_contention = resolved.exact_contention;
    profile.sweep_articulation_only = resolved.sweep_articulation_only;
    profile.validate()?;
    if !(1..=128).contains(&resolved.risk_pool_cap) {
        return Err("risk_pool_cap must be in 1..=128".into());
    }
    Ok((resolved, profile))
}

/// Runs one analysis against a session's current links. Synchronous and potentially slow (see
/// [`AnalysisKind::is_slow`]); call from a job or worker and poll `cancel`. Without an engine,
/// facility analyses that need RF evaluation of off-graph points will fail.
pub fn run(
    session: &Session,
    request: &AnalysisRequest,
    cancel: &CancellationToken,
) -> Result<AnalysisReport, String> {
    run_internal(
        session,
        request,
        cancel,
        None,
        #[cfg(test)]
        || {},
    )
}

/// Like [`run`], but with an engine for RF facility evaluation, coverage-binding validation, and
/// the engine's propagation settings (held fixed for the duration of the run).
pub fn run_with_engine(
    session: &Session,
    request: &AnalysisRequest,
    cancel: &CancellationToken,
    engine: &super::Engine,
) -> Result<AnalysisReport, String> {
    run_internal(
        session,
        request,
        cancel,
        Some(engine),
        #[cfg(test)]
        || {},
    )
}

fn facility_path(
    session: &Session,
    engine: &super::Engine,
    site: &crate::graph::models::ResolvedNodeProfile,
    receiver: &crate::graph::models::ResolvedNodeProfile,
    settings: Option<&super::link::LinkEvaluationSettings>,
    cancel: &CancellationToken,
) -> Result<super::link::LinkReport, String> {
    if let Some(settings) = settings {
        return super::link::evaluate_link_with_settings_cancellable(
            engine,
            site,
            receiver,
            session.mesh.frequency_mhz,
            super::link::ReferenceLevel::NoiseFloor,
            &session.mesh.config.ambient_noise,
            settings,
            &|| cancel.is_canceled(),
        );
    }
    super::link::evaluate_link(
        engine,
        site,
        receiver,
        session.mesh.frequency_mhz,
        super::link::ReferenceLevel::NoiseFloor,
        &session.mesh.config.ambient_noise,
    )
}

fn run_internal(
    session: &Session,
    request: &AnalysisRequest,
    cancel: &CancellationToken,
    engine: Option<&super::Engine>,
    #[cfg(test)] before_link_check: impl FnOnce(),
) -> Result<AnalysisReport, String> {
    use crate::analysis::comparison::ComparisonSources;
    let comparison = matches!(
        request.kind,
        AnalysisKind::CompareBuilds | AnalysisKind::GroupOutage
    );
    let models = engine
        .filter(|_| comparison)
        .map(super::link::LinkEvaluationSettings::snapshot);
    let _settings = engine.map(|e| {
        crate::engine::propagation::enter_settings_snapshot(
            models
                .as_ref()
                .map_or_else(|| e.propagation(), |settings| settings.propagation.clone()),
        )
    });
    request.validate_study_selection(session, cancel)?;
    let local = request.kind == AnalysisKind::CompareBuilds
        && request.builds.service == crate::analysis::assumptions::ServiceObjective::Local;
    if request.kind == AnalysisKind::CompareBuilds {
        let coverage = request
            .coverage
            .as_ref()
            .ok_or("Compare Builds requires current two-way coverage for every radio.")?;
        crate::analysis::build_options::check_storage(
            coverage.cells.len(),
            request.candidate_ids.len(),
            request.builds.budget,
        )
        .map_err(|e| e.to_string())?;
    }
    let comparison_sources = engine
        .filter(|_| comparison)
        .map(|e| ComparisonSources::capture(e.terrain(), e.land_cover(), e.population()));
    if request.kind.uses_coverage()
        && let (Some(coverage), Some(engine)) = (&request.coverage, engine)
    {
        cancel.check().map_err(|e| e.to_string())?;
        let binding = if let Some(models) = &models {
            coverage.validate_study_binding(session, engine, models, cancel)
        } else {
            coverage.validate_binding_current(session, engine, || !cancel.is_canceled())
        };
        cancel.check().map_err(|e| e.to_string())?;
        binding?;
    }
    let (resolved, resolved_profile) =
        resolve_request(request, session.mesh.config.analysis_profile.as_ref())?;
    let request = &resolved;
    cancel.check().map_err(|e| e.to_string())?;
    if !local && session.mesh.links_inputs.is_none() && session.mesh.links().next().is_none() {
        return Err(
            "this network has no calculated links, so there is nothing to analyse. Run \
             solve_links first: links are a result of the propagation model, not something stored \
             in the file."
                .to_string(),
        );
    }

    let mut options = SnapshotOptions::at_revision(0);
    // Without a rate the throughput model reports airtime and goodput as
    // unavailable rather than inventing a zero.
    options.nominal_phy_rate_bps = request.phy_rate_bps;
    options.latency_ms_per_hop = request.latency_ms_per_hop;
    let (snapshot, mut warnings) =
        build_snapshot_cancellable(&session.mesh, &options, cancel).map_err(|e| e.to_string())?;
    if snapshot.nodes.is_empty() {
        return Err("no nodes qualified for analysis in this network".to_string());
    }

    let backbone: Vec<NodeIx> = snapshot
        .nodes
        .iter()
        .filter(|node| node.is_backbone)
        .map(|node| node.ix)
        .collect();
    let need = request.need(session);
    readiness::validate_request(&snapshot, &need, None)
        .map_err(|issues| readiness::describe(&issues))?;
    let policy = margin_policy(request.minimum_margin_db);
    if !local
        && matches!(
            request.kind,
            AnalysisKind::CompareBuilds | AnalysisKind::GroupOutage
        )
    {
        crate::analysis::comparison::check_threshold(
            session.mesh.config.snr_color_marginal,
            policy.minimum_margin_db_tenths,
        )
        .map_err(|e| e.to_string())?;
    }
    let binding = request
        .coverage
        .as_ref()
        .filter(|_| engine.is_some() && need.service)
        .and_then(|artifact| {
            artifact
                .service_binding(session, &snapshot, cancel)
                .map(|(source, expected)| (source, expected, artifact.cells.as_slice()))
        });
    let use_study = request.kind.uses_coverage();
    let mut prepared = readiness::prepare_service(
        &snapshot,
        need,
        binding
            .as_ref()
            .map(|(source, expected, cells)| (source.clone(), expected, *cells)),
        &policy,
        request.population.as_deref(),
        cancel,
    )
    .map_err(|error| error.to_string())?;
    let service_study = use_study.then(|| prepared.study(request.direction, &policy));
    let grid = prepared.report_grid(&mut warnings);
    let facilities = if matches!(
        request.kind,
        AnalysisKind::FacilityService
            | AnalysisKind::RankCandidates
            | AnalysisKind::GroupOutage
            | AnalysisKind::CompareBuilds
    ) {
        crate::analysis::facilities::resolve_inventory_for_policy(
            &session.mesh,
            &snapshot,
            &policy,
            cancel,
            |site, receiver| {
                let engine = engine
                    .ok_or_else(|| "RF facility evaluation requires an engine".to_string())?;
                let report =
                    facility_path(session, engine, site, receiver, models.as_ref(), cancel)?;
                if report.elevation_sources.contains("Fallback")
                    || report.elevation_sources == "Unknown"
                {
                    return Err("terrain is unavailable for the facility path".into());
                }
                Ok((report.forward.fade_margin_db, report.reverse.fade_margin_db))
            },
        )
        .map_err(|e| e.to_string())?
    } else {
        None
    };
    let outcome = match request.kind {
        AnalysisKind::GroupOutage | AnalysisKind::CompareBuilds => {
            use crate::analysis::{comparison::ComparisonLinks, group_outage::run_outages};
            let engine = engine.ok_or("This study requires an engine and current coverage.")?;
            let mut service = crate::analysis::service_policy::ServicePolicy::mesh(
                backbone
                    .iter()
                    .map(|&i| snapshot.node_project_ids[usize::from(i)])
                    .collect(),
                request.direction,
                policy.clone(),
            );
            if request.kind == AnalysisKind::CompareBuilds {
                service.objective = request.builds.service;
            }
            #[cfg(test)]
            before_link_check();
            let settings = models.as_ref().ok_or("This study requires current data.")?;
            let links = ComparisonLinks::sample(
                &session.mesh,
                &snapshot,
                service,
                crate::analysis::comparison::LinkResources {
                    root: engine.cache_root(),
                    terrain: engine.terrain(),
                    land_cover: engine.land_cover(),
                    propagation: &settings.propagation,
                    config: &settings.land_cover,
                    population: engine.population(),
                },
                cancel,
            )
            .map_err(|e| e.to_string())?;
            let inputs = links
                .inputs(
                    prepared.evidence.take(),
                    binding.as_ref().map(|(_, expected, _)| expected),
                    facilities,
                )
                .map_err(|e| e.to_string())?;
            if request.kind == AnalysisKind::CompareBuilds {
                let table = request
                    .builds
                    .run_with_placement(
                        inputs,
                        &request.candidate_ids,
                        Some(crate::analysis::build_options::PlacementStudy {
                            mesh: &session.mesh,
                            input: &request.placement,
                            terrain: engine.terrain(),
                        }),
                        cancel,
                    )
                    .map_err(|e| e.to_string())?;
                AnalysisOutcome::CompareBuilds {
                    report: Box::new(table),
                }
            } else {
                let report = run_outages(
                    inputs,
                    &resolved_profile.name,
                    &request.risk_groups,
                    request.joint_outage,
                    cancel,
                )
                .map_err(|e| e.to_string())?;
                AnalysisOutcome::GroupOutage {
                    report: Box::new(report),
                }
            }
        }
        AnalysisKind::FacilityService => {
            let baseline = crate::analysis::sweep::backbone_service_state(
                &snapshot,
                &policy,
                &vec![false; snapshot.nodes.len()],
                &backbone,
                request.direction,
            );
            let mut excluded = vec![false; snapshot.nodes.len()];
            if let Some(failed) = prepared.inputs.failed {
                excluded[usize::from(failed)] = true;
            }
            let after = crate::analysis::sweep::backbone_service_state(
                &snapshot,
                &policy,
                &excluded,
                &backbone,
                request.direction,
            );
            use crate::analysis::service::{
                ServiceInputs, ServiceScenario, calculate_failure_impact,
            };
            let (service, statuses, lost) = if let Some(failed) = prepared.inputs.failed {
                let impact = calculate_failure_impact(
                    failed,
                    vec![],
                    &ServiceInputs {
                        facilities: facilities.as_ref(),
                        scenario: ServiceScenario {
                            baseline_connected: &baseline.connected,
                            surviving_connected: &after.connected,
                        },
                        coverage_index: grid.map(|g| &g.index),
                        population: grid.and_then(|g| g.population.as_ref()),
                        include_redundancy: false,
                    },
                    cancel,
                )
                .map_err(|e| e.to_string())?;
                (
                    impact.service,
                    impact.facility_service,
                    impact.facilities_lost,
                )
            } else {
                let statuses = facilities
                    .as_ref()
                    .map(|index| index.statuses(&baseline.connected, &after.connected));
                let mut totals = crate::analysis::service::ServiceTotals::default();
                if let Some(rows) = &statuses {
                    totals.set_facilities(
                        rows.len(),
                        rows.iter().filter(|r| r.baseline_served.is_none()).count(),
                        0,
                    );
                    totals.facilities_affected = None;
                }
                (totals, statuses, vec![])
            };
            AnalysisOutcome::FacilityService {
                service: Box::new(service),
                failed_node: prepared.inputs.failed.map(|ix| named(&snapshot, ix)),
                facilities: statuses,
                facilities_lost: lost,
                serving_site_names: snapshot
                    .nodes
                    .iter()
                    .map(|node| named(&snapshot, node.ix))
                    .collect(),
            }
        }
        AnalysisKind::RankCandidates => {
            let pair = prepared.inputs.route;
            let candidates = crate::analysis::candidates::rank_candidates_with_options(
                &snapshot,
                &request.candidate_ids,
                crate::analysis::candidates::CandidateInputs {
                    coverage: grid.map(|grid| &grid.index),
                    population: grid.and_then(|grid| grid.population.as_ref()),
                    facilities: facilities.as_ref(),
                },
                &crate::analysis::candidates::CandidateOptions {
                    policy: policy.clone(),
                    direction: request.direction,
                    route_pair: pair,
                    weights: resolved_profile.candidate_weights,
                },
                cancel,
            )
            .map_err(|e| e.to_string())?;
            AnalysisOutcome::RankCandidates { candidates }
        }
        AnalysisKind::BackboneConnectivity => backbone_connectivity(&snapshot, &policy, &backbone),
        AnalysisKind::CriticalNodes => critical_nodes(&snapshot, &policy, cancel)?,
        AnalysisKind::CriticalLinks => critical_links(&snapshot, &policy, cancel)?,
        AnalysisKind::BestRoute => best_route(&snapshot, &policy, request)?,
        AnalysisKind::IndependentRoutes => independent_routes(&snapshot, &policy, request, cancel)?,
        AnalysisKind::NodeFailure => node_failure(
            &snapshot,
            &policy,
            request,
            prepared.inputs.failed.ok_or("Missing failure target")?,
        )?,
        AnalysisKind::FullNMinusOne => full_n_minus_one(
            &snapshot,
            &policy,
            request,
            &backbone,
            grid,
            cancel,
            &mut warnings,
        )?,
        AnalysisKind::Throughput => throughput(&snapshot, &policy, request, cancel)?,
    };

    if let (Some(engine), Some(sources), Some(settings)) = (engine, comparison_sources, models) {
        let coverage = request
            .coverage
            .as_ref()
            .ok_or("Recalculate service coverage.")?;
        let expected = service_study
            .as_ref()
            .and_then(|s| s.receipt)
            .ok_or("Recalculate service coverage.")?
            .data_digest;
        let nodes = coverage
            .node_ids
            .iter()
            .map(|id| {
                cancel.check().map_err(|e| e.to_string())?;
                session.mesh.resolve_node(*id).ok_or_else(|| {
                    "Coverage contributors changed. Recalculate coverage.".to_owned()
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        crate::coverage_run::ServiceData {
            terrain: engine.terrain(),
            land_cover: engine.land_cover(),
            settings: &settings.propagation,
            noise: &session.mesh.config.ambient_noise,
            range_m: coverage.range_m,
        }
        .recheck_analysis_sources(&nodes, expected, cancel)
        .map_err(|e| e.to_string())?;
        sources
            .check(ComparisonSources::capture(
                engine.terrain(),
                engine.land_cover(),
                engine.population(),
            ))
            .map_err(|e| e.to_string())?;
        if engine.land_cover_config() != settings.land_cover
            || engine.propagation() != settings.propagation
        {
            return Err(ComparisonSources::changed().to_string());
        }
        if let AnalysisOutcome::CompareBuilds { report } = &outcome
            && let Some(placement) = &report.placement
        {
            placement
                .check_terrain(engine.terrain())
                .map_err(|e| e.to_string())?;
        }
    }
    let summary = describe(&outcome);
    Ok(AnalysisReport {
        service_study,
        directed_link_assumptions: session.mesh.config.directed_link_assumptions.clone(),
        resolved_profile,
        analysis: request.kind.slug(),
        nodes_analyzed: snapshot.nodes.len(),
        links_analyzed: snapshot.edges.len(),
        outcome,
        warnings: warnings
            .iter()
            .map(|warning| format!("{warning:?}"))
            .collect(),
        assumptions: vec![
            format!(
                "a link counts as usable at {:.1} dB of fade margin or better",
                request.minimum_margin_db
            ),
            "disabled nodes and markers are excluded; hidden nodes are included, since hiding is \
             a display choice"
                .to_string(),
            if local {
                "Local service uses current all-radio coverage and excludes all proposals from the baseline. Inter-site links are unused.".to_string()
            } else if request.kind == AnalysisKind::CompareBuilds {
                "Current all-radio links and coverage are required. Every proposal is absent from the baseline. Fixed hardware and pairwise RF exclude membership-dependent interference. Verify finalists independently.".to_string()
            } else if request.kind == AnalysisKind::GroupOutage {
                "The outage baseline uses all active radios with current coverage and a fresh verification of every compatible link direction.".to_string()
            } else {
                "the links analysed are whatever was last solved for this network, and are stale if \
                 any node has moved since".to_string()
            },
        ],
        summary,
    })
}

/// Translates a snapshot index back to a project node ID and name. An out-of-range index (which
/// would be a snapshot bug) yields node 0 with a descriptive name instead of panicking.
fn named(snapshot: &NetworkSnapshot, ix: NodeIx) -> NamedNode {
    match snapshot.nodes.get(usize::from(ix)) {
        Some(node) => NamedNode {
            node_id: node.project_id,
            name: node.display_name.clone(),
        },
        None => NamedNode {
            node_id: 0,
            name: format!("unknown node at index {}", usize::from(ix)),
        },
    }
}

/// Finds the snapshot index for a project node ID.
fn index_of(snapshot: &NetworkSnapshot, id: NodeId) -> Result<NodeIx, String> {
    snapshot
        .nodes
        .iter()
        .find(|node| node.project_id == id)
        .map(|node| node.ix)
        .ok_or_else(|| {
            format!(
                "node {id} is not part of this analysis. It may be disabled, or a marker, both of \
                 which are excluded."
            )
        })
}

fn backbone_connectivity(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    backbone: &[NodeIx],
) -> AnalysisOutcome {
    let result = crate::analysis::connectivity::analyze_backbone_connectivity(
        snapshot,
        policy,
        Some(backbone),
    );
    let statuses: Vec<ConnectivityStatus> = result
        .statuses
        .iter()
        .map(|status| ConnectivityStatus {
            node: named(snapshot, status.node),
            downlink_reachable: status.downlink_reachable,
            uplink_reachable: status.uplink_reachable,
            two_way_reachable: status.two_way_reachable,
            hops_to_backbone: status.hop_count_to_backbone,
            nearest_backbone: status
                .preferred_backbone
                .map(|backbone| named(snapshot, backbone)),
        })
        .collect();
    let unreachable: Vec<ConnectivityStatus> = statuses
        .iter()
        .filter(|status| !status.two_way_reachable)
        .cloned()
        .collect();
    AnalysisOutcome::BackboneConnectivity {
        all_connected: result.all_connected,
        backbone_components: result.backbone_components,
        unreachable,
        statuses,
    }
}

fn critical_nodes(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    cancel: &CancellationToken,
) -> Result<AnalysisOutcome, String> {
    let result = crate::analysis::resilience::analyze_articulation_points_cancellable(
        snapshot, policy, true, cancel,
    )
    .map_err(|error| format!("{error:?}"))?;
    let mut critical_nodes: Vec<CriticalNode> = result
        .articulation_points
        .iter()
        .map(|point| CriticalNode {
            node: named(snapshot, point.node),
            newly_disconnected_nodes: point.newly_disconnected_nodes,
            components_created: point.components_created,
            impact_score: point.topology_impact_score,
        })
        .collect();
    // Worst first: the node that would cut off the most is the one to act on.
    critical_nodes.sort_by_key(|node| std::cmp::Reverse(node.impact_score));
    Ok(AnalysisOutcome::CriticalNodes {
        critical_nodes,
        bridge_count: result.bridges.len(),
    })
}

/// Links whose loss alone would split the network.
///
/// The link counterpart to [`AnalysisKind::CriticalNodes`]. Reported weakest
/// first, because a bridge that is also marginal is doubly a problem: it is the
/// only path between two parts of the network *and* the one most likely to fail.
fn critical_links(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    cancel: &CancellationToken,
) -> Result<AnalysisOutcome, String> {
    let result = crate::analysis::resilience::discover_mutual_cuts(snapshot, policy, true, cancel)
        .map_err(|error| format!("{error:?}"))?;

    let mut critical_links: Vec<CriticalLink> = result
        .bridges
        .iter()
        .filter_map(|edge_ix| snapshot.edges.get(*edge_ix as usize))
        .map(|edge| CriticalLink {
            from: named(snapshot, edge.from),
            to: named(snapshot, edge.to),
            fade_margin_db: edge.rx_margin_db,
        })
        .collect();
    critical_links.sort_by(|left, right| left.fade_margin_db.total_cmp(&right.fade_margin_db));

    Ok(AnalysisOutcome::CriticalLinks { critical_links })
}

fn route_request(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    request: &AnalysisRequest,
) -> Result<RouteRequest, String> {
    let source = request
        .source
        .ok_or_else(|| "this analysis needs a source node".to_string())?;
    let destination = request
        .destination
        .ok_or_else(|| "this analysis needs a destination node".to_string())?;
    if source == destination {
        return Err("the source and destination are the same node".to_string());
    }
    Ok(RouteRequest {
        source: index_of(snapshot, source)?,
        destination: index_of(snapshot, destination)?,
        policy: policy.clone(),
        objective: request.route_goal.objective(),
        minimum_margin_db_tenths: None,
        avoid_nodes: Vec::new(),
        avoid_risk_groups: Vec::new(),
    })
}

fn to_route(snapshot: &NetworkSnapshot, result: &RouteResult) -> Route {
    // Reporting the bottleneck margin without saying which hop it is leaves a
    // caller unable to act on it, so the weakest edge is named here.
    let weakest_hop = result
        .edges
        .iter()
        .filter_map(|edge_ix| snapshot.edges.get(*edge_ix as usize))
        .min_by(|left, right| left.rx_margin_db.total_cmp(&right.rx_margin_db))
        .map(|edge| describe_hop(snapshot, edge));

    Route {
        hops: result.nodes.iter().map(|ix| named(snapshot, *ix)).collect(),
        hop_count: result.hop_count,
        weakest_hop_margin_db: result.bottleneck_margin_db,
        weakest_hop,
        expected_reliability: result.expected_reliability,
        total_latency_ms: result.total_latency_ms,
    }
}

/// Names a hop by the two sites it joins.
fn describe_hop(
    snapshot: &NetworkSnapshot,
    edge: &crate::analysis::snapshot::AnalysisEdge,
) -> String {
    format!(
        "{} to {}",
        named(snapshot, edge.from).name,
        named(snapshot, edge.to).name
    )
}

fn best_route(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    request: &AnalysisRequest,
) -> Result<AnalysisOutcome, String> {
    let route = route_request(snapshot, policy, request)?;
    Ok(AnalysisOutcome::BestRoute {
        route: crate::analysis::routing::find_best_route(snapshot, &route)
            .map(|result| to_route(snapshot, &result)),
    })
}

fn independent_routes(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    request: &AnalysisRequest,
    cancel: &CancellationToken,
) -> Result<AnalysisOutcome, String> {
    // Validated through the same path as a single route so the two analyses
    // refuse the same bad inputs with the same messages.
    let route = route_request(snapshot, policy, request)?;
    let limit = request.route_limit.clamp(1, 10);
    let independent = crate::analysis::disjoint::IndependentRouteRequest {
        source: route.source,
        destination: route.destination,
        mode: request.disjoint_mode,
        max_routes: Some(limit),
        // Every route shares its endpoints by definition, so counting their risk
        // groups would make every pair of routes look dependent.
        ignore_endpoint_risk: request.ignore_endpoint_risk,
        risk_pool_cap: request.risk_pool_cap,
    };
    let result =
        crate::analysis::disjoint::independent_routes(snapshot, policy, &independent, cancel)
            .map_err(|error| format!("{error:?}"))?;
    Ok(AnalysisOutcome::IndependentRoutes {
        mode: result.mode,
        max_route_count: result.max_route_count,
        count_is_exact: result.mode != DisjointMode::Risk,
        search_bound_reached: result.warnings.iter().any(|warning| {
            matches!(
                warning,
                crate::analysis::warnings::AnalysisWarning::ExactModeAborted { .. }
            )
        }),
        truncated: result.max_route_count > result.routes.len(),
        min_cut_nodes: result
            .min_cut_nodes
            .iter()
            .map(|&ix| named(snapshot, ix))
            .collect(),
        min_cut_links: result
            .min_cut_links
            .iter()
            .map(|&(from, to)| NamedLink {
                from: named(snapshot, from),
                to: named(snapshot, to),
            })
            .collect(),
        shared_nodes: result
            .shared_nodes
            .iter()
            .map(|&ix| named(snapshot, ix))
            .collect(),
        shared_risk_groups: result.shared_risk_groups.clone(),
        ignore_endpoint_risk: independent.ignore_endpoint_risk,
        risk_pool_cap: independent.risk_pool_cap,
        warnings: result.warnings.iter().map(ToString::to_string).collect(),
        routes: result
            .routes
            .iter()
            .map(|route| Route {
                hops: route.nodes.iter().map(|ix| named(snapshot, *ix)).collect(),
                hop_count: route.hop_count,
                weakest_hop_margin_db: route.bottleneck_margin_db,
                weakest_hop: route
                    .edges
                    .iter()
                    .filter_map(|edge_ix| snapshot.edges.get(*edge_ix as usize))
                    .min_by(|left, right| left.rx_margin_db.total_cmp(&right.rx_margin_db))
                    .map(|edge| describe_hop(snapshot, edge)),
                // The flow-based search reports neither, and inventing a value
                // would read as a modelled one.
                expected_reliability: None,
                total_latency_ms: None,
            })
            .collect(),
        requested: limit,
    })
}

fn node_failure(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    request: &AnalysisRequest,
    failed_ix: NodeIx,
) -> Result<AnalysisOutcome, String> {
    let hubs: Vec<NodeIx> = snapshot
        .nodes
        .iter()
        .filter(|node| node.is_backbone)
        .map(|node| node.ix)
        .collect();
    let mut excluded = vec![false; snapshot.nodes.len()];
    let baseline = crate::analysis::sweep::backbone_service_state(
        snapshot,
        policy,
        &excluded,
        &hubs,
        request.direction,
    );
    excluded[usize::from(failed_ix)] = true;
    let after = crate::analysis::sweep::backbone_service_state(
        snapshot,
        policy,
        &excluded,
        &hubs,
        request.direction,
    );
    Ok(AnalysisOutcome::NodeFailure {
        failed_node: named(snapshot, failed_ix),
        newly_disconnected: snapshot
            .nodes
            .iter()
            .filter(|node| {
                node.ix != failed_ix
                    && baseline.connected[usize::from(node.ix)]
                    && !after.connected[usize::from(node.ix)]
            })
            .map(|node| named(snapshot, node.ix))
            .collect(),
    })
}

/// Every node's failure in turn, ranked by what it would strand.
///
/// Supplying coverage turns "how many nodes lose service" into "how many people
/// lose service", which is usually the number that decides anything. Without it
/// the ranking is topological only, and the result says so.
fn full_n_minus_one(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    request: &AnalysisRequest,
    backbone: &[NodeIx],
    grid: Option<&crate::analysis::population_weights::ServiceGrid>,
    cancel: &CancellationToken,
    warnings: &mut Vec<crate::analysis::warnings::AnalysisWarning>,
) -> Result<AnalysisOutcome, String> {
    let options = crate::analysis::sweep::FailureOptions {
        backbone: backbone.to_vec(),
        direction: request.direction,
    };

    let result = crate::analysis::sweep::n_minus_one_sweep(
        snapshot,
        policy,
        &options,
        &if request.sweep_articulation_only {
            crate::analysis::sweep::SweepScope::ArticulationPointsOnly
        } else {
            crate::analysis::sweep::SweepScope::AllNodes
        },
        grid.map(|grid| &grid.index),
        grid.and_then(|grid| grid.population.as_ref()),
        cancel,
        &|_completed| {},
    )
    .map_err(|error| format!("{error:?}"))?;

    warnings.extend(result.warnings);
    let mut rows: Vec<FailureImpact> = result
        .rows
        .iter()
        .map(|row| FailureImpact {
            service: row.service.clone(),
            node: named(snapshot, row.failed_node),
            newly_disconnected: row.newly_disconnected,
            largest_component_after: row.largest_component_after,
            components_after: row.components_after,
            severity: row.severity,
            population_lost: row.population_lost,
            coverage_cells_lost: row.coverage_cells_lost,
        })
        .collect();
    // Worst first: the site to reinforce is the one that strands the most.
    rows.sort_by(|left, right| right.severity.total_cmp(&left.severity));

    let measured_service_loss = rows.iter().any(|r| r.service.affected_cells.is_some());
    Ok(AnalysisOutcome::FullNMinusOne {
        rows,
        scope_size: result.scope_size,
        canceled: result.canceled,
        measured_service_loss,
    })
}

/// End-to-end throughput along the best route between two nodes.
fn throughput(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    request: &AnalysisRequest,
    cancel: &CancellationToken,
) -> Result<AnalysisOutcome, String> {
    let route_request = route_request(snapshot, policy, request)?;
    let Some(found) = crate::analysis::routing::find_best_route(snapshot, &route_request) else {
        return Ok(AnalysisOutcome::Throughput {
            route: None,
            estimated_bps: None,
            bottleneck_bps: None,
            serial_bps: None,
            limiting_hop: None,
        });
    };

    let throughput_request = crate::analysis::throughput::ThroughputRequest {
        exact_contention: request.exact_contention,
        ..Default::default()
    };
    let estimate = crate::analysis::throughput::estimate_route_throughput(
        snapshot,
        &found.edges,
        &throughput_request,
        cancel,
    );

    // An edge index means nothing to a caller, so the limiting hop is named by
    // the two sites it joins.
    let limiting_hop = estimate.limiting_edge.and_then(|edge_ix| {
        snapshot.edges.get(edge_ix as usize).map(|edge| {
            format!(
                "{} to {}",
                named(snapshot, edge.from).name,
                named(snapshot, edge.to).name
            )
        })
    });

    Ok(AnalysisOutcome::Throughput {
        route: Some(to_route(snapshot, &found)),
        estimated_bps: estimate.estimated_bps,
        bottleneck_bps: estimate.bottleneck_bps,
        serial_bps: estimate.serial_bps,
        limiting_hop,
    })
}

/// One sentence a caller can relay without reading the whole structure.
fn describe(outcome: &AnalysisOutcome) -> String {
    match outcome {
        AnalysisOutcome::CompareBuilds { report } => format!(
            "{} fixed-radio {}. {}. The baseline excludes all listed proposals. {} Verify finalists independently.",
            report.rows.len(),
            if report.rows.len() == 1 {
                "option"
            } else {
                "options"
            },
            report.service.label(),
            match &report.placement {
                None => "Placement constraints off. Permission unverified.".into(),
                Some(screen) => {
                    use crate::analysis::build_options::PlacementStatus;
                    let review = screen
                        .decisions
                        .iter()
                        .filter(|d| d.sites.len() == 1 && d.status == PlacementStatus::NeedsReview)
                        .count();
                    let excluded = report.exclusions.len();
                    let verb = if excluded == 1 { "was" } else { "were" };
                    let permission = if screen.eligible_sites_match_hosts {
                        "Eligible sites match declared willing hosts."
                    } else {
                        "Permission unverified."
                    };
                    format!(
                        "Placement checks found {} of {} sites eligible and {review} needing review. Of the options within the kit limit, {excluded} {verb} excluded. {permission}",
                        screen.eligible_ids.len(),
                        report.proposals.len()
                    )
                }
            }
        ),
        AnalysisOutcome::GroupOutage { report } => format!(
            "{} outage scenarios. {}",
            report.rows.len(),
            report.membership.summary()
        ),
        AnalysisOutcome::FacilityService {
            failed_node: None,
            service,
            ..
        } => match service.facilities_total {
            Some(total) => format!(
                "{total} facilities checked. {} unknown.",
                service.facilities_unknown.unwrap_or_default()
            ),
            None => "Facility inventory unavailable.".into(),
        },
        AnalysisOutcome::FacilityService { service, .. } => match service.facilities_affected {
            Some(count) => format!(
                "{count} confirmed facility losses. {} unknown.",
                service.facilities_unknown.unwrap_or_default()
            ),
            None => "Facility service loss is unavailable.".into(),
        },
        AnalysisOutcome::RankCandidates { candidates } => {
            if candidates.first().is_some_and(|r| !r.ranking_available) {
                "Ranking withheld because weighted inputs are incomplete. Candidates appear in ID order.".into()
            } else {
                format!(
                    "{} independently evaluated candidates, normalized within this run.",
                    candidates.len()
                )
            }
        }
        AnalysisOutcome::BackboneConnectivity {
            all_connected,
            backbone_components,
            unreachable,
            statuses,
        } => {
            if *all_connected {
                format!(
                    "All {} nodes have a two-way path to the backbone.",
                    statuses.len()
                )
            } else {
                format!(
                    "{} of {} nodes have no two-way path to the backbone{}.",
                    unreachable.len(),
                    statuses.len(),
                    if *backbone_components > 1 {
                        format!(", and the backbone itself is in {backbone_components} pieces")
                    } else {
                        String::new()
                    }
                )
            }
        }
        AnalysisOutcome::CriticalNodes {
            critical_nodes,
            bridge_count,
        } => match critical_nodes.first() {
            None => "No single node failure would split this network.".to_string(),
            Some(worst) => format!(
                "{} node(s) would split the network if lost; the worst is {}, cutting off {} \
                 node(s). {bridge_count} link(s) are single points of failure.",
                critical_nodes.len(),
                worst.node.name,
                worst.newly_disconnected_nodes
            ),
        },
        AnalysisOutcome::CriticalLinks { critical_links } => match critical_links.first() {
            None => "No single link failure would split this network.".to_string(),
            Some(worst) => format!(
                "{} link(s) are single points of failure. The most fragile is {} to {} at \
                 {:.1} dB: it is the only path across that break and the likeliest to fail.",
                critical_links.len(),
                worst.from.name,
                worst.to.name,
                worst.fade_margin_db
            ),
        },
        AnalysisOutcome::BestRoute { route } => match route {
            None => "No route exists between those nodes at this margin.".to_string(),
            Some(route) => format!(
                "A {}-hop route exists{}.",
                route.hop_count,
                match (&route.weakest_hop, route.weakest_hop_margin_db) {
                    (Some(hop), Some(margin)) => {
                        format!(", limited by the {hop} hop at {margin:.1} dB")
                    }
                    (None, Some(margin)) => {
                        format!(", limited by its weakest hop at {margin:.1} dB")
                    }
                    _ => String::new(),
                }
            ),
        },
        AnalysisOutcome::IndependentRoutes {
            routes,
            requested,
            mode,
            max_route_count,
            count_is_exact,
            ..
        } => {
            if routes.is_empty() {
                "No route exists between those nodes at this margin.".to_string()
            } else {
                format!(
                    "{} of {requested} requested {mode:?}-disjoint routes returned; {} count {max_route_count}.",
                    routes.len(),
                    if *count_is_exact {
                        "exact"
                    } else {
                        "bounded lower-bound"
                    }
                )
            }
        }
        AnalysisOutcome::FullNMinusOne {
            rows,
            scope_size,
            canceled,
            measured_service_loss,
        } => {
            let worst = rows.iter().find(|row| row.newly_disconnected > 0);
            let lead = match worst {
                None => {
                    format!("No single failure among {scope_size} node(s) would strand another.")
                }
                Some(worst) => {
                    let people = worst
                        .population_lost
                        .map(|lost| format!(", and about {lost:.0} people",))
                        .unwrap_or_default();
                    format!(
                        "Losing {} would strand {} other node(s){people} — the worst of \
                         {scope_size} node(s) swept.",
                        worst.node.name, worst.newly_disconnected
                    )
                }
            };
            let mut summary = lead;
            if rows.iter().any(|r| {
                r.service.unknown_cells.is_some_and(|n| n > 0)
                    || r.service.population_missing_cells.is_some_and(|n| n > 0)
            }) {
                summary.push_str(" Service estimates include only confirmed losses. Check the unknown and missing counts before comparing rows.");
            } else if !measured_service_loss {
                summary.push_str(
                    " Ranked by topology only: pass a coverage_id to measure the population that \
                     loses service.",
                );
            }
            if *canceled {
                summary.push_str(" The sweep stopped early, so the ranking is incomplete.");
            }
            summary
        }
        AnalysisOutcome::Throughput {
            route,
            estimated_bps,
            limiting_hop,
            ..
        } => match (route, estimated_bps) {
            (None, _) => "No route exists between those nodes at this margin.".to_string(),
            (Some(route), None) => format!(
                "A {}-hop route exists, but throughput cannot be estimated without a PHY rate; \
                 pass phy_rate_bps.",
                route.hop_count
            ),
            (Some(route), Some(bps)) => format!(
                "About {:.1} kbit/s over {} hop(s){}.",
                bps / 1000.0,
                route.hop_count,
                limiting_hop
                    .as_ref()
                    .map(|hop| format!(", limited by the {hop} hop"))
                    .unwrap_or_default()
            ),
        },
        AnalysisOutcome::NodeFailure {
            failed_node,
            newly_disconnected,
        } => {
            if newly_disconnected.is_empty() {
                format!("Losing {} would disconnect nothing else.", failed_node.name)
            } else {
                format!(
                    "Losing {} would cut off {} other node(s): {}.",
                    failed_node.name,
                    newly_disconnected.len(),
                    newly_disconnected
                        .iter()
                        .take(6)
                        .map(|node| node.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
    }
}

#[cfg(test)]
#[path = "analyze/critical_discovery_tests.rs"]
mod critical_discovery_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::{DirectedLink, NodeProfile};
    use crate::graph::routing::MeshNetwork;
    use crate::headless::session::SessionStore;

    #[test]
    fn network_inputs_saved_profiles_and_explicit_zero_have_distinct_precedence() {
        let mut mesh = chain();
        mesh.add_link(link(1, 3, 2.0));
        mesh.config.analysis_profile = Some(AnalysisProfile {
            name: "Strict".into(),
            minimum_margin_db: 10.0,
            phy_rate_bps: Some(1200.0),
            latency_ms_per_hop: Some(5.0),
            ..Default::default()
        });
        let state: crate::graph::routing::MeshState =
            serde_json::from_str(&serde_json::to_string(&mesh.to_state()).unwrap()).unwrap();
        let session = session_with(MeshNetwork::from_state(state));
        let mut request = AnalysisRequest::new(AnalysisKind::BestRoute);
        request.source = Some(1);
        request.destination = Some(3);
        let report = run(&session, &request, &CancellationToken::new()).unwrap();
        let AnalysisOutcome::BestRoute { route: Some(route) } = report.outcome else {
            panic!("expected route")
        };
        assert_eq!(route.hop_count, 2);
        assert_eq!(route.total_latency_ms, Some(10.0));
        assert_eq!(report.resolved_profile.name, "Strict");
        request.overrides.minimum_margin_db = Some(0.0);
        request.overrides.phy_rate_bps = Some(Some(0.0));
        request.overrides.latency_ms_per_hop = Some(None);
        let report = run(&session, &request, &CancellationToken::new()).unwrap();
        let AnalysisOutcome::BestRoute { route: Some(route) } = report.outcome else {
            panic!("expected route")
        };
        assert_eq!(route.hop_count, 1);
        assert_eq!(route.total_latency_ms, None);
        assert_eq!(report.resolved_profile.phy_rate_bps, Some(0.0));
        assert_eq!(report.resolved_profile.minimum_margin_db, 0.0);
        for (objective, expected) in [
            (RouteObjective::LowestAirtime, RouteGoal::LowestAirtime),
            (RouteObjective::Hybrid, RouteGoal::Hybrid),
        ] {
            let saved = AnalysisProfile {
                objective,
                ..Default::default()
            };
            let (resolved, profile) =
                resolve_request(&AnalysisRequest::new(AnalysisKind::BestRoute), Some(&saved))
                    .unwrap();
            assert_eq!(resolved.route_goal, expected);
            assert_eq!(profile.objective, objective);
        }
    }

    #[test]
    fn network_inputs_disjoint_count_is_exact_even_when_route_list_is_capped() {
        let mut mesh = chain();
        mesh.add_node(node(4, "Backup", false));
        for (a, b) in [(1, 4), (4, 3)] {
            mesh.add_link(link(a, b, 20.0));
        }
        let session = session_with(mesh);
        let mut request = AnalysisRequest::new(AnalysisKind::IndependentRoutes);
        request.source = Some(1);
        request.destination = Some(3);
        request.route_limit = 1;
        let report = run(&session, &request, &CancellationToken::new()).unwrap();
        let AnalysisOutcome::IndependentRoutes {
            routes,
            max_route_count,
            truncated,
            count_is_exact,
            ..
        } = report.outcome
        else {
            panic!("expected routes")
        };
        assert_eq!(routes.len(), 1);
        assert_eq!(max_route_count, 2);
        assert!(truncated && count_is_exact);
    }

    #[test]
    fn network_inputs_shared_generator_reduces_risk_count_and_exposes_bound() {
        let mut mesh = chain();
        mesh.add_node(node(4, "Backup", false));
        for id in [2, 4] {
            let mut relay = mesh.get_node(id).unwrap().clone();
            relay.shared_risk_groups = vec!["generator".into()];
            mesh.add_node(relay);
        }
        mesh.add_link(link(1, 4, 20.0));
        mesh.add_link(link(4, 3, 20.0));
        let session = session_with(mesh);
        let mut request = AnalysisRequest::new(AnalysisKind::IndependentRoutes);
        request.source = Some(1);
        request.destination = Some(3);
        let nodes = run(&session, &request, &CancellationToken::new()).unwrap();
        let AnalysisOutcome::IndependentRoutes {
            max_route_count,
            shared_risk_groups,
            ..
        } = nodes.outcome
        else {
            panic!("expected routes")
        };
        assert_eq!(max_route_count, 2);
        assert_eq!(shared_risk_groups, vec!["generator"]);
        request.disjoint_mode = DisjointMode::Risk;
        request.risk_pool_cap = 1;
        let report = run(&session, &request, &CancellationToken::new()).unwrap();
        let AnalysisOutcome::IndependentRoutes {
            max_route_count,
            count_is_exact,
            search_bound_reached,
            warnings,
            ..
        } = report.outcome
        else {
            panic!("expected routes")
        };
        assert_eq!(max_route_count, 1);
        assert!(!count_is_exact && search_bound_reached);
        assert!(!warnings.is_empty());
        request.risk_pool_cap = 129;
        assert!(run(&session, &request, &CancellationToken::new()).is_err());
    }

    #[test]
    fn network_inputs_graph_facility_loses_service_when_attached_relay_loses_backbone() {
        let mut mesh = chain();
        mesh.config.facilities = Some(
            vec![crate::analysis::facilities::Facility {
                id: "hospital".into(),
                name: "Hospital, North".into(),
                lat: 47.0,
                lon: -122.0,
                service: crate::analysis::facilities::FacilityServiceMode::GraphNode { node_id: 3 },
            }]
            .into(),
        );
        let encoded = serde_json::to_string(&mesh.to_state()).unwrap();
        let session = session_with(MeshNetwork::from_state(
            serde_json::from_str(&encoded).unwrap(),
        ));
        let mut request = AnalysisRequest::new(AnalysisKind::FacilityService);
        request.failed_node = Some(2);
        let report = run(&session, &request, &CancellationToken::new()).unwrap();
        let AnalysisOutcome::FacilityService {
            facilities: Some(rows),
            facilities_lost,
            serving_site_names,
            ..
        } = report.outcome
        else {
            panic!("expected facilities")
        };
        assert_eq!(rows[0].baseline_served, Some(true));
        assert_eq!(rows[0].surviving_served, Some(false));
        assert_eq!(facilities_lost, vec!["Hospital, North [hospital]"]);
        let ids: Vec<_> = serving_site_names.iter().map(|site| site.node_id).collect();
        let csv = crate::analysis::facilities::export_service_csv(&rows, &ids);
        let mut reader = csv::Reader::from_reader(csv.as_bytes());
        let record = reader
            .deserialize::<std::collections::HashMap<String, String>>()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(record["baseline_sites"], "3");
        assert_eq!(record["surviving_sites"], "");
        assert!(csv.contains("\"Hospital, North\""));
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(run(&session, &request, &cancel).is_err());
    }

    fn node(id: NodeId, name: &str, backbone: bool) -> NodeProfile {
        NodeProfile {
            id,
            name: name.to_string(),
            lat: 47.0 + f64::from(id) * 0.01,
            lon: -122.0,
            is_backbone: backbone,
            ..NodeProfile::default()
        }
    }

    fn link(source: NodeId, target: NodeId, snr: f64) -> DirectedLink {
        DirectedLink {
            source_id: source,
            target_id: target,
            path_loss_db: 100.0,
            snr_db: snr,
            rsl_dbm: -90.0,
            receiver_noise: None,
            provenance: Default::default(),
        }
    }

    /// A chain hub -> b -> c, so `b` is the only way through.
    fn chain() -> MeshNetwork {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "Hub", true));
        mesh.add_node(node(2, "Middle", false));
        mesh.add_node(node(3, "Leaf", false));
        for (source, target) in [(1, 2), (2, 1), (2, 3), (3, 2)] {
            mesh.add_link(link(source, target, 20.0));
        }
        mesh
    }

    /// A coverage artifact spanning the chain, enough to build an index from.
    fn coverage_for_chain() -> std::sync::Arc<crate::headless::artifacts::CoverageArtifact> {
        // A real best-unit payload: an empty index would let this test pass
        // even with the fabricated manager back, since nothing would be summed.
        let nodes: std::sync::Arc<[crate::jobs::CoverageNodeSummary]> = (1..=3u32)
            .map(|id| crate::jobs::CoverageNodeSummary {
                id,
                name: format!("n{id}"),
            })
            .collect();
        std::sync::Arc::new(crate::headless::artifacts::CoverageArtifact {
            id: crate::headless::CoverageId::placeholder(),
            session_id: crate::headless::SessionId::from_client_string("s-1"),
            cells: (0..3)
                .map(|index| crate::jobs::HexCell {
                    polygon: vec![(47.0 + f64::from(index) * 0.01, -122.0); 2],
                    color_rgba: (0, 0, 0, 0),
                    snr_db: 25.0,
                    unavailable_offline: false,
                    best_unit: Some(crate::jobs::BestUnitCoverage {
                        directional_margins: vec![crate::jobs::CoverageNodeDirectionalMargins {
                            node_index: index,
                            tx_margin_db: Some(25.0),
                            rx_margin_db: Some(25.0),
                        }],
                        nodes: nodes.clone(),
                        winner_index: index,
                        margins: vec![crate::jobs::CoverageNodeMargin {
                            node_index: index,
                            fade_margin_db: 25.0,
                        }],
                    }),
                })
                .collect(),
            resolution_m: 100.0,
            range_m: 8_000.0,
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marginal: 0.0,
            merge_mode: crate::jobs::CoverageMergeMode::BestUnit,
            node_ids: vec![1, 2, 3],
            created_unix: 0,
            bounds: None,
            provenance: None,
        })
    }

    #[test]
    fn the_sweep_reports_population_as_unmeasured_rather_than_as_zero() {
        // A fresh PopulationManager has no tiles and never fetches while
        // summing, so building one here would answer 0 for everywhere on
        // earth. That is worse than answering nothing: a caller reads 0 as
        // "this failure strands nobody" and acts on it. Without a manager the
        // figure must come back absent.
        let session = session_with(chain());
        let mut request = AnalysisRequest::new(AnalysisKind::FullNMinusOne);
        request.coverage = Some(coverage_for_chain());
        assert!(request.population.is_none());

        let report = run(&session, &request, &CancellationToken::new()).unwrap();
        let AnalysisOutcome::FullNMinusOne { rows, .. } = report.outcome else {
            panic!("expected a sweep");
        };
        assert!(!rows.is_empty());
        for row in &rows {
            assert!(
                row.population_lost.is_none(),
                "{} reported population_lost {:?} with no population data loaded",
                row.node.name,
                row.population_lost
            );
        }
    }

    #[test]
    fn outage_shared_dependency_preflight_limits_count_site_labels_before_snapshot() {
        let mut mesh = chain();
        let mut request = AnalysisRequest::new(AnalysisKind::GroupOutage);
        request.risk_groups = vec!["Tower".into()];
        let mut middle = mesh.get_node(2).unwrap().clone();
        middle.shared_risk_groups = vec!["Tower".into(); 32_768];
        middle.radio.site = Some(123);
        mesh.update_node(2, middle.clone());
        let mut session = session_with(mesh);
        assert!(request.preflight(&session).unwrap_err().contains("32,768"));
        middle.shared_risk_groups.pop();
        session.mesh.update_node(2, middle.clone());
        request.preflight(&session).unwrap();
        middle.shared_risk_groups = vec!["a".repeat(257)];
        session.mesh.update_node(2, middle.clone());
        assert!(
            request
                .preflight(&session)
                .unwrap_err()
                .contains("256 bytes")
        );
        assert!(
            run(&session, &request, &CancellationToken::new())
                .unwrap_err()
                .contains("256 bytes")
        );
        middle.enabled = false;
        session.mesh.update_node(2, middle);
        request.preflight(&session).unwrap();
    }

    fn session_with(mesh: MeshNetwork) -> Session {
        let store = SessionStore::new();
        let id = store.create(None).unwrap();
        store.with_mut(&id, |session| session.mesh = mesh).unwrap();
        let handle = store.handle(&id).unwrap();
        let session = handle.lock().unwrap();
        Session {
            id: session.id.clone(),
            origin: None,
            migrated_on_load: false,
            dirty: false,
            mesh: MeshNetwork::from_state(session.mesh.to_state()),
            solve_generation: 0,
        }
    }

    fn build_pairs_fixture(
        cutoff: f64,
    ) -> (super::super::engine::TestEngine, Session, AnalysisRequest) {
        build_pairs_noise_fixture(cutoff, None)
    }
    fn build_pairs_noise_fixture(
        cutoff: f64,
        atmospheric: Option<bool>,
    ) -> (super::super::engine::TestEngine, Session, AnalysisRequest) {
        use crate::analysis::fixtures::{service_report_network, service_report_run};
        use crate::headless::{JobContext, links};
        let engine = super::super::engine::TestEngine::new();
        let measurement = |r: &crate::graph::models::ResolvedNodeProfile, frequency| {
            serde_json::from_value(serde_json::json!({
                "center_frequency_hz":r.radio.mhz(frequency)*1e6,
                "equipment_configuration_id":r.equipment_configuration_id,
                "noise_equivalent_bandwidth_hz":r.noise_equivalent_bandwidth_hz,
                "value_dbm":-100.
            }))
            .unwrap()
        };
        let store = SessionStore::new();
        let id = store.create(None).unwrap();
        store
            .with_mut(&id, |s| {
                service_report_network(s, &engine);
                s.mesh.config.snr_color_marginal = cutoff;
                for (id, offset) in [(3, 0.), (7, 0.001), (11, 0.002)] {
                    let mut n = s.mesh.get_node(7).unwrap().clone();
                    if id == 11 {
                        n.id = id;
                        n.lon = -78.75 + offset;
                        s.mesh.add_node(n);
                    }
                    let mut n = s.mesh.get_node(id).unwrap().clone();
                    n.lon = -78.75 + offset;
                    n.shared_risk_groups = vec!["tower".to_owned()];
                    if let Some(measured) = atmospheric {
                        s.mesh.config.ambient_noise.atmospheric = Some(
                            crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(1, 0),
                        );
                        // Only radio 3 lacks a compatible measurement in the negative case.
                        if measured || id != 3 {
                            n.measured_noise_floors =
                                vec![measurement(&n.resolve(None), s.mesh.frequency_mhz)];
                        }
                    }
                    s.mesh.update_node(id, n);
                }
            })
            .unwrap();
        links::run_solve(
            &engine,
            &store,
            &id,
            &JobContext::standalone("links", "Offline bridge fixture"),
        )
        .unwrap();
        let s = store.handle(&id).unwrap();
        let s = s.lock().unwrap();
        let mut req = AnalysisRequest::new(AnalysisKind::CompareBuilds);
        req.candidate_ids = vec![7];
        req.overrides.minimum_margin_db = Some(0.);
        req.coverage = Some(std::sync::Arc::new(if atmospheric.is_some() {
            use crate::headless::{CoverageRequest, coverage, link};
            let mut handheld = link::default_receiver();
            handheld.measured_noise_floors = vec![measurement(&handheld, s.mesh.frequency_mhz)];
            let mut request = CoverageRequest::new(handheld);
            request.mode = crate::jobs::CoverageMode::TwoWayCoverage;
            request.algorithm = crate::jobs::CoverageAlgorithm::VertexGrid;
            request.resolution_m = 100.;
            request.range_m = 1000.;
            coverage::run_artifact(
                &engine,
                &s,
                &request,
                &JobContext::standalone("coverage", "Noise check"),
            )
            .unwrap()
            .1
        } else {
            service_report_run(&s, &engine, 100., false)
        }));
        if atmospheric.is_none() {
            assert_eq!(
                req.coverage
                    .as_ref()
                    .unwrap()
                    .provenance
                    .as_ref()
                    .unwrap()
                    .outcome
                    .unwrap()
                    .unavailable_paths,
                0
            );
        }
        (engine, session_with(s.mesh.clone()), req)
    }

    #[test]
    fn build_pairs_placement_zero_kits_keeps_site_reviews_separate_from_options() {
        use crate::engine::site_finder::constraints::{PlacementInput, PlacementSettings};
        use serde_json::json;
        let (engine, session, mut request) = build_pairs_fixture(-5.);
        request.candidate_ids = vec![11, 7];
        request.builds.budget = 0;
        request.placement = PlacementInput::capture(
            &PlacementSettings {
                require_permission: true,
                ..Default::default()
            },
            &[],
        )
        .unwrap();
        let result =
            run_with_engine(&session, &request, &CancellationToken::new(), &engine).unwrap();
        let report = &serde_json::to_value(&result).unwrap()["report"];
        assert_eq!(report["rows"].as_array().unwrap().len(), 1);
        assert_eq!(report["rows"][0]["sites"], json!([]));
        assert_eq!(report["exclusions"], json!([]));
        let screen = &report["placement"];
        assert_eq!(screen["eligible_ids"], json!([]));
        assert_eq!(screen["eligible_sites_match_hosts"], false);
        assert_eq!(screen["receipt"]["digest"], report["placement_digest"]);
        let decisions = screen["decisions"].as_array().unwrap();
        assert_eq!(decisions.len(), 2);
        for (decision, id) in decisions.iter().zip([7, 11]) {
            assert_eq!(decision["sites"], json!([id]));
            assert_eq!(decision["status"], "needs_review");
            assert!(
                decision["reason"]
                    .as_str()
                    .unwrap()
                    .contains("permission unverified")
            );
        }
        assert!(
            result
                .summary
                .contains("0 of 2 sites eligible and 2 needing review"),
            "{}",
            result.summary
        );
        assert!(
            result
                .summary
                .contains("Of the options within the kit limit, 0 were excluded.")
        );
        assert!(result.summary.contains("Permission unverified."));

        request.builds.budget = 2;
        let pairs =
            run_with_engine(&session, &request, &CancellationToken::new(), &engine).unwrap();
        assert!(
            pairs
                .summary
                .contains("0 of 2 sites eligible and 2 needing review")
        );
        assert!(pairs.summary.contains("3 were excluded."));
    }

    #[test]
    fn build_pairs_placement_screens_inventory_and_combined_cost() {
        use crate::engine::site_finder::constraints::{PlacementInput, PlacementSettings};
        use crate::vector_layers::{VectorFeature, VectorGeometry, VectorOverlay};
        use serde_json::json;
        let (engine, session, mut request) = build_pairs_fixture(-5.);
        request.candidate_ids = vec![11, 7];
        let run = |req: &AnalysisRequest| {
            let result =
                run_with_engine(&session, req, &CancellationToken::new(), &engine).unwrap();
            serde_json::to_value(result).unwrap()["report"].clone()
        };
        let plain = run(&request);
        assert_eq!(plain["rows"].as_array().unwrap().len(), 4);
        assert!(plain["placement"].is_null());
        let area = |radius: f64| {
            let square = |r: f64| {
                vec![
                    (43.25 - r, -78.749 - r),
                    (43.25 - r, -78.749 + r),
                    (43.25 + r, -78.749 + r),
                    (43.25 + r, -78.749 - r),
                    (43.25 - r, -78.749 - r),
                ]
            };
            VectorOverlay {
                id: "area".into(),
                features: std::sync::Arc::new(vec![VectorFeature {
                    name: None,
                    geometry: VectorGeometry::Polygon {
                        exterior: square(0.01),
                        interiors: vec![square(radius)],
                    },
                }]),
                ..Default::default()
            }
        };
        let mut settings = PlacementSettings {
            include: Some("area".into()),
            ..Default::default()
        };
        request.placement = PlacementInput::capture(&settings, &[area(0.0002)]).unwrap();
        let filtered = run(&request);
        assert_eq!(filtered["rows"].as_array().unwrap().len(), 2);
        assert_eq!(filtered["baseline_ids"], json!([3]));
        assert_eq!(filtered["placement"]["eligible_ids"], json!([11]));
        assert!(
            filtered["exclusions"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("hole")
        );
        assert_eq!(
            filtered["placement"]["receipt"]["digest"],
            filtered["placement_digest"]
        );
        assert_eq!(filtered["placement"]["settings"]["include"], "area");
        assert_eq!(filtered["placement"]["eligible_sites_match_hosts"], false);
        assert!(filtered["placement"]["receipt"]["terrain"]["data"].is_number());
        request.placement = PlacementInput::capture(&settings, &[area(0.0003)]).unwrap();
        assert_ne!(
            filtered["placement_digest"],
            run(&request)["placement_digest"]
        );
        settings = PlacementSettings {
            require_permission: true,
            ..Default::default()
        };
        request.placement = PlacementInput::capture(&settings, &[]).unwrap();
        let review = run(&request);
        assert_eq!(review["rows"].as_array().unwrap().len(), 1);
        assert_eq!(review["placement"]["eligible_ids"], json!([]));
        assert_eq!(
            review["placement"]["decisions"][0]["status"],
            "needs_review"
        );
        assert!(
            review["exclusions"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("permission unverified")
        );
        settings = PlacementSettings {
            cost_per_site: Some(60.),
            budget: Some(100.),
            ..Default::default()
        };
        request.placement = PlacementInput::capture(&settings, &[]).unwrap();
        let singles = run(&request);
        assert_eq!(singles["rows"].as_array().unwrap().len(), 3);
        assert_eq!(singles["placement"]["eligible_ids"], json!([7, 11]));
        assert_eq!(singles["exclusions"][0]["sites"], json!([7, 11]));
        assert!(
            singles["exclusions"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("Combined")
        );
        assert_eq!(plain["link_digest"], singles["link_digest"]);
        assert_eq!(plain["grid_digest"], singles["grid_digest"]);

        settings.kits = Some(1);
        request.placement = PlacementInput::capture(&settings, &[]).unwrap();
        let limited = run(&request);
        assert_eq!(limited["exclusions"][0]["reason"], "Kit budget exceeded");
        assert_ne!(limited["placement_digest"], singles["placement_digest"]);
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(run_with_engine(&session, &request, &cancelled, &engine).is_err());

        let site = session.mesh.resolve_node(11).unwrap();
        let mut hosts = VectorOverlay {
            id: "host".into(),
            source_path: Some("private-source.gpx".into()),
            features: std::sync::Arc::new(vec![VectorFeature {
                name: Some("Private name".into()),
                geometry: VectorGeometry::Point {
                    lat: site.lat,
                    lon: site.lon,
                },
            }]),
            ..Default::default()
        };
        settings = PlacementSettings {
            hosts: Some(hosts.id.clone()),
            require_permission: true,
            ..Default::default()
        };
        request.placement =
            PlacementInput::capture(&settings, std::slice::from_ref(&hosts)).unwrap();
        let result =
            run_with_engine(&session, &request, &CancellationToken::new(), &engine).unwrap();
        let AnalysisOutcome::CompareBuilds { report } = result.outcome else {
            panic!()
        };
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("Private name")
        );
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("private-source.gpx")
        );
        let receipt = report.placement.unwrap();
        assert_eq!(receipt.eligible_ids, vec![11]);
        assert!(receipt.eligible_sites_match_hosts);
        assert!(receipt.current(&settings, std::slice::from_ref(&hosts), engine.terrain()));
        hosts.features = std::sync::Arc::new(hosts.features.as_ref().clone());
        assert!(!receipt.current(&settings, &[hosts], engine.terrain()));
        engine.terrain().update_config(engine.terrain().config());
        assert!(receipt.check_terrain(engine.terrain()).is_err());
    }

    #[test]
    fn build_pairs_disk_replacement_after_binding() {
        let (engine, session, req) = build_pairs_fixture(-5.);
        let cancel = CancellationToken::new();
        let capture = || {
            crate::analysis::comparison::ComparisonSources::capture(
                engine.terrain(),
                engine.land_cover(),
                engine.population(),
            )
        };
        let start = capture();
        let path = engine
            .terrain()
            .cache_dir()
            .join("3dep13/USGS_13_n44w079.tif");
        assert!(
            path.canonicalize()
                .unwrap()
                .starts_with(engine.cache_root().canonicalize().unwrap())
        );
        let old_len = std::fs::metadata(&path).unwrap().len();
        let result = run_internal(&session, &req, &cancel, Some(&engine), || {
            // Same uniform surface, different source size. No manager update.
            tiff::encoder::TiffEncoder::new(std::fs::File::create(&path).unwrap())
                .unwrap()
                .new_image::<tiff::encoder::colortype::Gray32Float>(3, 3)
                .unwrap()
                .write_data(&[120.; 9])
                .unwrap();
        });
        assert_ne!(old_len, std::fs::metadata(&path).unwrap().len());
        start.check(capture()).unwrap();
        assert!(
            req.coverage
                .as_ref()
                .unwrap()
                .validate_binding(&session, &engine)
                .is_err()
        );
        assert!(
            matches!(result,Err(ref e) if e.contains("coverage sources changed")),
            "{:?}",
            result.err()
        );
    }

    #[test]
    fn build_pairs_binding_rejects_a_different_study_snapshot_and_cancellation() {
        let (engine, session, req) = build_pairs_fixture(-5.);
        let coverage = req.coverage.as_ref().unwrap();
        let cancel = CancellationToken::new();
        let mut models = super::super::link::LinkEvaluationSettings::snapshot(&engine);
        let bind = |models: &super::super::link::LinkEvaluationSettings| {
            coverage.validate_study_binding(&session, &engine, models, &cancel)
        };
        bind(&models).unwrap();
        models.land_cover.enabled = !models.land_cover.enabled;
        assert!(bind(&models).unwrap_err().contains("model"));
        models.land_cover.enabled = !models.land_cover.enabled;
        models.propagation.model = crate::engine::propagation::PropagationModel::ItuRP1812Complete;
        assert!(bind(&models).unwrap_err().contains("model"));
        cancel.cancel();
        assert_eq!(
            bind(&models).unwrap_err(),
            cancel.check().unwrap_err().to_string()
        );
    }

    #[test]
    fn build_pairs_facilities_keep_frozen_settings() {
        use crate::engine::propagation::PropagationModel;
        let (mut engine, session, _req) = build_pairs_fixture(-5.);
        let cancel = CancellationToken::new();
        let a = session.mesh.resolve_node(3).unwrap();
        let b = session.mesh.resolve_node(7).unwrap();
        let frozen = super::super::link::LinkEvaluationSettings::snapshot(&engine);
        let mut other = frozen.propagation.clone();
        other.model = PropagationModel::ItuRP1812Complete;
        other.p1812_complete = None;
        engine.set_test_propagation(other);
        let live = facility_path(&session, &engine, &a, &b, None, &cancel);
        let fixed = facility_path(&session, &engine, &a, &b, Some(&frozen), &cancel);
        engine.set_test_propagation(frozen.propagation.clone());
        assert!(live.is_err());
        assert!(fixed.unwrap().forward.fade_margin_db.is_finite());
        cancel.cancel();
        assert!(facility_path(&session, &engine, &a, &b, Some(&frozen), &cancel).is_err());
    }

    #[test]
    fn build_pairs_source_change_between_coverage_and_links() {
        let (engine, session, req) = build_pairs_fixture(-5.);
        let cancel = CancellationToken::new();
        let run = || run_with_engine(&session, &req, &cancel, &engine).unwrap();
        let AnalysisOutcome::CompareBuilds { report: before } = run().outcome else {
            panic!()
        };
        let changed = run_internal(&session, &req, &cancel, Some(&engine), || {
            let config = engine.terrain().config();
            engine.terrain().update_config(config);
        });
        let AnalysisOutcome::CompareBuilds { report: after } = run().outcome else {
            panic!()
        };
        assert_eq!(before.link_digest, after.link_digest);
        assert!(matches!(changed,Err(ref e) if e.contains("sources changed")));
    }

    #[test]
    fn build_pairs_receiver_noise_required_unless_measured() {
        for measured in [true, false] {
            let (engine, session, mut req) = build_pairs_noise_fixture(-5., Some(measured));
            assert!(session.mesh.link_count() > 0);
            let solve = |r: &AnalysisRequest| {
                run_with_engine(&session, r, &CancellationToken::new(), &engine)
            };
            let builds = solve(&req);
            req.builds.service = crate::analysis::assumptions::ServiceObjective::Local;
            solve(&req).unwrap();
            req.kind = AnalysisKind::GroupOutage;
            req.candidate_ids.clear();
            req.risk_groups = vec!["tower".into()];
            let outages = solve(&req);
            for result in [builds, outages] {
                if measured {
                    result.unwrap();
                } else {
                    assert!(
                        matches!(result,Err(ref e) if e.contains("receiver noise")),
                        "{:?}",
                        result.err()
                    );
                }
            }
        }
    }
    #[test]
    fn build_pairs_cutoff_and_local_without_a_solve() {
        let (engine, mut session, mut req) = build_pairs_fixture(5.);
        let cancel = CancellationToken::new();
        let calls = std::cell::Cell::new(0);
        let interrupted =
            req.coverage
                .as_ref()
                .unwrap()
                .validate_binding_current(&session, &engine, || {
                    calls.set(calls.get() + 1);
                    calls.get() < 2
                });
        assert!(interrupted.unwrap_err().contains("cancelled"));
        assert_eq!(calls.get(), 2);
        let err = run_with_engine(&session, &req, &cancel, &engine).unwrap_err();
        assert!(
            err.contains("5") && err.contains("0") && err.contains("cutoff"),
            "{err}"
        );
        req.builds.service = crate::analysis::assumptions::ServiceObjective::Local;
        session.mesh.clear_links();
        session.mesh.network_link_cache = None;
        let report = run_with_engine(&session, &req, &cancel, &engine).unwrap();
        let AnalysisOutcome::CompareBuilds { report } = report.outcome else {
            panic!()
        };
        assert_eq!(report.rows.len(), 2);
        assert!(report.link_receipt.is_none());
    }

    #[test]
    fn build_pairs_missing_bridge_and_shared_outage_evidence() {
        use crate::graph::link_results::{PairOutcome, PairRecord, UnavailableReason};
        let (engine, mut session, mut req) = build_pairs_fixture(-5.);
        let cancel = CancellationToken::new();
        let solve = |s: &Session, r: &AnalysisRequest| run_with_engine(s, r, &cancel, &engine);
        let AnalysisOutcome::CompareBuilds { report } = solve(&session, &req).unwrap().outcome
        else {
            panic!()
        };
        let receipt = report.link_receipt.unwrap();
        assert_eq!(receipt.checked_directions, 6);
        assert_eq!(receipt.retention_cutoff_db, -5.);
        assert!(report.study.receipt.is_some());
        let original = session.mesh.clone();
        let mut state = session.mesh.to_state();
        let before = state.links.len();
        state
            .links
            .retain(|link| !(link.source_id == 3 && link.target_id == 7));
        assert_eq!(state.links.len() + 1, before);
        session.mesh = MeshNetwork::from_state(state);
        assert!(solve(&session, &req).unwrap_err().contains("Solve links"));
        session.mesh = original;
        session
            .mesh
            .network_link_cache
            .as_mut()
            .unwrap()
            .append(vec![PairRecord {
                source: 3,
                target: 7,
                outcome: PairOutcome::Unavailable {
                    reason: UnavailableReason::IncompleteData,
                },
            }]);
        assert!(solve(&session, &req).unwrap_err().contains("3"));
        req.kind = AnalysisKind::GroupOutage;
        req.candidate_ids.clear();
        req.risk_groups = vec!["tower".into()];
        assert!(solve(&session, &req).unwrap_err().contains("3"));
    }

    #[test]
    fn an_unsolved_network_is_refused_with_the_reason() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "Hub", true));
        let session = session_with(mesh);
        let error = run(
            &session,
            &AnalysisRequest::new(AnalysisKind::BackboneConnectivity),
            &CancellationToken::new(),
        )
        .unwrap_err();
        assert!(error.contains("solve_links"), "{error}");
    }

    #[test]
    fn an_analysis_needing_a_backbone_says_so_when_none_is_marked() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "A", false));
        mesh.add_node(node(2, "B", false));
        mesh.add_link(link(1, 2, 20.0));
        mesh.add_link(link(2, 1, 20.0));
        let session = session_with(mesh);
        let error = run(
            &session,
            &AnalysisRequest::new(AnalysisKind::BackboneConnectivity),
            &CancellationToken::new(),
        )
        .unwrap_err();
        assert!(error.contains("is_backbone"), "{error}");
    }

    #[test]
    fn a_connected_chain_reports_everything_reachable() {
        let session = session_with(chain());
        let report = run(
            &session,
            &AnalysisRequest::new(AnalysisKind::BackboneConnectivity),
            &CancellationToken::new(),
        )
        .unwrap();
        match &report.outcome {
            AnalysisOutcome::BackboneConnectivity {
                all_connected,
                unreachable,
                ..
            } => {
                assert!(all_connected, "{}", report.summary);
                assert!(unreachable.is_empty());
            }
            other => panic!("wrong outcome: {other:?}"),
        }
        assert!(report.summary.contains("two-way"), "{}", report.summary);
    }

    #[test]
    fn the_middle_of_a_chain_is_reported_as_critical_by_name() {
        let session = session_with(chain());
        let report = run(
            &session,
            &AnalysisRequest::new(AnalysisKind::CriticalNodes),
            &CancellationToken::new(),
        )
        .unwrap();
        match &report.outcome {
            AnalysisOutcome::CriticalNodes { critical_nodes, .. } => {
                assert!(
                    critical_nodes.iter().any(|node| node.node.name == "Middle"),
                    "{critical_nodes:?}"
                );
            }
            other => panic!("wrong outcome: {other:?}"),
        }
    }

    #[test]
    fn a_route_is_reported_as_named_hops_not_indices() {
        let session = session_with(chain());
        let mut request = AnalysisRequest::new(AnalysisKind::BestRoute);
        request.source = Some(1);
        request.destination = Some(3);
        let report = run(&session, &request, &CancellationToken::new()).unwrap();
        match &report.outcome {
            AnalysisOutcome::BestRoute { route } => {
                let route = route.as_ref().expect("a route exists along the chain");
                let names: Vec<&str> = route.hops.iter().map(|hop| hop.name.as_str()).collect();
                assert_eq!(names, vec!["Hub", "Middle", "Leaf"]);
                assert_eq!(route.hop_count, 2);
            }
            other => panic!("wrong outcome: {other:?}"),
        }
    }

    #[test]
    fn a_route_analysis_without_endpoints_is_refused() {
        let session = session_with(chain());
        let error = run(
            &session,
            &AnalysisRequest::new(AnalysisKind::BestRoute),
            &CancellationToken::new(),
        )
        .unwrap_err();
        assert!(error.contains("source"), "{error}");
    }

    #[test]
    fn a_route_to_itself_is_refused() {
        let session = session_with(chain());
        let mut request = AnalysisRequest::new(AnalysisKind::BestRoute);
        request.source = Some(1);
        request.destination = Some(1);
        assert!(run(&session, &request, &CancellationToken::new()).is_err());
    }

    #[test]
    fn an_endpoint_outside_the_analysis_is_named_as_such() {
        let session = session_with(chain());
        let mut request = AnalysisRequest::new(AnalysisKind::BestRoute);
        request.source = Some(1);
        request.destination = Some(99);
        let error = run(&session, &request, &CancellationToken::new()).unwrap_err();
        assert!(error.contains("not part of this analysis"), "{error}");
    }

    #[test]
    fn a_high_margin_requirement_can_break_a_route_that_exists_at_zero() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "Hub", true));
        mesh.add_node(node(2, "Far", false));
        // A link that closes, but only just.
        mesh.add_link(link(1, 2, 3.0));
        mesh.add_link(link(2, 1, 3.0));
        let session = session_with(mesh);

        let mut permissive = AnalysisRequest::new(AnalysisKind::BestRoute);
        permissive.source = Some(1);
        permissive.destination = Some(2);
        permissive.minimum_margin_db = 0.0;
        let found = run(&session, &permissive, &CancellationToken::new()).unwrap();
        assert!(matches!(
            found.outcome,
            AnalysisOutcome::BestRoute { route: Some(_) }
        ));

        let mut strict = permissive.clone();
        strict.minimum_margin_db = 15.0;
        let missing = run(&session, &strict, &CancellationToken::new()).unwrap();
        assert!(matches!(
            missing.outcome,
            AnalysisOutcome::BestRoute { route: None }
        ));
    }

    #[test]
    fn losing_the_middle_of_a_chain_cuts_off_the_leaf() {
        let session = session_with(chain());
        let mut request = AnalysisRequest::new(AnalysisKind::NodeFailure);
        request.failed_node = Some(2);
        let report = run(&session, &request, &CancellationToken::new()).unwrap();
        match &report.outcome {
            AnalysisOutcome::NodeFailure {
                failed_node,
                newly_disconnected,
            } => {
                assert_eq!(failed_node.name, "Middle");
                assert!(
                    newly_disconnected.iter().any(|node| node.name == "Leaf"),
                    "{newly_disconnected:?}"
                );
            }
            other => panic!("wrong outcome: {other:?}"),
        }
        assert!(report.summary.contains("Leaf"), "{}", report.summary);
    }

    #[test]
    fn every_report_states_the_margin_it_used() {
        let session = session_with(chain());
        let mut request = AnalysisRequest::new(AnalysisKind::BackboneConnectivity);
        request.minimum_margin_db = 12.0;
        let report = run(&session, &request, &CancellationToken::new()).unwrap();
        assert!(
            report
                .assumptions
                .iter()
                .any(|line| line.contains("12.0 dB")),
            "{:?}",
            report.assumptions
        );
    }

    #[test]
    fn every_kind_and_goal_round_trips_through_its_slug() {
        for kind in AnalysisKind::ALL {
            assert_eq!(AnalysisKind::from_slug(kind.slug()), Some(kind));
        }
        for goal in RouteGoal::ALL {
            assert_eq!(RouteGoal::from_slug(goal.slug()), Some(goal));
        }
        assert_eq!(AnalysisKind::from_slug("invented"), None);
        assert_eq!(RouteGoal::from_slug("invented"), None);
    }

    #[test]
    fn only_the_backbone_relative_analyses_require_a_hub() {
        assert!(AnalysisKind::BackboneConnectivity.needs_backbone());
        assert!(AnalysisKind::CriticalNodes.needs_backbone());
        assert!(AnalysisKind::NodeFailure.needs_backbone());
        assert!(!AnalysisKind::BestRoute.needs_backbone());
        assert!(!AnalysisKind::IndependentRoutes.needs_backbone());
        assert!(AnalysisKind::BestRoute.needs_endpoints());
        assert!(!AnalysisKind::CriticalNodes.needs_endpoints());
    }

    #[test]
    fn a_sweep_ranks_the_chain_middle_worst() {
        let session = session_with(chain());
        let report = run(
            &session,
            &AnalysisRequest::new(AnalysisKind::FullNMinusOne),
            &CancellationToken::new(),
        )
        .unwrap();
        match &report.outcome {
            AnalysisOutcome::FullNMinusOne {
                rows,
                scope_size,
                canceled,
                measured_service_loss,
            } => {
                assert!(*scope_size >= 3, "swept {scope_size} nodes");
                assert!(!canceled);
                assert!(!measured_service_loss, "no coverage was supplied");
                // The sweep measures backbone *service* lost, not articulation.
                // Hub is the only backbone node, so losing it strands the whole
                // chain; losing Middle strands only Leaf; losing Leaf strands
                // nobody. That ordering is the useful property.
                let ranking: Vec<&str> = rows.iter().map(|row| row.node.name.as_str()).collect();
                assert_eq!(ranking, vec!["Hub", "Middle", "Leaf"], "{rows:?}");
                let stranded: Vec<usize> = rows.iter().map(|row| row.newly_disconnected).collect();
                assert_eq!(stranded, vec![2, 1, 0], "{rows:?}");
            }
            other => panic!("wrong outcome: {other:?}"),
        }
    }

    #[test]
    fn a_sweep_without_coverage_says_the_ranking_is_topological() {
        let session = session_with(chain());
        let report = run(
            &session,
            &AnalysisRequest::new(AnalysisKind::FullNMinusOne),
            &CancellationToken::new(),
        )
        .unwrap();
        // Ranking by node count alone is a weaker answer than ranking by people
        // affected, and a caller should be told which one it got.
        assert!(report.summary.contains("coverage_id"), "{}", report.summary);
    }

    #[test]
    fn a_sweep_needs_a_backbone_like_the_other_reachability_analyses() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "A", false));
        mesh.add_node(node(2, "B", false));
        mesh.add_link(link(1, 2, 20.0));
        mesh.add_link(link(2, 1, 20.0));
        let session = session_with(mesh);
        let error = run(
            &session,
            &AnalysisRequest::new(AnalysisKind::FullNMinusOne),
            &CancellationToken::new(),
        )
        .unwrap_err();
        assert!(error.contains("is_backbone"), "{error}");
    }

    #[test]
    fn throughput_without_a_phy_rate_reports_unknown_rather_than_zero() {
        let session = session_with(chain());
        let mut request = AnalysisRequest::new(AnalysisKind::Throughput);
        request.source = Some(1);
        request.destination = Some(3);
        let report = run(&session, &request, &CancellationToken::new()).unwrap();
        match &report.outcome {
            AnalysisOutcome::Throughput {
                route,
                estimated_bps,
                ..
            } => {
                assert!(route.is_some(), "the chain has a route");
                // A zero here would read as "this route carries nothing", which is
                // a different claim from "the rate was never supplied".
                assert!(estimated_bps.is_none(), "{estimated_bps:?}");
            }
            other => panic!("wrong outcome: {other:?}"),
        }
        assert!(
            report.summary.contains("phy_rate_bps"),
            "{}",
            report.summary
        );
    }

    #[test]
    fn throughput_with_a_phy_rate_produces_an_estimate_and_names_its_limit() {
        let session = session_with(chain());
        let mut request = AnalysisRequest::new(AnalysisKind::Throughput);
        request.source = Some(1);
        request.destination = Some(3);
        request.phy_rate_bps = Some(250_000.0);
        let report = run(&session, &request, &CancellationToken::new()).unwrap();
        match &report.outcome {
            AnalysisOutcome::Throughput {
                estimated_bps,
                limiting_hop,
                ..
            } => {
                let bps = estimated_bps.expect("a rate was supplied");
                assert!(bps > 0.0, "{bps}");
                // Two hops sharing a medium cannot beat the raw rate.
                assert!(bps <= 250_000.0, "{bps}");
                // An edge index would mean nothing; the hop is named.
                if let Some(hop) = limiting_hop {
                    assert!(hop.contains(" to "), "{hop}");
                }
            }
            other => panic!("wrong outcome: {other:?}"),
        }
    }

    #[test]
    fn throughput_needs_endpoints() {
        let session = session_with(chain());
        let error = run(
            &session,
            &AnalysisRequest::new(AnalysisKind::Throughput),
            &CancellationToken::new(),
        )
        .unwrap_err();
        assert!(error.contains("source"), "{error}");
    }

    #[test]
    fn only_the_sweep_is_slow_enough_to_need_a_job() {
        assert!(AnalysisKind::FullNMinusOne.is_slow());
        assert!(AnalysisKind::FullNMinusOne.uses_coverage());
        for kind in [
            AnalysisKind::BackboneConnectivity,
            AnalysisKind::CriticalNodes,
            AnalysisKind::BestRoute,
            AnalysisKind::IndependentRoutes,
            AnalysisKind::NodeFailure,
            AnalysisKind::Throughput,
        ] {
            assert!(!kind.is_slow(), "{kind:?}");
            assert!(!kind.uses_coverage(), "{kind:?}");
        }
    }

    #[test]
    fn the_only_path_between_two_halves_is_reported_as_a_critical_link() {
        let session = session_with(chain());
        let report = run(
            &session,
            &AnalysisRequest::new(AnalysisKind::CriticalLinks),
            &CancellationToken::new(),
        )
        .unwrap();
        match &report.outcome {
            AnalysisOutcome::CriticalLinks { critical_links } => {
                // Every hop in a chain is the only path across its own break.
                assert!(!critical_links.is_empty(), "{critical_links:?}");
                let named: Vec<(&str, &str)> = critical_links
                    .iter()
                    .map(|link| (link.from.name.as_str(), link.to.name.as_str()))
                    .collect();
                assert!(
                    named.iter().any(|(from, to)| {
                        (*from == "Middle" && *to == "Leaf") || (*from == "Leaf" && *to == "Middle")
                    }),
                    "{named:?}"
                );
            }
            other => panic!("wrong outcome: {other:?}"),
        }
        assert!(
            report.summary.contains("single point"),
            "{}",
            report.summary
        );
    }

    #[test]
    fn critical_links_are_reported_weakest_first() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "Hub", true));
        mesh.add_node(node(2, "Strong", false));
        mesh.add_node(node(3, "Fragile", false));
        // Both are bridges; the fragile one should be named first, because a
        // bridge that is also marginal is the one to reinforce.
        for (source, target, snr) in [(1, 2, 25.0), (2, 1, 25.0), (1, 3, 2.0), (3, 1, 2.0)] {
            mesh.add_link(link(source, target, snr));
        }
        let session = session_with(mesh);
        let report = run(
            &session,
            &AnalysisRequest::new(AnalysisKind::CriticalLinks),
            &CancellationToken::new(),
        )
        .unwrap();
        match &report.outcome {
            AnalysisOutcome::CriticalLinks { critical_links } => {
                let margins: Vec<f32> = critical_links
                    .iter()
                    .map(|link| link.fade_margin_db)
                    .collect();
                let mut sorted = margins.clone();
                sorted.sort_by(f32::total_cmp);
                assert_eq!(margins, sorted, "weakest must come first");
            }
            other => panic!("wrong outcome: {other:?}"),
        }
    }

    #[test]
    fn a_route_names_its_weakest_hop_not_just_the_margin() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "Hub", true));
        mesh.add_node(node(2, "Middle", false));
        mesh.add_node(node(3, "Leaf", false));
        // The Middle-to-Leaf hop is the weak one.
        for (source, target, snr) in [(1, 2, 25.0), (2, 1, 25.0), (2, 3, 4.0), (3, 2, 4.0)] {
            mesh.add_link(link(source, target, snr));
        }
        let session = session_with(mesh);
        let mut request = AnalysisRequest::new(AnalysisKind::BestRoute);
        request.source = Some(1);
        request.destination = Some(3);
        let report = run(&session, &request, &CancellationToken::new()).unwrap();
        match &report.outcome {
            AnalysisOutcome::BestRoute { route } => {
                let route = route.as_ref().expect("a route exists");
                // A margin with no hop attached cannot be acted on.
                let hop = route
                    .weakest_hop
                    .as_ref()
                    .expect("the weakest hop is named");
                assert!(hop.contains("Middle") && hop.contains("Leaf"), "{hop}");
            }
            other => panic!("wrong outcome: {other:?}"),
        }
        assert!(
            report.summary.contains("Middle to Leaf"),
            "{}",
            report.summary
        );
    }

    #[test]
    fn a_network_with_no_single_point_of_failure_says_so() {
        // A triangle: every pair has an alternative path, so no link is a bridge.
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "A", true));
        mesh.add_node(node(2, "B", false));
        mesh.add_node(node(3, "C", false));
        for (source, target) in [(1, 2), (2, 1), (2, 3), (3, 2), (1, 3), (3, 1)] {
            mesh.add_link(link(source, target, 20.0));
        }
        let session = session_with(mesh);
        let report = run(
            &session,
            &AnalysisRequest::new(AnalysisKind::CriticalLinks),
            &CancellationToken::new(),
        )
        .unwrap();
        match &report.outcome {
            AnalysisOutcome::CriticalLinks { critical_links } => {
                assert!(critical_links.is_empty(), "{critical_links:?}");
            }
            other => panic!("wrong outcome: {other:?}"),
        }
        assert!(
            report.summary.contains("No single link"),
            "{}",
            report.summary
        );
    }
}
