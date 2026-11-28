use super::connectivity::{analyze_backbone_connectivity, multi_source_reachable};
use super::jobs::{AnalysisError, CancellationToken};
use super::snapshot::{EdgeIx, LinkPolicy, NetworkSnapshot, NodeIx};
use std::cmp;

/// One node whose loss splits the mutual graph or strands other nodes from the backbone.
#[derive(Clone, Debug)]
pub struct ArticulationPointResult {
    pub node: NodeIx,
    /// Nodes that were two-way reachable from the backbone and no longer are.
    pub newly_disconnected_nodes: usize,
    /// Pieces the node's own component falls into when it is removed.
    pub components_created: usize,
    /// Sort key for the result list; currently equal to `newly_disconnected_nodes`.
    pub topology_impact_score: usize,
}

#[derive(Clone, Debug)]
pub struct ResilienceResult {
    /// Sorted by impact, highest first.
    pub articulation_points: Vec<ArticulationPointResult>,
    /// Links in the mutual graph whose loss splits it. Each bridge is listed once, as the
    /// directed edge the DFS crossed; its reverse edge is not included.
    pub bridges: Vec<EdgeIx>,
}

#[derive(Clone, Debug)]
pub struct NodeFailureRequest {
    pub failed_node: NodeIx,
    pub policy: LinkPolicy,
}

#[derive(Clone, Debug)]
pub struct FailureImpactSummary {
    pub failed_node: NodeIx,
    pub newly_disconnected_nodes: Vec<NodeIx>,
    /// The `None`/empty fields below are filled in by the service-impact stage; topology-only
    /// simulation leaves them unset.
    pub population_lost: Option<f64>,
    pub facilities_lost: Vec<String>,
    pub coverage_cells_lost: Option<u64>,
    pub redundancy_cells_lost: Option<u64>,
}

/// Articulation points and bridges of the mutual graph, with each point's impact simulated.
///
/// Runs to completion on the calling thread; use the cancellable form from workers. The mutual
/// graph only joins nodes whose link is usable in both directions under `policy`.
pub fn analyze_articulation_points(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    limit_to_backbone_reachable: bool,
) -> ResilienceResult {
    match analyze_articulation_points_cancellable(
        snapshot,
        policy,
        limit_to_backbone_reachable,
        &CancellationToken::default(),
    ) {
        Ok(result) => result,
        Err(AnalysisError::Canceled) => unreachable!("a new cancellation token cannot cancel"),
        Err(error) => unreachable!("articulation analysis cannot otherwise fail: {error}"),
    }
}

/// Discovery state shared by bridges, quick sweep targets, and detailed impact.
/// Adjacency and scope stay private for the later Critical Nodes enrichment.
pub(crate) struct MutualCuts {
    pub(crate) is_articulation: Vec<bool>,
    pub(crate) bridges: Vec<EdgeIx>,
    mutual_adj: Vec<Vec<NodeIx>>,
    scope_filter: Vec<bool>,
}

