//! Failure-scenario machinery: backbone service state under an arbitrary set of
//! removed nodes, and the full N-1 sweep.
//!
//! Reachability here uses the **directed** graph — `A -> B` being usable says
//! nothing about `B -> A` — while component counting uses the **mutual** graph,
//! because "this failure split the network in two" is only meaningful for
//! two-way connectivity. Articulation detection itself lives in
//! [`super::resilience`]; this module consumes it rather than repeating it.
//!
//! Everything is topology-only. Coverage-weighted impact layers on top by
//! intersecting the newly disconnected node set with cached coverage masks.

use rayon::prelude::*;

use super::jobs::{AnalysisError, CancellationToken};
use super::snapshot::{AnalysisEdge, LinkPolicy, NetworkSnapshot, NodeIx};
use super::warnings::AnalysisWarning;

/// What a node needs in order to count as connected to the backbone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceDirection {
    /// The backbone can reach the node.
    Downlink,
    /// The node can reach the backbone.
    Uplink,
    /// Both directions, which is what real traffic needs.
    #[default]
    TwoWay,
}

/// One incident per dependency, or the explicitly requested union. Keep only
/// totals and stable IDs per row, dropping temporary cell masks immediately.
pub fn shared_dependency_sweep(
    base: &super::comparison::ComparisonBase<'_>,
    baseline: &str,
    groups: &[super::group_outage::RiskGroupId],
    joint: bool,
    cancel: &CancellationToken,
) -> Result<super::group_outage::OutageReport, AnalysisError> {
    use super::group_outage::{Membership, OutageReport, incident, validate_selection};
    cancel.check()?;
    validate_selection(groups)?;
    let membership = Membership::resolve(base.snapshot(), Some(base.baseline_enabled()), cancel)?;
    let mut sorted = groups.to_vec();
    sorted.sort_unstable();
    let mut rows = Vec::new();
    for selected in sorted.chunks(if joint { sorted.len() } else { 1 }) {
        rows.push(incident(base, &membership, selected, cancel)?);
    }
    let study = base.study();
    cancel.check()?;
    Ok(OutageReport {
        names: base
            .snapshot()
            .nodes
            .iter()
            .map(|n| (n.project_id, n.display_name.clone()))
            .collect(),
        schema: 1,
        baseline: baseline.to_owned(),
        joint,
        membership,
        rows,
        hubs: study.policy.hubs.clone(),
        link_digest: study.link_digest,
        link_receipt: study.link_receipt,
        grid_digest: study.grid_digest,
        population_digest: study.population_digest,
        facility_digest: study.facility_digest,
    })
}

/// Shared inputs for every failure-flavored analysis.
#[derive(Clone, Debug, Default)]
pub struct FailureOptions {
    /// Explicit backbone set. Empty means "every enabled node flagged
    /// `is_backbone`".
    pub backbone: Vec<NodeIx>,
    pub direction: ServiceDirection,
}

/// Which nodes hold backbone service in one scenario.
#[derive(Clone, Debug)]
pub struct ServiceState {
    /// Indexed by `NodeIx`.
    pub connected: Vec<bool>,
    pub connected_count: usize,
}

/// One row of the N-1 sweep. Raw columns are preserved alongside the composite
/// so a report never has to show only a score.
#[derive(Clone, Debug)]
pub struct NMinusOneRow {
    pub service: super::service::ServiceTotals,
    pub failed_node: NodeIx,
    /// Nodes that lose backbone service purely because of this failure. Never
    /// counts the failed node itself.
    pub newly_disconnected: usize,
    /// Size and count of mutual-graph components among surviving enabled nodes.
    pub largest_component_after: usize,
    pub components_after: usize,
    /// `newly_disconnected + 0.5 * fragmentation`, where `fragmentation` is the
    /// share of surviving nodes outside the largest remaining component. It
    /// exists to give the table a default sort, nothing more.
    pub severity: f64,
    /// `None` means not measured (no population or coverage data), not zero.
    pub population_lost: Option<f64>,
    pub coverage_cells_lost: Option<u64>,
}

