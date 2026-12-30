//! Shared menu, submission and frozen-worker checks. Optional evidence never
//! blocks a graph computation. No terrain or raster work runs in preflight.
use super::{
    evidence::{
        CoverageEvidence, CoverageNeed, CoverageSource, validate_coverage, validate_source,
    },
    jobs::{AnalysisError, CancellationToken},
    population_weights::ServiceGrid,
    snapshot::{LinkPolicy, NetworkSnapshot, NodeIx},
    warnings::{AnalysisWarning, push_unique},
};
use crate::graph::{
    models::{NodeId, NodeProfile, NodeType},
    routing::MeshNetwork,
};
use std::collections::HashSet;

pub const MAX_CANDIDATES: usize = 512;

#[derive(Default)]
pub struct AnalysisNeed<'a> {
    pub backbone: bool,
    pub require_target: bool,
    pub target: Option<NodeId>,
    pub candidates: Option<&'a [NodeId]>,
    pub require_route: bool,
    pub route: (Option<NodeId>, Option<NodeId>),
    pub service: bool,
    pub coverage: Option<&'a CoverageNeed>,
    /// None for analyses that do not use the inventory.
    pub facilities: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnalysisField {
    Backbone,
    FailedNode,
    Candidates,
    Route,
    Coverage,
    Contributors,
    Population,
    Facilities,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repair {
    SelectRadio,
    MarkHub,
    SelectCandidates,
    SetEndpoints,
    SolveTogether,
    LoadPopulation,
    EditFacilities,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisIssue {
    pub field: AnalysisField,
    pub nodes: Vec<NodeId>,
    pub repair: Repair,
    pub message: &'static str,
}

impl std::fmt::Display for AnalysisIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)?;
        if !self.nodes.is_empty() {
            write!(f, " Nodes {:?}", self.nodes)?;
        }
        Ok(())
    }
}

pub fn describe(issues: &[AnalysisIssue]) -> String {
    issues
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Default)]
pub struct ValidatedInputs {
    pub failed: Option<NodeIx>,
    pub route: Option<(NodeIx, NodeIx)>,
    pub omissions: Vec<AnalysisIssue>,
}

pub fn participant(node: &NodeProfile) -> bool {
    node.enabled && node.node_type != NodeType::Marker
}

/// A menu never builds the dense graph. The same selection checks run again
/// against the worker snapshot, including its node limit.
pub fn preflight(mesh: &MeshNetwork, need: &AnalysisNeed<'_>) -> Result<(), Vec<AnalysisIssue>> {
    validate_nodes(
        need,
        || {
            mesh.nodes()
                .any(|node| participant(node) && node.is_backbone)
        },
        |id| {
            mesh.get_node(id)
                .filter(|n| participant(n))
                .map(|n| n.is_backbone)
        },
    )
}

fn validate_nodes(
    need: &AnalysisNeed<'_>,
    has_hub: impl FnOnce() -> bool,
    lookup: impl Fn(NodeId) -> Option<bool>,
) -> Result<(), Vec<AnalysisIssue>> {
    use AnalysisField::*;
    use Repair::*;
    let mut issues = Vec::new();
    let mut reject = |field, nodes, repair, message| {
        issues.push(AnalysisIssue {
            field,
            nodes,
            repair,
            message,
        })
    };
    let missing = "Selected radio is not part of this analysis. Choose an enabled radio. Deleted nodes, disabled nodes and markers are excluded.";
    if (need.backbone || need.candidates.is_some()) && !has_hub() {
        reject(
            Backbone,
            vec![],
            MarkHub,
            "Mark at least one enabled radio as a backbone hub (is_backbone).",
        );
    }
    if let Some(id) = need.target {
        if lookup(id).is_none() {
            reject(FailedNode, vec![id], SelectRadio, missing);
        }
    } else if need.require_target {
        reject(
            FailedNode,
            vec![],
            SelectRadio,
            "Select one enabled radio as the failed node.",
        );
    }
    let mut proposed = HashSet::new();
    if let Some(ids) = need.candidates {
        if ids.is_empty() || ids.len() > MAX_CANDIDATES {
            reject(
                Candidates,
                vec![],
                SelectCandidates,
                "Select 1 to 512 unique candidate radios.",
            );
        } else {
            for &id in ids {
                if !proposed.insert(id) {
                    reject(
                        Candidates,
                        vec![id],
                        SelectCandidates,
                        "Candidate radios must be unique.",
                    );
                } else {
                    match lookup(id) {
                        None => reject(Candidates, vec![id], SelectCandidates, missing),
                        Some(true) => reject(
                            Candidates,
                            vec![id],
                            SelectCandidates,
                            "Remove backbone hubs from the proposed candidates.",
                        ),
                        Some(false) => {}
                    }
                }
            }
        }
    }
    match need.route {
        (None, None) if !need.require_route => {}
        (Some(a), Some(b)) if a != b => {
            for id in [a, b] {
                if lookup(id).is_none() {
                    reject(Route, vec![id], SetEndpoints, missing);
                } else if proposed.contains(&id) {
                    reject(
                        Route,
                        vec![id],
                        SetEndpoints,
                        "Choose route endpoints outside the proposed set.",
                    );
                }
            }
        }
        pair => reject(
            Route,
            [pair.0, pair.1].into_iter().flatten().collect(),
            SetEndpoints,
            "Select a distinct source and destination for the route.",
        ),
    }
    if issues.is_empty() {
        Ok(())
    } else {
        Err(issues)
    }
}