/// Finds mutual-graph cuts without simulating any node failure.
///
/// With `limit_to_backbone_reachable`, nodes not two-way reachable from the backbone are
/// skipped by the search. Disabled nodes never participate.
pub(crate) fn discover_mutual_cuts(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    limit_to_backbone_reachable: bool,
    cancel: &CancellationToken,
) -> Result<MutualCuts, AnalysisError> {
    cancel.check()?;
    let n = snapshot.nodes.len();

    // Mutual graph: an edge counts only when the reverse edge also passes the policy.
    let mut mutual_adj = vec![Vec::new(); n];
    let mut mutual_edges = vec![Vec::new(); n];

    for (i, node) in snapshot.nodes.iter().enumerate() {
        cancel.check()?;
        if !node.enabled {
            continue;
        }

        for &edge_ix in snapshot.outgoing[i].iter() {
            let edge = &snapshot.edges[edge_ix as usize];
            if !policy.accepts(edge) {
                continue;
            }

            let to_i = usize::from(edge.to);
            if !snapshot.nodes[to_i].enabled {
                continue;
            }

            if snapshot
                .find_edge(edge.to, node.ix)
                .is_some_and(|reverse| policy.accepts(&snapshot.edges[reverse as usize]))
            {
                mutual_adj[i].push(edge.to);
                mutual_edges[i].push(edge_ix);
            }
        }
    }

    // Tarjan's DFS, iterative so a long chain of relays cannot overflow the stack. The
    // traversal state travels together in one struct rather than as ten separate `&mut`
    // parameters threaded through the traversal.
    struct Frame {
        node: usize,
        parent: Option<usize>,
        incoming_edge: Option<EdgeIx>,
        next_neighbor: usize,
        children: usize,
    }

    struct Tarjan<'a> {
        timer: i32,
        tin: Vec<i32>,
        low: Vec<i32>,
        visited: Vec<bool>,
        is_articulation: Vec<bool>,
        bridges: Vec<EdgeIx>,
        mutual_adj: &'a [Vec<NodeIx>],
        mutual_edges: &'a [Vec<EdgeIx>],
        scope_filter: &'a [bool],
    }

    impl Tarjan<'_> {
        fn dfs_iterative(
            &mut self,
            start: usize,
            cancel: &CancellationToken,
        ) -> Result<(), AnalysisError> {
            self.visited[start] = true;
            self.timer += 1;
            self.tin[start] = self.timer;
            self.low[start] = self.timer;
            let mut stack = vec![Frame {
                node: start,
                parent: None,
                incoming_edge: None,
                next_neighbor: 0,
                children: 0,
            }];

            while !stack.is_empty() {
                #[cfg(test)]
                discovery_tests::record_tarjan_step();
                cancel.check()?;
                let frame_index = stack.len() - 1;
                let node = stack[frame_index].node;
                if stack[frame_index].next_neighbor == self.mutual_adj[node].len() {
                    let finished = stack.pop().expect("stack has a frame");
                    if let Some(parent) = finished.parent {
                        self.low[parent] = cmp::min(self.low[parent], self.low[finished.node]);
                        if self.low[finished.node] > self.tin[parent] {
                            self.bridges
                                .push(finished.incoming_edge.expect("child traversal has an edge"));
                        }
                        // A non-root parent is a cut vertex if this child's subtree cannot
                        // reach above it; the root is handled by its child count below.
                        if stack.last().and_then(|frame| frame.parent).is_some()
                            && self.low[finished.node] >= self.tin[parent]
                        {
                            self.is_articulation[parent] = true;
                        }
                    } else if finished.children > 1 {
                        self.is_articulation[finished.node] = true;
                    }
                    continue;
                }

                let edge_position = stack[frame_index].next_neighbor;
                stack[frame_index].next_neighbor += 1;
                let neighbor = usize::from(self.mutual_adj[node][edge_position]);
                if stack[frame_index].parent == Some(neighbor) || !self.scope_filter[neighbor] {
                    continue;
                }

                if self.visited[neighbor] {
                    self.low[node] = cmp::min(self.low[node], self.tin[neighbor]);
                    continue;
                }

                stack[frame_index].children += 1;
                self.visited[neighbor] = true;
                self.timer += 1;
                self.tin[neighbor] = self.timer;
                self.low[neighbor] = self.timer;
                stack.push(Frame {
                    node: neighbor,
                    parent: Some(node),
                    incoming_edge: Some(self.mutual_edges[node][edge_position]),
                    next_neighbor: 0,
                    children: 0,
                });
            }
            Ok(())
        }
    }

    // Optionally filter to only backbone reachable component
    let mut scope_filter = vec![true; n];
    if limit_to_backbone_reachable {
        let default_backbones: Vec<NodeIx> = snapshot
            .nodes
            .iter()
            .filter(|n| n.is_backbone && n.enabled)
            .map(|n| n.ix)
            .collect();
        let dl = multi_source_reachable(snapshot, &default_backbones, false, policy);
        cancel.check()?;
        let ul = multi_source_reachable(snapshot, &default_backbones, true, policy);
        cancel.check()?;
        for i in 0..n {
            scope_filter[i] = dl[i] && ul[i];
        }
    }

    let mut tarjan = Tarjan {
        timer: 0,
        tin: vec![-1; n],
        low: vec![-1; n],
        visited: vec![false; n],
        is_articulation: vec![false; n],
        bridges: Vec::new(),
        mutual_adj: &mutual_adj,
        mutual_edges: &mutual_edges,
        scope_filter: &scope_filter,
    };

    for (i, &in_scope) in scope_filter.iter().enumerate() {
        if in_scope && !tarjan.visited[i] && snapshot.nodes[i].enabled {
            tarjan.dfs_iterative(i, cancel)?;
        }
    }

    let Tarjan {
        is_articulation,
        bridges,
        ..
    } = tarjan;

    Ok(MutualCuts {
        is_articulation,
        bridges,
        mutual_adj,
        scope_filter,
    })
}