/// Result of a sweep. A canceled run carries the rows that finished.
#[derive(Clone, Debug)]
pub struct NMinusOneResult {
    /// Sorted by `failed_node`, so the table is byte-identical regardless of
    /// how many worker threads ran.
    pub rows: Vec<NMinusOneRow>,
    /// Number of scenarios requested; `rows.len()` is smaller when canceled.
    pub scope_size: usize,
    pub canceled: bool,
    pub warnings: Vec<AnalysisWarning>,
}

/// Which nodes to fail.
#[derive(Clone, Debug, Default)]
pub enum SweepScope {
    #[default]
    AllNodes,
    /// Only nodes that hold backbone service in the baseline.
    BackboneConnected,
    /// Test mutual articulation points and backbone sites on symmetric networks.
    /// One-way links require the full scope to detect every loss of directed service.
    ArticulationPointsOnly,
    Selected(Vec<NodeIx>),
}

/// Resolves the effective backbone set, erroring rather than silently measuring
/// connectivity against an arbitrary component.
pub fn resolve_backbone(
    snapshot: &NetworkSnapshot,
    options: &FailureOptions,
) -> Result<Vec<NodeIx>, AnalysisError> {
    let backbone: Vec<NodeIx> = if options.backbone.is_empty() {
        snapshot
            .nodes
            .iter()
            .filter(|n| n.is_backbone && n.enabled)
            .map(|n| n.ix)
            .collect()
    } else {
        let mut explicit = options.backbone.clone();
        explicit.sort_unstable();
        explicit.dedup();
        if let Some(&bad) = explicit
            .iter()
            .find(|&&ix| usize::from(ix) >= snapshot.nodes.len())
        {
            return Err(AnalysisError::InvalidInput(format!(
                "backbone node index {bad} is outside the snapshot"
            )));
        }
        explicit
    };

    if backbone.is_empty() {
        return Err(AnalysisError::InvalidInput(
            "No backbone node is designated. Mark at least one node as backbone before \
             running connectivity or failure analysis."
                .to_string(),
        ));
    }
    Ok(backbone)
}

/// Multi-source reachability over the directed graph with some nodes removed.
///
/// `excluded` is indexed by `NodeIx`. An excluded node is neither traversed nor
/// reported as reachable, which removes its incident edges in *both* directions
/// — a failed site cannot relay either way.
pub fn reachable_excluding(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    starts: &[NodeIx],
    use_incoming: bool,
    excluded: &[bool],
) -> Vec<bool> {
    reachable_with_roles(
        snapshot,
        &|edge| policy.accepts(edge),
        starts,
        use_incoming,
        excluded,
        &|_| true,
    )
}

fn reachable_with_roles(
    snapshot: &NetworkSnapshot,
    accepts: &impl Fn(&AnalysisEdge) -> bool,
    starts: &[NodeIx],
    use_incoming: bool,
    excluded: &[bool],
    forwards: &impl Fn(usize) -> bool,
) -> Vec<bool> {
    let node_count = snapshot.nodes.len();
    let mut visited = vec![false; node_count];
    let mut stack: Vec<NodeIx> = Vec::with_capacity(node_count);

    for &start in starts {
        let i = usize::from(start);
        if i < node_count && !excluded[i] && !visited[i] {
            visited[i] = true;
            stack.push(start);
        }
    }

    while let Some(node) = stack.pop() {
        let adjacency = if use_incoming {
            &snapshot.incoming[usize::from(node)]
        } else {
            &snapshot.outgoing[usize::from(node)]
        };
        for &edge_ix in adjacency.iter() {
            let edge = &snapshot.edges[edge_ix as usize];
            if !accepts(edge) {
                continue;
            }
            let next = if use_incoming { edge.from } else { edge.to };
            let next_i = usize::from(next);
            if excluded[next_i] || visited[next_i] {
                continue;
            }
            visited[next_i] = true;
            // Terminals can be reached, but cannot extend the search. Hubs
            // always seed the traversal even when they are terminals.
            if forwards(next_i) {
                stack.push(next);
            }
        }
    }

    visited
}