pub fn validate_request(
    snapshot: &NetworkSnapshot,
    need: &AnalysisNeed<'_>,
    evidence: Option<&CoverageEvidence<'_>>,
) -> Result<ValidatedInputs, Vec<AnalysisIssue>> {
    let eligible = |n: &super::snapshot::AnalysisNode| n.enabled && !n.is_marker;
    let find = |id| {
        snapshot
            .node_project_ids
            .binary_search(&id)
            .ok()
            .and_then(|i| snapshot.nodes.get(i))
            .filter(|n| eligible(n) && n.project_id == id)
    };
    validate_nodes(
        need,
        || snapshot.nodes.iter().any(|n| eligible(n) && n.is_backbone),
        |id| find(id).map(|n| n.is_backbone),
    )?;
    let index = |id| find(id).map(|n| n.ix);
    let mut result = ValidatedInputs {
        failed: need.target.and_then(index),
        route: need
            .route
            .0
            .and_then(index)
            .zip(need.route.1.and_then(index)),
        omissions: Vec::new(),
    };
    if need.service {
        let usable = evidence.zip(need.coverage).filter(|(ev, expected)| {
            expected.contributors == snapshot.node_project_ids
                && validate_coverage(ev, expected).is_ok()
        });
        if usable.is_none_or(|(ev, _)| ev.domain.missing_directions != 0) {
            result.omissions.push(AnalysisIssue {
                field: AnalysisField::Coverage, nodes: snapshot.node_project_ids.to_vec(),
                repair: Repair::SolveTogether, message: "Complete service totals need two-way coverage for all enabled radios together.",
            });
        } else if usable.is_some_and(|(ev, _)| ev.domain.grid.population.is_none()) {
            result.omissions.push(AnalysisIssue {
                field: AnalysisField::Population,
                nodes: vec![],
                repair: Repair::LoadPopulation,
                message: "Load population data for the study area.",
            });
        }
    }
    if need.facilities == Some(false) {
        result.omissions.push(AnalysisIssue {
            field: AnalysisField::Facilities,
            nodes: vec![],
            repair: Repair::EditFacilities,
            message: "Add a facility inventory to measure facility service.",
        });
    }
    Ok(result)
}

/// Keep all aligned masks, including partial paths. Existing total-only
/// consumers must explicitly request the compatible view.
pub struct PreparedService<'a> {
    pub inputs: ValidatedInputs,
    pub evidence: Option<CoverageEvidence<'a>>,
}

/// One copy per report, independent of the number of sweep rows.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ServiceStudy {
    pub schema: u32,
    pub direction: super::sweep::ServiceDirection,
    pub minimum_margin_db_tenths: i16,
    pub contributors: Option<std::sync::Arc<[NodeId]>>,
    pub omitted_contributors: Vec<NodeId>,
    pub receipt: Option<crate::jobs::ServiceReceipt>,
    pub extent: Option<crate::headless::session::Bounds>,
    pub missing_directions: Option<usize>,
}