/// Cancellable counterpart to [`analyze_articulation_points`]. Returns `Canceled` if the token
/// fires during discovery or while simulating impacts.
pub fn analyze_articulation_points_cancellable(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    limit_to_backbone_reachable: bool,
    cancel: &CancellationToken,
) -> Result<ResilienceResult, AnalysisError> {
    let MutualCuts {
        is_articulation,
        bridges,
        mutual_adj,
        scope_filter,
    } = discover_mutual_cuts(snapshot, policy, limit_to_backbone_reachable, cancel)?;
    let n = snapshot.nodes.len();

    // Baseline component count, so each articulation point can report how many
    // pieces its own component falls into rather than a placeholder.
    #[cfg(test)]
    discovery_tests::record_enrichment();
    let disabled: Vec<bool> = (0..n).map(|i| !snapshot.nodes[i].enabled).collect();
    let (components_before, _) =
        crate::analysis::sweep::component_sizes_excluding(&mutual_adj, &disabled);

    let baseline_conn = analyze_backbone_connectivity(snapshot, policy, None);
    let baseline_reachable: Vec<bool> = baseline_conn
        .statuses
        .iter()
        .map(|s| s.two_way_reachable)
        .collect();

    let mut articulation_points = Vec::new();

    for (i, &is_art) in is_articulation.iter().enumerate() {
        cancel.check()?;
        if is_art && scope_filter[i] {
            // Compute topology impact by simulating failure
            let impact = simulate_node_failure_topology(
                snapshot,
                policy,
                snapshot.nodes[i].ix,
                &baseline_reachable,
            );

            let mut without_point = disabled.clone();
            without_point[i] = true;
            let (components_after, _) =
                crate::analysis::sweep::component_sizes_excluding(&mutual_adj, &without_point);

            articulation_points.push(ArticulationPointResult {
                node: snapshot.nodes[i].ix,
                newly_disconnected_nodes: impact.newly_disconnected_nodes.len(),
                // Removing the point turns its one component into several; the
                // rest of the graph's component count is unchanged.
                components_created: (components_after + 1).saturating_sub(components_before),
                topology_impact_score: impact.newly_disconnected_nodes.len(),
            });
        }
    }

    // Sort by impact score descending
    articulation_points.sort_by_key(|point| std::cmp::Reverse(point.topology_impact_score));

    Ok(ResilienceResult {
        articulation_points,
        bridges,
    })
}