/// Nodes holding backbone service with `excluded` removed.
///
/// A disabled node is as absent as a failed one, so the two are folded together
/// here rather than leaving every caller to remember it.
pub fn backbone_service_state(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    excluded: &[bool],
    backbone: &[NodeIx],
    direction: ServiceDirection,
) -> ServiceState {
    let node_count = snapshot.nodes.len();
    let effective: Vec<bool> = (0..node_count)
        .map(|i| excluded[i] || !snapshot.nodes[i].enabled)
        .collect();

    service_state_for_roles(
        snapshot,
        |edge| policy.accepts(edge),
        &effective,
        backbone,
        direction,
        |_| true,
    )
}

/// Includes reachable endpoints but expands only hubs and permitted forwarders.
pub(super) fn service_state_for_roles(
    snapshot: &NetworkSnapshot,
    accepts: impl Fn(&AnalysisEdge) -> bool,
    effective: &[bool],
    backbone: &[NodeIx],
    direction: ServiceDirection,
    forwards: impl Fn(usize) -> bool,
) -> ServiceState {
    let node_count = snapshot.nodes.len();
    let live_backbone: Vec<NodeIx> = backbone
        .iter()
        .copied()
        .filter(|&ix| usize::from(ix) < node_count && !effective[usize::from(ix)])
        .collect();

    let reach = |incoming| {
        reachable_with_roles(
            snapshot,
            &accepts,
            &live_backbone,
            incoming,
            effective,
            &forwards,
        )
    };
    let connected = if live_backbone.is_empty() {
        vec![false; node_count]
    } else {
        match direction {
            ServiceDirection::Downlink => reach(false),
            ServiceDirection::Uplink => reach(true),
            ServiceDirection::TwoWay => {
                let down = reach(false);
                let up = reach(true);
                down.iter().zip(up).map(|(&d, u)| d && u).collect()
            }
        }
    };

    ServiceState::from_members(connected)
}

impl ServiceState {
    pub(super) fn from_members(connected: Vec<bool>) -> Self {
        let connected_count = connected.iter().filter(|&&c| c).count();
        ServiceState {
            connected,
            connected_count,
        }
    }
}

/// Undirected adjacency over links usable in *both* directions, sorted so every
/// traversal built on it visits nodes in the same order on every run.
///
/// Indexed by `NodeIx`. Disabled nodes are not filtered here; callers mask them through the
/// `excluded` argument of [`component_sizes_excluding`].
pub fn mutual_neighbors(snapshot: &NetworkSnapshot, policy: &LinkPolicy) -> Vec<Vec<NodeIx>> {
    let node_count = snapshot.nodes.len();
    let mut adjacency = vec![Vec::new(); node_count];
    for edge in snapshot.edges.iter() {
        // Visit each unordered pair once.
        if edge.from >= edge.to || !policy.accepts(edge) {
            continue;
        }
        let Some(reverse) = snapshot.find_edge(edge.to, edge.from) else {
            continue;
        };
        if !policy.accepts(&snapshot.edges[reverse as usize]) {
            continue;
        }
        adjacency[usize::from(edge.from)].push(edge.to);
        adjacency[usize::from(edge.to)].push(edge.from);
    }
    for list in adjacency.iter_mut() {
        list.sort_unstable();
    }
    adjacency
}

