//! Structured warnings emitted alongside analysis results.
//!
//! Analyses run on modeled RF data. A warning records where a number came from
//! a model or a default rather than a measurement, so a result can never be
//! read as more authoritative than its inputs. Per §26 of the network analysis
//! plan, an unavailable physical metric is reported, never silently zeroed.

/// One reason a result should be read with qualification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnalysisWarning {
    /// The fast N-1 scope expanded to cover directed service failures.
    FastSweepExpandedForOneWayLinks,
    /// At least one link exists in only one direction under the active policy.
    AsymmetricLinks { count: usize },
    /// Per-link success probability was derived from fade margin, not measured.
    SuccessProbabilityModeled { model: String },
    /// No per-link success probability is available at all.
    SuccessProbabilityMissing,
    /// No PHY rate is available, so airtime and goodput cannot be computed.
    PhyRateMissing { edges: usize },
    /// No channel assignment is available, so channel reuse cannot be modeled.
    ChannelPlanMissing,
    /// No interference model is available for the interference-aware estimate.
    InterferenceModelMissing,
    /// Links exist between nodes but carry no shared-risk metadata, so
    /// "risk-disjoint" can only be as strong as the groups that were entered.
    SharedRiskMetadataMissing,
    /// The same directed pair appeared more than once; the strongest was kept.
    DuplicateLinksCollapsed { count: usize },
    /// A link referenced a node that is not in the analysis snapshot.
    DanglingLinksDropped { count: usize },
    /// The network has more nodes than a snapshot can index; the highest project IDs were left
    /// out, and so were their links.
    NodesTruncated { dropped: usize, limit: usize },
    /// An exact (exponential) mode hit its bound and returned a conservative
    /// answer instead of the exact one.
    ExactModeAborted { reason: String },
    /// The result is a modeling estimate, not a packet-level simulation.
    ThroughputIsEstimate,
    /// Shared-risk independence was chosen greedily and is not proven optimal.
    RiskDisjointNotProvenOptimal,
    /// The analysis stopped early and the result covers only part of the scope.
    PartialResult { completed: usize, total: usize },
    /// No usable coverage raster was available, so coverage-weighted figures
    /// could not be produced at all.
    CoverageDataUnavailable,
    /// Some paths are unknown. Confirmed changes remain reportable.
    PartialCoverage,
    /// No population dataset was available for the covered area.
    PopulationDataUnavailable,
    /// The inventory was omitted, as distinct from a known empty inventory.
    FacilityDataUnavailable,
    /// The accepted solve omitted at least one participant.
    MissingContributors {
        nodes: Vec<crate::graph::models::NodeId>,
    },
}

impl std::fmt::Display for AnalysisWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FastSweepExpandedForOneWayLinks => write!(
                f,
                "Fast N-1 tested every enabled site because an accepted link works in only one direction."
            ),
            Self::AsymmetricLinks { count } => write!(
                f,
                "{count} link(s) are usable in one direction only; mutual-graph \
                 analyses ignore them"
            ),
            Self::SuccessProbabilityModeled { model } => write!(
                f,
                "Per-link success probability is estimated from fade margin ({model}), \
                 not measured"
            ),
            Self::SuccessProbabilityMissing => {
                write!(f, "No per-link success probability is available")
            }
            Self::PhyRateMissing { edges } => write!(
                f,
                "No PHY rate for {edges} link(s); airtime and goodput are unavailable"
            ),
            Self::ChannelPlanMissing => write!(
                f,
                "No channel assignment is available; every link is assumed to share airtime"
            ),
            Self::InterferenceModelMissing => write!(
                f,
                "No interference prediction is available; conflicts come from topology and \
                 radio sharing only"
            ),
            Self::SharedRiskMetadataMissing => write!(
                f,
                "No shared-risk groups are defined; risk-disjoint results reduce to \
                 graph disjointness"
            ),
            Self::DuplicateLinksCollapsed { count } => write!(
                f,
                "{count} duplicate directed link(s) collapsed to the strongest of each pair"
            ),
            Self::DanglingLinksDropped { count } => write!(
                f,
                "{count} link(s) referenced nodes outside the analysis set and were dropped"
            ),
            Self::NodesTruncated { dropped, limit } => write!(
                f,
                "{dropped} node(s) beyond the analysis limit of {limit} were left out, highest \
                 node IDs first, along with their links; results cover only the rest"
            ),
            Self::ExactModeAborted { reason } => {
                write!(f, "Exact mode returned a conservative bound: {reason}")
            }
            Self::ThroughputIsEstimate => write!(
                f,
                "Throughput is a model estimate, not a packet-level simulation"
            ),
            Self::RiskDisjointNotProvenOptimal => write!(
                f,
                "The risk-disjoint route set was selected from a bounded candidate pool and \
                 is not proven maximal"
            ),
            Self::PartialResult { completed, total } => {
                write!(
                    f,
                    "Partial result: {completed} of {total} scenarios evaluated"
                )
            }
            Self::PartialCoverage => write!(
                f,
                "Some radio paths lack a direction. Only confirmed changes count. Check local terrain and solve all enabled radios together."
            ),
            Self::CoverageDataUnavailable => write!(
                f,
                "Two-way coverage evidence is unavailable, so coverage and population impact could not be measured. Use Solve together in Analysis Results or start_coverage in two-way mode for all enabled radios, including hidden ones. Check local terrain for missing paths."
            ),
            Self::MissingContributors { nodes } => {
                let shown = nodes.len().min(12);
                write!(
                    f,
                    "Coverage omitted {} required radio(s), including IDs {:?}. Solve all enabled radios together.",
                    nodes.len(),
                    &nodes[..shown]
                )
            }
            Self::FacilityDataUnavailable => {
                write!(f, "Add a facility inventory to measure facility service.")
            }
            Self::PopulationDataUnavailable => write!(
                f,
                "Population is unavailable for some or all affected cells. Load population data for the study area."
            ),
        }
    }
}

/// Adds `warning` unless an equal one is already present, so a per-edge check
/// in a loop cannot produce thousands of identical entries.
pub fn push_unique(warnings: &mut Vec<AnalysisWarning>, warning: AnalysisWarning) {
    if !warnings.contains(&warning) {
        warnings.push(warning);
    }
}