/// Which nodes lose two-way backbone reachability when `failed_node` is removed.
///
/// `baseline_reachable` is indexed by `NodeIx` and says who was two-way reachable beforehand;
/// only those can be reported as newly disconnected. The failed node is also dropped from the
/// backbone set. Fills only the topology fields of the summary.
pub fn simulate_node_failure_topology(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    failed_node: NodeIx,
    baseline_reachable: &[bool],
) -> FailureImpactSummary {
    #[cfg(test)]
    discovery_tests::record_failure_simulation();
    let n = snapshot.nodes.len();

    // Connectivity with the failed node removed, rather than rebuilding the snapshot without it.
    let default_backbones: Vec<NodeIx> = snapshot
        .nodes
        .iter()
        .filter(|node| node.is_backbone && node.enabled && node.ix != failed_node)
        .map(|node| node.ix)
        .collect();

    use std::collections::VecDeque;

    fn reachable_skipping(
        snapshot: &NetworkSnapshot,
        starts: &[NodeIx],
        use_incoming: bool,
        policy: &LinkPolicy,
        skip_node: NodeIx,
    ) -> Vec<bool> {
        let mut visited = vec![false; snapshot.nodes.len()];
        let mut queue = VecDeque::new();

        for &start in starts {
            let i = usize::from(start);
            if !visited[i] {
                visited[i] = true;
                queue.push_back(start);
            }
        }

        while let Some(node) = queue.pop_front() {
            let edges = if use_incoming {
                &snapshot.incoming[usize::from(node)]
            } else {
                &snapshot.outgoing[usize::from(node)]
            };

            for &edge_ix in edges.iter() {
                let edge = &snapshot.edges[edge_ix as usize];
                if !policy.accepts(edge) {
                    continue;
                }
                let next = if use_incoming { edge.from } else { edge.to };
                if next == skip_node {
                    continue;
                }
                let next_i = usize::from(next);
                if !visited[next_i] {
                    visited[next_i] = true;
                    queue.push_back(next);
                }
            }
        }
        visited
    }

    let dl = reachable_skipping(snapshot, &default_backbones, false, policy, failed_node);
    let ul = reachable_skipping(snapshot, &default_backbones, true, policy, failed_node);

    let mut newly_disconnected = Vec::new();

    for i in 0..n {
        if snapshot.nodes[i].ix == failed_node {
            continue;
        }

        let was_reachable = baseline_reachable[i];
        let is_reachable = dl[i] && ul[i];

        if was_reachable && !is_reachable {
            newly_disconnected.push(snapshot.nodes[i].ix);
        }
    }

    FailureImpactSummary {
        failed_node,
        newly_disconnected_nodes: newly_disconnected,
        population_lost: None,
        facilities_lost: Vec::new(),
        coverage_cells_lost: None,
        redundancy_cells_lost: None,
    }
}

#[cfg(test)]
#[path = "resilience/discovery_tests.rs"]
pub(crate) mod discovery_tests;

/// Cross-checks Tarjan's articulation search against removing each node and
/// counting components, which is the definition rather than an optimization of
/// it. The DFS low-link bookkeeping is where this kind of code goes wrong.
#[cfg(test)]
mod brute_force_tests {
    use super::*;
    use crate::analysis::fixtures::{SnapshotBuilder, any_link, chain};
    use crate::analysis::sweep::{component_sizes_excluding, mutual_neighbors};

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    /// A random graph whose links are all mutual, so the directed and mutual
    /// views agree and the comparison is about the search, not the policy.
    fn random_mutual_graph(rng: &mut Rng, node_count: usize, density: u64) -> NetworkSnapshot {
        let mut builder = SnapshotBuilder::with_nodes(node_count).backbone(0);
        for a in 0..node_count as NodeIx {
            for b in (a + 1)..node_count as NodeIx {
                if rng.next() % 100 < density {
                    builder = builder.mutual(a, b);
                }
            }
        }
        builder.build()
    }