/// `(component count, largest component size)` over the nodes not in `excluded`.
pub fn component_sizes_excluding(adjacency: &[Vec<NodeIx>], excluded: &[bool]) -> (usize, usize) {
    let node_count = adjacency.len();
    let mut seen = vec![false; node_count];
    let mut components = 0usize;
    let mut largest = 0usize;

    for start in 0..node_count {
        if excluded[start] || seen[start] {
            continue;
        }
        components += 1;
        let mut size = 0usize;
        let mut stack = vec![start];
        seen[start] = true;
        while let Some(node) = stack.pop() {
            size += 1;
            for &neighbor in &adjacency[node] {
                let n = usize::from(neighbor);
                if !excluded[n] && !seen[n] {
                    seen[n] = true;
                    stack.push(n);
                }
            }
        }
        largest = largest.max(size);
    }

    (components, largest)
}

/// Topology-only N-1 sweep.
///
/// Parallel by failed node — the one coarse dimension §25 of the analysis plan calls
/// for. Each worker
/// reads the shared immutable snapshot and writes only its own row; rows are
/// sorted by `failed_node` afterward, so output never depends on thread count or
/// scheduling. Cancellation is checked once per scenario, and a canceled run
/// returns whatever completed, flagged `canceled` so the UI can label it
/// partial rather than presenting it as a finished sweep.
///
/// Blocks the calling thread and fans out on rayon's pool, so call it from a worker, never the
/// UI. Errors with `InvalidInput` for a missing backbone or out-of-range index, and `Canceled`
/// if nothing finished. Coverage and population columns are `None` unless a non-empty
/// `coverage_index` (plus aligned weights for population) is supplied; `progress` receives the
/// running count of completed scenarios from worker threads.
#[expect(
    clippy::too_many_arguments,
    reason = "Preserve caller control of failure sets, cancellation and progress in the public sweep API"
)]
pub fn n_minus_one_sweep(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    options: &FailureOptions,
    scope: &SweepScope,
    coverage_index: Option<&crate::analysis::coverage::CoverageIndex>,
    population: Option<&super::population_weights::PopulationWeights>,
    cancel: &CancellationToken,
    progress: &(dyn Fn(u64) + Sync),
) -> Result<NMinusOneResult, AnalysisError> {
    cancel.check()?;
    super::population_weights::PopulationWeights::validate_alignment(
        population,
        coverage_index,
        snapshot.nodes.len(),
    )?;
    let backbone = resolve_backbone(snapshot, options)?;
    let node_count = snapshot.nodes.len();
    let adjacency = mutual_neighbors(snapshot, policy);

    let disabled: Vec<bool> = (0..node_count)
        .map(|i| !snapshot.nodes[i].enabled)
        .collect();
    let baseline =
        backbone_service_state(snapshot, policy, &disabled, &backbone, options.direction);

    // Per-cell serving counts for the unmodified network, built once. Each
    // scenario then costs only what the sites it removes were covering, instead
    // of re-unioning every connected node's coverage mask. Keep the validated
    // nonempty index borrowed so scenarios do not repeat its availability scan.
    let baseline_service = coverage_index
        .map(|index| {
            crate::analysis::service::SweepService::new(index, &baseline.connected, cancel)
        })
        .transpose()?
        .flatten();

    let mut warnings = Vec::new();
    let mut scope = scope;
    if matches!(scope, SweepScope::ArticulationPointsOnly) {
        for edge in snapshot.edges.iter() {
            if cancel.is_canceled() {
                return Err(AnalysisError::Canceled);
            }
            if edge.from != edge.to
                && !disabled[usize::from(edge.from)]
                && !disabled[usize::from(edge.to)]
                && policy.accepts(edge)
                && adjacency[usize::from(edge.from)]
                    .binary_search(&edge.to)
                    .is_err()
            {
                scope = &SweepScope::AllNodes;
                warnings.push(AnalysisWarning::FastSweepExpandedForOneWayLinks);
                break;
            }
        }
    }

    let targets: Vec<NodeIx> = match scope {
        SweepScope::AllNodes => (0..node_count)
            .filter(|&i| snapshot.nodes[i].enabled)
            .map(|i| i as NodeIx)
            .collect(),
        SweepScope::BackboneConnected => (0..node_count)
            .filter(|&i| baseline.connected[i])
            .map(|i| i as NodeIx)
            .collect(),
        SweepScope::ArticulationPointsOnly => {
            let cuts = super::resilience::discover_mutual_cuts(snapshot, policy, false, cancel)?;
            let mut points: Vec<NodeIx> = cuts
                .is_articulation
                .iter()
                .enumerate()
                .filter(|(_, is_articulation)| **is_articulation)
                .map(|(index, _)| snapshot.nodes[index].ix)
                .collect();
            // Losing the last gateway disconnects the whole network, so the
            // backbone belongs in this scope even though a hub-and-spoke root
            // is not an articulation point of the mutual graph.
            points.extend(backbone.iter().copied());
            points.sort_unstable();
            points.dedup();
            points.retain(|&ix| snapshot.nodes[usize::from(ix)].enabled);
            points
        }
        SweepScope::Selected(list) => {
            let mut selected = list.clone();
            selected.sort_unstable();
            selected.dedup();
            if let Some(&bad) = selected.iter().find(|&&ix| usize::from(ix) >= node_count) {
                return Err(AnalysisError::InvalidInput(format!(
                    "node index {bad} is outside the snapshot"
                )));
            }
            selected
        }
    };

    let scope_size = targets.len();
    let completed = std::sync::atomic::AtomicU64::new(0);

    let mut rows: Vec<NMinusOneRow> = targets
        .par_iter()
        .filter_map(|&failed| {
            if cancel.is_canceled() {
                return None;
            }

            let mut excluded = disabled.clone();
            excluded[usize::from(failed)] = true;
            let after =
                backbone_service_state(snapshot, policy, &excluded, &backbone, options.direction);
            let newly_disconnected_vec: Vec<NodeIx> = (0..node_count)
                .filter(|&i| {
                    i != usize::from(failed) && baseline.connected[i] && !after.connected[i]
                })
                .map(|i| i as NodeIx)
                .collect();
            let newly_disconnected = newly_disconnected_vec.len();

            // Coverage loss from the precomputed baseline rather than a fresh
            // union per scenario. Redundancy is not reported here: it needs a
            // full per-cell serving count for the surviving set, which is the
            // per-scenario cost this exists to avoid.
            let service = match &baseline_service {
                Some(baseline_service) => {
                    let mut removed_nodes: Vec<usize> = newly_disconnected_vec
                        .iter()
                        .map(|&node| usize::from(node))
                        .collect();
                    removed_nodes.push(usize::from(failed));
                    match baseline_service.loss_when_removing(&removed_nodes, population, cancel) {
                        Ok(loss) => loss,
                        Err(AnalysisError::Canceled) => return None,
                        Err(error) => return Some(Err(error)),
                    }
                }
                None => Default::default(),
            };

            let (components_after, largest_after) =
                component_sizes_excluding(&adjacency, &excluded);

            // `.max(1)` avoids dividing by zero when the network is a single node.
            let surviving = node_count.saturating_sub(1).max(1) as f64;
            let fragmentation = (1.0 - largest_after as f64 / surviving).clamp(0.0, 1.0);
            let severity = newly_disconnected as f64 + 0.5 * fragmentation;

            let done = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            progress(done);

            Some(Ok(NMinusOneRow {
                failed_node: failed,
                newly_disconnected,
                largest_component_after: largest_after,
                components_after,
                severity,
                population_lost: service.exact_population(),
                coverage_cells_lost: service.exact_cells(),
                service,
            }))
        })
        .collect::<Result<Vec<_>, AnalysisError>>()?;

    rows.sort_by_key(|row| row.failed_node);
    let canceled = rows.len() < scope_size;
    if canceled && rows.is_empty() {
        return Err(AnalysisError::Canceled);
    }

    if canceled {
        warnings.push(AnalysisWarning::PartialResult {
            completed: rows.len(),
            total: scope_size,
        });
    }

    Ok(NMinusOneResult {
        rows,
        scope_size,
        canceled,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::fixtures::{self, any_link};

    fn defaults() -> FailureOptions {
        FailureOptions::default()
    }

    fn no_exclusions(snapshot: &NetworkSnapshot) -> Vec<bool> {
        vec![false; snapshot.nodes.len()]
    }

    #[test]
    fn a_one_way_node_is_served_downlink_but_not_two_way() {
        let snapshot = fixtures::two_node_one_way();
        let policy = any_link();
        let none = no_exclusions(&snapshot);
        let down =
            backbone_service_state(&snapshot, &policy, &none, &[0], ServiceDirection::Downlink);
        let up = backbone_service_state(&snapshot, &policy, &none, &[0], ServiceDirection::Uplink);
        let both =
            backbone_service_state(&snapshot, &policy, &none, &[0], ServiceDirection::TwoWay);
        assert!(down.connected[1]);
        assert!(!up.connected[1]);
        assert!(!both.connected[1]);
    }

    #[test]
    fn a_node_in_another_component_is_never_served() {
        let snapshot = fixtures::two_components();
        let state = backbone_service_state(
            &snapshot,
            &any_link(),
            &no_exclusions(&snapshot),
            &[0],
            ServiceDirection::TwoWay,
        );
        assert_eq!(state.connected, vec![true, true, false, false]);
        assert_eq!(state.connected_count, 2);
    }

    #[test]
    fn excluding_a_node_removes_its_links_in_both_directions() {
        // 0(backbone) - 1 - 2: excluding 1 must strand 2, not just halve it.
        let snapshot = fixtures::chain(3);
        let mut excluded = no_exclusions(&snapshot);
        excluded[1] = true;
        let state = backbone_service_state(
            &snapshot,
            &any_link(),
            &excluded,
            &[0],
            ServiceDirection::TwoWay,
        );
        assert_eq!(state.connected, vec![true, false, false]);
    }

    #[test]
    fn missing_backbone_is_a_user_facing_error_not_an_empty_result() {
        let snapshot = fixtures::SnapshotBuilder::with_nodes(3)
            .mutual(0, 1)
            .build();
        let error = resolve_backbone(&snapshot, &defaults()).unwrap_err();
        assert!(matches!(error, AnalysisError::InvalidInput(_)));
    }

    #[test]
    fn a_one_way_link_does_not_join_the_mutual_graph() {
        let snapshot = fixtures::asymmetric_mesh();
        let adjacency = mutual_neighbors(&snapshot, &any_link());
        assert!(!adjacency[1].contains(&2));
        assert!(adjacency[0].contains(&1));
        // The directed graph still carries the one-way hop.
        assert!(snapshot.find_edge(1, 2).is_some());
        assert!(snapshot.find_edge(2, 1).is_none());
    }

    #[test]
    fn a_link_policy_floor_can_remove_mutual_edges() {
        let snapshot = fixtures::SnapshotBuilder::with_nodes(3)
            .backbone(0)
            .mutual_at(0, 1, 20.0)
            .mutual_at(1, 2, 4.0)
            .build();
        assert_eq!(mutual_neighbors(&snapshot, &any_link())[1].len(), 2);
        assert_eq!(
            mutual_neighbors(&snapshot, &fixtures::at_least(10.0))[1],
            vec![0]
        );
    }

    #[test]
    fn breaking_a_chain_in_the_middle_splits_it_in_two() {
        let snapshot = fixtures::chain(5);
        let adjacency = mutual_neighbors(&snapshot, &any_link());
        let mut excluded = no_exclusions(&snapshot);
        assert_eq!(component_sizes_excluding(&adjacency, &excluded), (1, 5));
        excluded[2] = true;
        assert_eq!(component_sizes_excluding(&adjacency, &excluded), (2, 2));
    }

    #[test]
    fn the_sweep_is_deterministic_and_ranks_the_worst_failure_highest() {
        let snapshot = fixtures::chain(6);
        let cancel = CancellationToken::default();
        let noop = |_: u64| {};
        let first = n_minus_one_sweep(
            &snapshot,
            &any_link(),
            &defaults(),
            &SweepScope::AllNodes,
            None,
            None,
            &cancel,
            &noop,
        )
        .unwrap();
        let second = n_minus_one_sweep(
            &snapshot,
            &any_link(),
            &defaults(),
            &SweepScope::AllNodes,
            None,
            None,
            &cancel,
            &noop,
        )
        .unwrap();

        let ids: Vec<NodeIx> = first.rows.iter().map(|r| r.failed_node).collect();
        assert_eq!(ids, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(
            ids,
            second
                .rows
                .iter()
                .map(|r| r.failed_node)
                .collect::<Vec<_>>()
        );
        assert!(!first.canceled);

        // Node 0 is the only backbone, so losing it costs every other node its
        // service — the worst possible single failure, and a real finding.
        let worst = first
            .rows
            .iter()
            .max_by(|a, b| a.severity.partial_cmp(&b.severity).unwrap())
            .unwrap();
        assert_eq!(worst.failed_node, 0);
        assert_eq!(worst.newly_disconnected, 5);

        // Behind the gateway, the closest relay strands the most nodes and the
        // far end strands none.
        assert_eq!(first.rows[1].newly_disconnected, 4);
        assert_eq!(first.rows[4].newly_disconnected, 1);
        assert_eq!(first.rows[5].newly_disconnected, 0);
    }

    #[test]
    fn failing_a_diamond_arm_costs_nobody_their_service() {
        let sweep = n_minus_one_sweep(
            &fixtures::diamond(),
            &any_link(),
            &defaults(),
            &SweepScope::AllNodes,
            None,
            None,
            &CancellationToken::default(),
            &|_| {},
        )
        .unwrap();
        // Node 0 is the gateway; the redundancy the diamond buys is redundancy
        // against losing an arm, not against losing the root.
        for row in sweep.rows.iter().filter(|row| row.failed_node != 0) {
            assert_eq!(row.newly_disconnected, 0, "node {}", row.failed_node);
            assert_eq!(row.components_after, 1, "node {}", row.failed_node);
        }
        assert_eq!(sweep.rows[0].newly_disconnected, 3);
    }

    #[test]
    fn the_sweep_leaves_the_baseline_untouched() {
        let snapshot = fixtures::chain(4);
        let before = backbone_service_state(
            &snapshot,
            &any_link(),
            &no_exclusions(&snapshot),
            &[0],
            ServiceDirection::TwoWay,
        );
        let _ = n_minus_one_sweep(
            &snapshot,
            &any_link(),
            &defaults(),
            &SweepScope::AllNodes,
            None,
            None,
            &CancellationToken::default(),
            &|_| {},
        )
        .unwrap();
        let after = backbone_service_state(
            &snapshot,
            &any_link(),
            &no_exclusions(&snapshot),
            &[0],
            ServiceDirection::TwoWay,
        );
        assert_eq!(before.connected, after.connected);
        assert_eq!(after.connected_count, 4);
    }

    #[test]
    fn an_articulation_only_sweep_covers_exactly_the_rows_that_can_matter() {
        let snapshot = fixtures::chain(5);
        let sweep = n_minus_one_sweep(
            &snapshot,
            &any_link(),
            &defaults(),
            &SweepScope::ArticulationPointsOnly,
            None,
            None,
            &CancellationToken::default(),
            &|_| {},
        )
        .unwrap();
        // Articulation points 1, 2, 3 plus the backbone at 0.
        assert_eq!(
            sweep.rows.iter().map(|r| r.failed_node).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );

        // Every node the full sweep found harmful is present in the short one.
        let full = n_minus_one_sweep(
            &snapshot,
            &any_link(),
            &defaults(),
            &SweepScope::AllNodes,
            None,
            None,
            &CancellationToken::default(),
            &|_| {},
        )
        .unwrap();
        for row in full.rows.iter().filter(|r| r.newly_disconnected > 0) {
            assert!(
                sweep.rows.iter().any(|r| r.failed_node == row.failed_node),
                "node {} strands {} nodes but was skipped",
                row.failed_node,
                row.newly_disconnected
            );
        }
    }

    #[test]
    fn directed_ring_fast_sweep_tests_every_failure() {
        let snapshot = fixtures::SnapshotBuilder::with_nodes(3)
            .backbone(0)
            .directed(0, 1, 10.0)
            .directed(1, 2, 10.0)
            .directed(2, 0, 10.0)
            .build();
        let sweep = n_minus_one_sweep(
            &snapshot,
            &any_link(),
            &defaults(),
            &SweepScope::ArticulationPointsOnly,
            None,
            None,
            &CancellationToken::new(),
            &|_| {},
        )
        .unwrap();
        assert_eq!(
            sweep
                .rows
                .iter()
                .map(|row| (row.failed_node, row.newly_disconnected))
                .collect::<Vec<_>>(),
            [(0, 2), (1, 1), (2, 1)]
        );
    }

    #[test]
    fn a_selected_scope_rejects_an_out_of_range_node() {
        let error = n_minus_one_sweep(
            &fixtures::chain(4),
            &any_link(),
            &defaults(),
            &SweepScope::Selected(vec![0, 99]),
            None,
            None,
            &CancellationToken::default(),
            &|_| {},
        )
        .unwrap_err();
        assert!(matches!(error, AnalysisError::InvalidInput(_)));
    }

    #[test]
    fn a_canceled_sweep_reports_cancellation_rather_than_an_empty_table() {
        let cancel = CancellationToken::default();
        cancel.cancel();
        let error = n_minus_one_sweep(
            &fixtures::chain(5),
            &any_link(),
            &defaults(),
            &SweepScope::AllNodes,
            None,
            None,
            &cancel,
            &|_| {},
        )
        .unwrap_err();
        assert!(matches!(error, AnalysisError::Canceled));
    }

    #[test]
    fn progress_reports_one_unit_per_scenario() {
        let counter = std::sync::atomic::AtomicU64::new(0);
        let bump = |_: u64| {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        };
        let sweep = n_minus_one_sweep(
            &fixtures::star(6),
            &any_link(),
            &defaults(),
            &SweepScope::AllNodes,
            None,
            None,
            &CancellationToken::default(),
            &bump,
        )
        .unwrap();
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::Relaxed) as usize,
            sweep.scope_size
        );
    }

    /// Canonical-topology acceptance cases, exercised against the articulation scan in
    /// `resilience.rs` so the fixtures cover that module too.
    #[test]
    fn articulation_detection_matches_the_canonical_topologies() {
        use crate::analysis::resilience::analyze_articulation_points;

        let points = |snapshot: &NetworkSnapshot| {
            let mut found: Vec<NodeIx> = analyze_articulation_points(snapshot, &any_link(), false)
                .articulation_points
                .into_iter()
                .map(|p| p.node)
                .collect();
            found.sort_unstable();
            found.dedup();
            found
        };

        assert_eq!(points(&fixtures::chain(5)), vec![1, 2, 3]);
        assert!(points(&fixtures::ring(6)).is_empty());
        assert_eq!(points(&fixtures::star(4)), vec![0]);
        assert!(points(&fixtures::diamond()).is_empty());
        assert!(points(&fixtures::single_node()).is_empty());
        // Two disjoint chains: each is evaluated within its own component.
        let two_chains = fixtures::SnapshotBuilder::with_nodes(6)
            .backbone(0)
            .chain_through(&[0, 1, 2])
            .chain_through(&[3, 4, 5])
            .build();
        assert_eq!(points(&two_chains), vec![1, 4]);
    }
}
