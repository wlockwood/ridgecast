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
use crate::analysis::builder::{SnapshotOptions, build_snapshot, margin_policy};
use crate::analysis::jobs::CancellationToken;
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
    /// End-to-end throughput along a route, accounting for contention.
    Throughput,
    /// Which facilities in the authored inventory stay served by the backbone, optionally with
    /// one named node failed.
    FacilityService,
    /// Scores proposed new sites (`candidate_ids`) by what adding them would improve.
    RankCandidates,
}

impl AnalysisKind {
    pub const ALL: [Self; 10] = [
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
        matches!(self, Self::FullNMinusOne | Self::RankCandidates)
    }

    /// Whether this analysis is slow enough to be worth running as a job.
    ///
    /// The sweep re-runs reachability once per candidate failure, so it scales
    /// with the node count and can take minutes on a real network.
    pub fn is_slow(self) -> bool {
        matches!(
            self,
            Self::FullNMinusOne | Self::FacilityService | Self::RankCandidates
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
    pub fn new(kind: AnalysisKind) -> Self {
        Self {
            candidate_ids: Vec::new(),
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
    FacilityService {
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
    run_internal(session, request, cancel, None)
}

/// Like [`run`], but with an engine for RF facility evaluation, coverage-binding validation, and
/// the engine's propagation settings (held fixed for the duration of the run).
pub fn run_with_engine(
    session: &Session,
    request: &AnalysisRequest,
    cancel: &CancellationToken,
    engine: &super::Engine,
) -> Result<AnalysisReport, String> {
    run_internal(session, request, cancel, Some(engine))
}

fn run_internal(
    session: &Session,
    request: &AnalysisRequest,
    cancel: &CancellationToken,
    engine: Option<&super::Engine>,
) -> Result<AnalysisReport, String> {
    let _settings = engine
        .map(|engine| crate::engine::propagation::enter_settings_snapshot(engine.propagation()));
    if let (Some(coverage), Some(engine)) = (&request.coverage, engine) {
        coverage.validate_binding(session, engine)?;
    }
    let (resolved, resolved_profile) =
        resolve_request(request, session.mesh.config.analysis_profile.as_ref())?;
    let request = &resolved;
    cancel.check().map_err(|e| e.to_string())?;
    if session.mesh.links().next().is_none() {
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
    let (snapshot, mut warnings) = build_snapshot(&session.mesh, &options);
    if let Some(artifact) = &request.coverage {
        let (index, _) = crate::analysis::coverage::build_coverage_index(
            &artifact.cells,
            &snapshot,
            &margin_policy(request.minimum_margin_db),
        );
        if !index.has_two_way_inputs() {
            warnings.push(crate::analysis::warnings::AnalysisWarning::CoverageDataUnavailable);
        }
    }
    if snapshot.nodes.is_empty() {
        return Err("no nodes qualified for analysis in this network".to_string());
    }

    let backbone: Vec<NodeIx> = snapshot
        .nodes
        .iter()
        .filter(|node| node.is_backbone)
        .map(|node| node.ix)
        .collect();
    if request.kind.needs_backbone() && backbone.is_empty() {
        return Err(format!(
            "{} is defined relative to the backbone, and no node in this network is marked as a \
             backbone hub. Mark at least one with update_node is_backbone: true.",
            request.kind.slug()
        ));
    }

    let policy = margin_policy(request.minimum_margin_db);
    let facilities = if matches!(
        request.kind,
        AnalysisKind::FacilityService | AnalysisKind::RankCandidates
    ) {
        crate::analysis::facilities::resolve_inventory(
            &session.mesh,
            &snapshot,
            request.minimum_margin_db,
            cancel,
            |site, receiver| {
                let engine = engine
                    .ok_or_else(|| "RF facility evaluation requires an engine".to_string())?;
                let report = super::link::evaluate_link(
                    engine,
                    site,
                    receiver,
                    session.mesh.frequency_mhz,
                    super::link::ReferenceLevel::NoiseFloor,
                    &session.mesh.config.ambient_noise,
                )?;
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
        AnalysisKind::FacilityService => {
            let baseline = crate::analysis::sweep::backbone_service_state(
                &snapshot,
                &policy,
                &vec![false; snapshot.nodes.len()],
                &backbone,
                request.direction,
            );
            let mut excluded = vec![false; snapshot.nodes.len()];
            if let Some(failed) = request.failed_node {
                excluded[usize::from(index_of(&snapshot, failed)?)] = true;
            }
            let after = crate::analysis::sweep::backbone_service_state(
                &snapshot,
                &policy,
                &excluded,
                &backbone,
                request.direction,
            );
            let statuses = facilities
                .as_ref()
                .map(|index| index.statuses(&baseline.connected, &after.connected));
            let lost = statuses
                .as_ref()
                .map(|rows| {
                    rows.iter()
                        .filter(|row| {
                            row.baseline_served == Some(true) && row.surviving_served == Some(false)
                        })
                        .map(|row| format!("{} [{}]", row.name, row.id))
                        .collect()
                })
                .unwrap_or_default();
            AnalysisOutcome::FacilityService {
                failed_node: request
                    .failed_node
                    .map(|id| index_of(&snapshot, id).map(|ix| named(&snapshot, ix)))
                    .transpose()?,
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
            let built = request
                .coverage
                .as_ref()
                .map(|artifact| {
                    crate::analysis::coverage::build_coverage_index(
                        &artifact.cells,
                        &snapshot,
                        &policy,
                    )
                })
                .filter(|(index, _)| index.has_two_way_inputs());
            let pair = match (request.source, request.destination) {
                (Some(a), Some(b)) => Some((index_of(&snapshot, a)?, index_of(&snapshot, b)?)),
                _ => None,
            };
            let candidates = crate::analysis::candidates::rank_candidates_with_options(
                &snapshot,
                &request.candidate_ids,
                crate::analysis::candidates::CandidateInputs {
                    coverage: built.as_ref().map(|(index, _)| index),
                    cell_centers: built.as_ref().map(|(_, centers)| centers.as_slice()),
                    population: request.population.as_deref(),
                    hex_resolution_m: request.coverage.as_ref().and_then(|artifact| {
                        crate::analysis::coverage::retained_hex_resolution_m(&artifact.cells)
                    }),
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
        AnalysisKind::NodeFailure => node_failure(&snapshot, &policy, request)?,
        AnalysisKind::FullNMinusOne => {
            full_n_minus_one(&snapshot, &policy, request, &backbone, cancel)?
        }
        AnalysisKind::Throughput => throughput(&snapshot, &policy, request, cancel)?,
    };

    let summary = describe(&outcome);
    Ok(AnalysisReport {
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
            "the links analysed are whatever was last solved for this network, and are stale if \
             any node has moved since"
                .to_string(),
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
) -> Result<AnalysisOutcome, String> {
    let failed = request
        .failed_node
        .ok_or_else(|| "this analysis needs the node whose failure to simulate".to_string())?;
    let failed_ix = index_of(snapshot, failed)?;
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
    cancel: &CancellationToken,
) -> Result<AnalysisOutcome, String> {
    let options = crate::analysis::sweep::FailureOptions {
        backbone: backbone.to_vec(),
        direction: request.direction,
    };

    // Built here rather than passed in: the index has to be keyed to this
    // snapshot's node indices, and a stale one would attribute service loss to
    // the wrong sites.
    let built = request
        .coverage
        .as_ref()
        .map(|artifact| {
            crate::analysis::coverage::build_coverage_index(&artifact.cells, snapshot, policy)
        })
        .filter(|(index, _)| index.has_two_way_inputs());
    let measured_service_loss = built.is_some();
    // The caller's manager, never a fresh one: see `AnalysisRequest::population`.
    let population = request.population.as_deref();

    let result = crate::analysis::sweep::n_minus_one_sweep(
        snapshot,
        policy,
        &options,
        &if request.sweep_articulation_only {
            crate::analysis::sweep::SweepScope::ArticulationPointsOnly
        } else {
            crate::analysis::sweep::SweepScope::AllNodes
        },
        built.as_ref().map(|(index, _)| index),
        built.as_ref().map(|(_, centers)| centers.as_slice()),
        population,
        cancel,
        &|_completed| {},
    )
    .map_err(|error| format!("{error:?}"))?;

    let mut rows: Vec<FailureImpact> = result
        .rows
        .iter()
        .map(|row| FailureImpact {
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
        AnalysisOutcome::FacilityService {
            facilities,
            facilities_lost,
            ..
        } => format!(
            "{} facilities; {} known service losses.",
            facilities
                .as_ref()
                .map_or("Inventory unavailable".into(), |rows| rows
                    .len()
                    .to_string()),
            facilities_lost.len()
        ),
        AnalysisOutcome::RankCandidates { candidates } => format!(
            "{} independently evaluated candidates, normalized within this run.",
            candidates.len()
        ),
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
            if !measured_service_loss {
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
            ..
        } = report.outcome
        else {
            panic!("expected facilities")
        };
        assert_eq!(rows[0].baseline_served, Some(true));
        assert_eq!(rows[0].surviving_served, Some(false));
        assert_eq!(facilities_lost, vec!["Hospital, North [hospital]"]);
        let csv = crate::analysis::facilities::export_service_csv(&rows);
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