    /// A node is a cut vertex exactly when deleting it leaves more components
    /// among the survivors than the whole graph had.
    fn brute_force_articulation_points(snapshot: &NetworkSnapshot) -> Vec<NodeIx> {
        let adjacency = mutual_neighbors(snapshot, &any_link());
        let node_count = snapshot.nodes.len();
        let none_excluded = vec![false; node_count];
        let (before, _) = component_sizes_excluding(&adjacency, &none_excluded);

        (0..node_count)
            .filter(|&node| {
                let mut excluded = none_excluded.clone();
                excluded[node] = true;
                let (after, _) = component_sizes_excluding(&adjacency, &excluded);
                after > before
            })
            .map(|node| node as NodeIx)
            .collect()
    }

    fn found_points(snapshot: &NetworkSnapshot) -> Vec<NodeIx> {
        let mut points: Vec<NodeIx> = analyze_articulation_points(snapshot, &any_link(), false)
            .articulation_points
            .into_iter()
            .map(|point| point.node)
            .collect();
        points.sort_unstable();
        points.dedup();
        points
    }

    #[test]
    fn cancellable_analysis_stops_before_traversal() {
        let cancel = CancellationToken::default();
        cancel.cancel();
        assert!(matches!(
            analyze_articulation_points_cancellable(&chain(4), &any_link(), false, &cancel),
            Err(AnalysisError::Canceled)
        ));
    }

    #[test]
    fn articulation_points_match_removing_each_node_and_recounting() {
        let mut rng = Rng(0xA271_C01A_0000_0001);
        for density in [20u64, 35, 55] {
            for case in 0..150 {
                let snapshot = random_mutual_graph(&mut rng, 7, density);
                assert_eq!(
                    found_points(&snapshot),
                    brute_force_articulation_points(&snapshot),
                    "density {density}, case {case}"
                );
            }
        }
    }

    /// Every bridge must genuinely disconnect its own component when removed.
    #[test]
    fn reported_bridges_are_real_bridges() {
        let mut rng = Rng(0xA271_C01A_0000_0002);
        for case in 0..150 {
            let snapshot = random_mutual_graph(&mut rng, 7, 30);
            let result = analyze_articulation_points(&snapshot, &any_link(), false);
            let adjacency = mutual_neighbors(&snapshot, &any_link());
            let none_excluded = vec![false; snapshot.nodes.len()];
            let (before, _) = component_sizes_excluding(&adjacency, &none_excluded);

            for &edge_ix in &result.bridges {
                let edge = &snapshot.edges[edge_ix as usize];
                let (from, to) = (usize::from(edge.from), usize::from(edge.to));

                let mut without = adjacency.clone();
                without[from].retain(|&n| usize::from(n) != to);
                without[to].retain(|&n| usize::from(n) != from);
                let (after, _) = component_sizes_excluding(&without, &none_excluded);
                assert!(
                    after > before,
                    "case {case}: link {from}-{to} was reported as a bridge but removing it \
                     leaves the component count unchanged"
                );
            }
        }
    }

    /// The count of components a point's removal creates must match reality.
    #[test]
    fn components_created_matches_an_explicit_removal() {
        let mut rng = Rng(0xA271_C01A_0000_0003);
        for case in 0..150 {
            let snapshot = random_mutual_graph(&mut rng, 7, 30);
            let result = analyze_articulation_points(&snapshot, &any_link(), false);
            let adjacency = mutual_neighbors(&snapshot, &any_link());
            let node_count = snapshot.nodes.len();
            let none_excluded = vec![false; node_count];
            let (before, _) = component_sizes_excluding(&adjacency, &none_excluded);

            for point in &result.articulation_points {
                let mut excluded = none_excluded.clone();
                excluded[usize::from(point.node)] = true;
                let (after, _) = component_sizes_excluding(&adjacency, &excluded);
                // Its own component split into this many pieces; the rest of the
                // graph's component count is unchanged by removing one node.
                assert_eq!(
                    point.components_created,
                    after + 1 - before,
                    "case {case}: node {} reports the wrong split",
                    point.node
                );
            }
        }
    }
}