impl PreparedService<'_> {
    pub fn study(
        &self,
        direction: super::sweep::ServiceDirection,
        policy: &LinkPolicy,
    ) -> ServiceStudy {
        let evidence = self.evidence.as_ref();
        ServiceStudy {
            schema: 2,
            direction,
            minimum_margin_db_tenths: policy.minimum_margin_db_tenths,
            contributors: evidence.map(|ev| ev.source.contributors.clone()),
            omitted_contributors: self
                .inputs
                .omissions
                .iter()
                .filter(|issue| issue.field == AnalysisField::Contributors)
                .flat_map(|issue| issue.nodes.iter().copied())
                .collect(),
            receipt: evidence.and_then(|ev| ev.source.outcome.service),
            extent: evidence.map(|ev| ev.domain.extent),
            missing_directions: evidence.map(|ev| ev.domain.missing_directions),
        }
    }

    pub fn report_grid(&self, warnings: &mut Vec<AnalysisWarning>) -> Option<&ServiceGrid> {
        for issue in &self.inputs.omissions {
            let warning = match issue.field {
                AnalysisField::Coverage if self.evidence.is_some() => {
                    AnalysisWarning::PartialCoverage
                }
                AnalysisField::Coverage => AnalysisWarning::CoverageDataUnavailable,
                AnalysisField::Contributors => AnalysisWarning::MissingContributors {
                    nodes: issue.nodes.clone(),
                },
                AnalysisField::Population => AnalysisWarning::PopulationDataUnavailable,
                AnalysisField::Facilities => AnalysisWarning::FacilityDataUnavailable,
                _ => continue,
            };
            push_unique(warnings, warning);
        }
        self.evidence.as_ref().map(|ev| &ev.domain.grid)
    }

    pub fn complete_grid(&self, warnings: &mut Vec<AnalysisWarning>) -> Option<&ServiceGrid> {
        let grid = self.report_grid(warnings);
        if self.inputs.omissions.iter().any(|issue| {
            matches!(
                issue.field,
                AnalysisField::Coverage | AnalysisField::Contributors
            )
        }) {
            return None;
        }
        grid.filter(|grid| !grid.index.has_omissions())
    }
}

pub fn prepare_service<'a, 'b>(
    snapshot: &NetworkSnapshot,
    mut need: AnalysisNeed<'b>,
    run: Option<(CoverageSource, &'b CoverageNeed, &'a [crate::jobs::HexCell])>,
    policy: &LinkPolicy,
    manager: Option<&crate::engine::population::PopulationManager>,
    cancel: &CancellationToken,
) -> Result<PreparedService<'a>, AnalysisError> {
    cancel.check()?;
    let mut evidence = None;
    let mut omitted = Vec::new();
    if need.service
        && let Some((source, expected, cells)) = run
    {
        need.coverage = Some(expected);
        // Reject stale or subset solves before allocating any masks. Keep
        // even an entirely unknown domain available for qualified reporting.
        if expected.contributors == snapshot.node_project_ids
            && validate_source(&source, cells.len(), expected).is_ok()
        {
            match CoverageEvidence::build(source, cells, snapshot, policy, manager, cancel) {
                Ok(ev) => evidence = Some(ev),
                Err(AnalysisError::MissingData(_)) => {}
                Err(error) => return Err(error),
            }
        } else if source.contributors.len() < snapshot.nodes.len() {
            let present: HashSet<_> = source.contributors.iter().copied().collect();
            omitted.extend(
                snapshot
                    .node_project_ids
                    .iter()
                    .copied()
                    .filter(|id| !present.contains(id)),
            );
        }
    }
    let mut inputs = validate_request(snapshot, &need, evidence.as_ref())
        .map_err(|issues| AnalysisError::InvalidInput(describe(&issues)))?;
    if !omitted.is_empty()
        && let Some(issue) = inputs
            .omissions
            .iter_mut()
            .find(|issue| issue.field == AnalysisField::Coverage)
    {
        issue.field = AnalysisField::Contributors;
        issue.nodes = omitted;
        issue.message = "The accepted coverage omitted required radios. Solve together.";
    }
    cancel.check()?;
    Ok(PreparedService { inputs, evidence })
}
