//! Find edge-disjoint, node-disjoint, and shared-risk-disjoint routes between
//! one source and one destination.
//!
//! Edge- and node-disjoint counts come from max flow with unit capacities, which
//! is exact. Shared-risk independence is not: a route consumes a *set* of
//! failure groups, so choosing the largest mutually risk-disjoint set is an
//! independent-set problem, and this module solves it over a bounded candidate
//! pool. Results say which of the three they are; the three are not
//! interchangeable and the UI must not present them as one "redundancy" number. See
//! docs/concepts/network-analysis.md, section 8.

use std::collections::BTreeSet;

use super::jobs::{AnalysisError, CancellationToken};
use super::snapshot::{EdgeIx, LinkPolicy, NetworkSnapshot, NodeIx};
use super::warnings::AnalysisWarning;

/// What "independent" means for one request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisjointMode {
    /// No two routes share a directed link. Two routes may still both die with
    /// a node they both pass through.
    Edge,
    /// No two routes share an intermediate node. Endpoints are always shared.
    Node,
    /// No two routes share a failure domain. Strictly the strongest of the
    /// three, and the only one that survives "both towers share a generator".
    Risk,
}

/// One source/destination query. Indices are dense `NodeIx` values of the snapshot.
#[derive(Clone, Debug)]
pub struct IndependentRouteRequest {
    pub source: NodeIx,
    pub destination: NodeIx,
    pub mode: DisjointMode,
    /// Cap on returned routes. `None` returns every route the flow supports. The cap trims
    /// `routes` only; `max_route_count` still reports the full count (`Some(0)` is a count-only
    /// query).
    pub max_routes: Option<usize>,
    /// Ignore risk groups on the source and destination. Every route shares its
    /// endpoints by definition, so counting them makes every route conflict.
    pub ignore_endpoint_risk: bool,
    /// Upper bound on the candidate route pool used for risk-disjoint search. Ignored by the
    /// flow-based modes.
    pub risk_pool_cap: usize,
}

impl IndependentRouteRequest {
    /// A request with no route cap, endpoint risk groups ignored, and a 32-route risk pool.
    pub fn new(source: NodeIx, destination: NodeIx, mode: DisjointMode) -> Self {
        Self {
            source,
            destination,
            mode,
            max_routes: None,
            ignore_endpoint_risk: true,
            risk_pool_cap: 32,
        }
    }
}

/// One concrete route; `nodes` runs source to destination and `edges[i]` joins `nodes[i]` to
/// `nodes[i + 1]`.
#[derive(Clone, Debug)]
pub struct DisjointRoute {
    pub nodes: Vec<NodeIx>,
    pub edges: Vec<EdgeIx>,
    pub hop_count: u16,
    /// Smallest fade margin along the route, in dB; `None` only for an empty route.
    pub bottleneck_margin_db: Option<f32>,
    /// Failure domains this route depends on, sorted.
    pub risk_groups: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct IndependentRouteResult {
    pub mode: DisjointMode,
    /// Maximum number of independent routes under `mode`. For the flow-based
    /// modes this equals the max flow, which equals the minimum cut. In `Risk` mode it is a
    /// lower bound (the size of the best subset found), not a proven maximum. Not reduced by
    /// `max_routes`.
    pub max_route_count: usize,
    /// One concrete route per unit of independence, ordered by hop count then
    /// by node sequence so the list is reproducible.
    pub routes: Vec<DisjointRoute>,
    /// The limiting link set: cutting these severs source from destination. Empty in `Risk`
    /// mode.
    pub min_cut_links: Vec<(NodeIx, NodeIx)>,
    /// The limiting node set, populated for node-disjoint analysis only.
    pub min_cut_nodes: Vec<NodeIx>,
    /// Intermediate nodes (endpoints excluded) appearing on more than one returned route.
    pub shared_nodes: Vec<NodeIx>,
    /// Failure domains appearing on more than one returned route. Non-empty
    /// here means the routes are graph-disjoint but not risk-disjoint.
    pub shared_risk_groups: Vec<String>,
    pub warnings: Vec<AnalysisWarning>,
}

// ---------------------------------------------------------------------------
// Dinic max flow
// ---------------------------------------------------------------------------

/// Unit-capacity flow network. Arcs are stored in pairs: arc `i` and its
/// residual partner `i ^ 1`, which is what makes residual updates a single xor.
struct FlowNetwork {
    /// Destination vertex of each arc.
    head: Vec<usize>,
    /// Remaining (residual) capacity of each arc.
    capacity: Vec<i32>,
    /// Arc indices leaving each vertex, including residual partners.
    adjacency: Vec<Vec<usize>>,
    /// Graph edge each forward arc came from, for mapping flow back to routes.
    arc_edge: Vec<Option<EdgeIx>>,
}

impl FlowNetwork {
    fn new(vertices: usize) -> Self {
        Self {
            head: Vec::new(),
            capacity: Vec::new(),
            adjacency: vec![Vec::new(); vertices],
            arc_edge: Vec::new(),
        }
    }

    fn add_arc(&mut self, from: usize, to: usize, capacity: i32, edge: Option<EdgeIx>) {
        self.adjacency[from].push(self.head.len());
        self.head.push(to);
        self.capacity.push(capacity);
        self.arc_edge.push(edge);

        self.adjacency[to].push(self.head.len());
        self.head.push(from);
        self.capacity.push(0);
        self.arc_edge.push(None);
    }

    /// BFS level graph over arcs with residual capacity; `None` once the sink is unreachable.
    fn levels(&self, source: usize, sink: usize) -> Option<Vec<i32>> {
        let mut level = vec![-1; self.adjacency.len()];
        let mut queue = std::collections::VecDeque::new();
        level[source] = 0;
        queue.push_back(source);
        while let Some(node) = queue.pop_front() {
            for &arc in &self.adjacency[node] {
                let next = self.head[arc];
                if self.capacity[arc] > 0 && level[next] < 0 {
                    level[next] = level[node] + 1;
                    queue.push_back(next);
                }
            }
        }
        (level[sink] >= 0).then_some(level)
    }

    /// DFS push along level-increasing arcs, advancing `next_arc` so dead arcs are skipped
    /// for the rest of the phase. Returns the flow pushed (at most `pushed`), 0 if blocked.
    fn blocking_flow(
        &mut self,
        node: usize,
        sink: usize,
        pushed: i32,
        level: &[i32],
        next_arc: &mut [usize],
    ) -> i32 {
        if node == sink {
            return pushed;
        }
        while next_arc[node] < self.adjacency[node].len() {
            let arc = self.adjacency[node][next_arc[node]];
            let to = self.head[arc];
            if self.capacity[arc] > 0 && level[to] == level[node] + 1 {
                let sent =
                    self.blocking_flow(to, sink, pushed.min(self.capacity[arc]), level, next_arc);
                if sent > 0 {
                    self.capacity[arc] -= sent;
                    self.capacity[arc ^ 1] += sent;
                    return sent;
                }
            }
            next_arc[node] += 1;
        }
        0
    }

    /// Dinic's algorithm. On cancellation returns the partial flow so far; callers must check
    /// the token and discard the result.
    fn max_flow(&mut self, source: usize, sink: usize, cancel: &CancellationToken) -> i32 {
        let mut flow = 0;
        while let Some(level) = self.levels(source, sink) {
            if cancel.is_canceled() {
                break;
            }
            let mut next_arc = vec![0usize; self.adjacency.len()];
            loop {
                let pushed = self.blocking_flow(source, sink, i32::MAX, &level, &mut next_arc);
                if pushed == 0 {
                    break;
                }
                flow += pushed;
                if cancel.is_canceled() {
                    return flow;
                }
            }
        }
        flow
    }

    /// Vertices still reachable from `source` in the residual graph. The cut is
    /// the set of saturated arcs leaving this set.
    fn residual_reachable(&self, source: usize) -> Vec<bool> {
        let mut seen = vec![false; self.adjacency.len()];
        let mut stack = vec![source];
        seen[source] = true;
        while let Some(node) = stack.pop() {
            for &arc in &self.adjacency[node] {
                let next = self.head[arc];
                if self.capacity[arc] > 0 && !seen[next] {
                    seen[next] = true;
                    stack.push(next);
                }
            }
        }
        seen
    }
}

/// Splits a unit flow into simple source-to-sink paths of forward arcs.
///
/// Flow can legitimately contain cycles that carry no source-to-sink traffic.
/// Walking with an on-path marker and canceling any cycle we walk into keeps
/// every returned path simple, which is what makes "N routes" a truthful claim.
fn decompose_paths(
    network: &FlowNetwork,
    used: &mut [i32],
    source: usize,
    sink: usize,
) -> Vec<Vec<usize>> {
    let mut paths = Vec::new();
    loop {
        let mut path_arcs: Vec<usize> = Vec::new();
        let mut on_path = vec![usize::MAX; network.adjacency.len()];
        let mut node = source;
        on_path[source] = 0;

        let found = loop {
            let Some(&arc) = network.adjacency[node]
                .iter()
                .find(|&&arc| arc % 2 == 0 && used[arc] > 0)
            else {
                break false;
            };
            let next = network.head[arc];
            path_arcs.push(arc);

            if next == sink {
                break true;
            }
            if on_path[next] != usize::MAX {
                // Walked into a cycle: drain it and restart from the branch point.
                let cycle_start = on_path[next];
                for &cycle_arc in &path_arcs[cycle_start..] {
                    used[cycle_arc] -= 1;
                }
                path_arcs.truncate(cycle_start);
                for slot in on_path.iter_mut() {
                    *slot = usize::MAX;
                }
                node = source;
                on_path[source] = 0;
                for (position, &arc) in path_arcs.iter().enumerate() {
                    node = network.head[arc];
                    on_path[node] = position + 1;
                }
                continue;
            }
            on_path[next] = path_arcs.len();
            node = next;
        };

        if !found {
            break;
        }
        for &arc in &path_arcs {
            used[arc] -= 1;
        }
        paths.push(path_arcs);
    }
    paths
}

// ---------------------------------------------------------------------------
// Route helpers
// ---------------------------------------------------------------------------

/// Builds a route from its edge sequence, deriving nodes, hop count and bottleneck margin.
fn route_from_edges(
    snapshot: &NetworkSnapshot,
    source: NodeIx,
    edges: Vec<EdgeIx>,
) -> DisjointRoute {
    let mut nodes = vec![source];
    let mut bottleneck: Option<f32> = None;
    for &edge_ix in &edges {
        let edge = &snapshot.edges[edge_ix as usize];
        nodes.push(edge.to);
        bottleneck = Some(match bottleneck {
            Some(current) => current.min(edge.rx_margin_db),
            None => edge.rx_margin_db,
        });
    }
    DisjointRoute {
        hop_count: edges.len() as u16,
        risk_groups: Vec::new(),
        nodes,
        edges,
        bottleneck_margin_db: bottleneck,
    }
}

/// Failure domains a route depends on: the groups of every node it traverses
/// plus the groups of every link it uses. `ignore_endpoints` skips only the endpoint nodes'
/// groups, not the groups on links touching them.
fn risk_set(
    snapshot: &NetworkSnapshot,
    route: &DisjointRoute,
    ignore_endpoints: bool,
) -> BTreeSet<String> {
    let mut groups = BTreeSet::new();
    for (position, &node) in route.nodes.iter().enumerate() {
        let is_endpoint = position == 0 || position + 1 == route.nodes.len();
        if ignore_endpoints && is_endpoint {
            continue;
        }
        for group in snapshot.nodes[usize::from(node)].shared_risk_groups.iter() {
            groups.insert(group.clone());
        }
    }
    for &edge_ix in &route.edges {
        for group in snapshot.edges[edge_ix as usize].shared_risk_groups.iter() {
            groups.insert(group.clone());
        }
    }
    groups
}

/// Fewest-hop route with per-edge extra cost, used to grow a diverse candidate
/// pool. Ties break on the lower far-node index, so the search is deterministic.
/// Costs are `1 + penalty` per hop, so the penalty steers away from reused links rather than
/// forbidding them.
fn penalized_shortest_route(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    source: NodeIx,
    destination: NodeIx,
    edge_penalty: &[u32],
) -> Option<Vec<EdgeIx>> {
    let node_count = snapshot.nodes.len();
    let mut best = vec![u64::MAX; node_count];
    let mut previous: Vec<Option<EdgeIx>> = vec![None; node_count];
    let mut heap = std::collections::BinaryHeap::new();

    best[usize::from(source)] = 0;
    heap.push(std::cmp::Reverse((0u64, source)));

    while let Some(std::cmp::Reverse((cost, node))) = heap.pop() {
        if cost > best[usize::from(node)] {
            continue;
        }
        if node == destination {
            break;
        }
        for &edge_ix in snapshot.outgoing[usize::from(node)].iter() {
            let edge = &snapshot.edges[edge_ix as usize];
            if !policy.accepts(edge) {
                continue;
            }
            let next = usize::from(edge.to);
            let next_cost = cost + 1 + u64::from(edge_penalty[edge_ix as usize]);
            if next_cost < best[next] {
                best[next] = next_cost;
                previous[next] = Some(edge_ix);
                heap.push(std::cmp::Reverse((next_cost, edge.to)));
            }
        }
    }

    previous[usize::from(destination)]?;
    let mut edges = Vec::new();
    let mut node = destination;
    while node != source {
        let edge_ix = previous[usize::from(node)]?;
        edges.push(edge_ix);
        node = snapshot.edges[edge_ix as usize].from;
        if edges.len() > node_count {
            return None;
        }
    }
    edges.reverse();
    Some(edges)
}

/// Largest set of pairwise risk-disjoint routes in `pool`, by branch and bound.
///
/// Exponential in the worst case, which is why the pool is capped and the search
/// carries a node budget. Exceeding the budget returns the best set found so
/// far, and the caller reports it as not proven maximal.
fn largest_risk_disjoint_subset(
    risk_sets: &[BTreeSet<String>],
    budget: usize,
    cancel: &CancellationToken,
) -> Result<(Vec<usize>, bool), AnalysisError> {
    let count = risk_sets.len();
    let mut conflicts = vec![vec![false; count]; count];
    for a in 0..count {
        for b in (a + 1)..count {
            let clash = !risk_sets[a].is_disjoint(&risk_sets[b]);
            conflicts[a][b] = clash;
            conflicts[b][a] = clash;
        }
    }

    let mut search = RiskSearch {
        conflicts: &conflicts,
        count,
        budget,
        visited: 0,
        exhausted: false,
        current: Vec::new(),
        best: Vec::new(),
        cancel,
    };
    search.expand(0)?;
    search.best.sort_unstable();
    Ok((search.best, search.exhausted))
}

/// Branch-and-bound state for [`largest_risk_disjoint_subset`].
struct RiskSearch<'a> {
    /// Symmetric matrix: true when two pool routes share a risk group.
    conflicts: &'a [Vec<bool>],
    count: usize,
    /// Maximum search nodes to visit before giving up with the incumbent.
    budget: usize,
    visited: usize,
    /// Set when the budget ran out, so the result is not proven maximal.
    exhausted: bool,
    current: Vec<usize>,
    best: Vec<usize>,
    cancel: &'a CancellationToken,
}

impl RiskSearch<'_> {
    fn expand(&mut self, start: usize) -> Result<(), AnalysisError> {
        self.cancel.check()?;
        self.visited += 1;
        if self.visited > self.budget {
            self.exhausted = true;
            return Ok(());
        }
        if self.current.len() > self.best.len() {
            self.best.clone_from(&self.current);
        }
        // Even taking every remaining route cannot beat the incumbent, so there
        // is nothing below this branch worth visiting.
        if self.current.len() + (self.count - start) <= self.best.len() {
            return Ok(());
        }
        for candidate in start..self.count {
            if self
                .current
                .iter()
                .any(|&chosen| self.conflicts[chosen][candidate])
            {
                continue;
            }
            self.current.push(candidate);
            self.expand(candidate + 1)?;
            self.current.pop();
            if self.exhausted {
                return Ok(());
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Counts and extracts independent routes between two nodes.
///
/// Errors with `InvalidInput` for an out-of-range or identical source and destination, and
/// `Canceled` if the token fires. An unreachable destination is not an error: it returns zero
/// routes. Routes are ordered by hop count, then node sequence. Overlap in nodes and risk
/// groups among the returned routes is always reported, whatever the mode.
///
/// One pair over a 150-node graph is far too small to be worth parallelizing;
/// a batch of pairs should be parallel by pair instead.
pub fn independent_routes(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    request: &IndependentRouteRequest,
    cancel: &CancellationToken,
) -> Result<IndependentRouteResult, AnalysisError> {
    let node_count = snapshot.nodes.len();
    if usize::from(request.source) >= node_count || usize::from(request.destination) >= node_count {
        return Err(AnalysisError::InvalidInput(
            "Source or destination is outside the analysis snapshot".to_string(),
        ));
    }
    if request.source == request.destination {
        return Err(AnalysisError::InvalidInput(
            "Source and destination are the same node".to_string(),
        ));
    }

    let mut warnings = Vec::new();
    if snapshot
        .nodes
        .iter()
        .all(|n| n.shared_risk_groups.is_empty())
    {
        warnings.push(AnalysisWarning::SharedRiskMetadataMissing);
    }

    let mut result = match request.mode {
        DisjointMode::Edge | DisjointMode::Node => {
            flow_based_routes(snapshot, policy, request, cancel)?
        }
        DisjointMode::Risk => risk_based_routes(snapshot, policy, request, cancel, &mut warnings)?,
    };

    // Overlap is reported even when the mode guarantees there is none, because
    // "edge-disjoint" routes routinely share nodes and risk groups and the user
    // needs to see that rather than infer it.
    let mut node_uses: std::collections::HashMap<NodeIx, usize> = std::collections::HashMap::new();
    let mut group_uses: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for route in &result.routes {
        for &node in route
            .nodes
            .iter()
            .skip(1)
            .take(route.nodes.len().saturating_sub(2))
        {
            *node_uses.entry(node).or_default() += 1;
        }
        for group in risk_set(snapshot, route, request.ignore_endpoint_risk) {
            *group_uses.entry(group).or_default() += 1;
        }
    }
    result.shared_nodes = node_uses
        .into_iter()
        .filter(|&(_, uses)| uses > 1)
        .map(|(node, _)| node)
        .collect();
    result.shared_nodes.sort_unstable();
    result.shared_risk_groups = group_uses
        .into_iter()
        .filter(|&(_, uses)| uses > 1)
        .map(|(group, _)| group)
        .collect();
    result.shared_risk_groups.sort();

    for route in &mut result.routes {
        route.risk_groups = risk_set(snapshot, route, request.ignore_endpoint_risk)
            .into_iter()
            .collect();
    }

    result.warnings.extend(warnings);
    Ok(result)
}

/// Exact edge- or node-disjoint routes via unit-capacity max flow, plus the minimum cut.
fn flow_based_routes(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    request: &IndependentRouteRequest,
    cancel: &CancellationToken,
) -> Result<IndependentRouteResult, AnalysisError> {
    let node_count = snapshot.nodes.len();
    let split = request.mode == DisjointMode::Node;

    // Node-disjoint uses the standard split: v_in -> v_out with capacity 1 caps
    // how many routes may pass *through* v. Source and destination get a
    // capacity that cannot bind, because every route shares them.
    let vertices = if split { node_count * 2 } else { node_count };
    let inbound = |v: NodeIx| {
        if split {
            usize::from(v) * 2
        } else {
            usize::from(v)
        }
    };
    let outbound = |v: NodeIx| {
        if split {
            usize::from(v) * 2 + 1
        } else {
            usize::from(v)
        }
    };

    let mut network = FlowNetwork::new(vertices);
    if split {
        for v in 0..node_count {
            let v = v as NodeIx;
            let capacity = if v == request.source || v == request.destination {
                // Never binds, and leaves headroom below `i32::MAX` for residual updates.
                i32::MAX / 4
            } else {
                1
            };
            network.add_arc(inbound(v), outbound(v), capacity, None);
        }
    }
    for edge in snapshot.edges.iter() {
        if !policy.accepts(edge) {
            continue;
        }
        network.add_arc(outbound(edge.from), inbound(edge.to), 1, Some(edge.ix));
    }

    let source = outbound(request.source);
    let sink = inbound(request.destination);
    let original: Vec<i32> = network.capacity.clone();
    let flow = network.max_flow(source, sink, cancel);
    if cancel.is_canceled() {
        return Err(AnalysisError::Canceled);
    }

    let mut used: Vec<i32> = original
        .iter()
        .zip(&network.capacity)
        .map(|(before, after)| before - after)
        .collect();
    let arc_paths = decompose_paths(&network, &mut used, source, sink);
    debug_assert_eq!(
        arc_paths.len() as i32,
        flow,
        "flow decomposition must yield exactly max-flow paths"
    );

    let mut routes: Vec<DisjointRoute> = arc_paths
        .into_iter()
        .map(|arcs| {
            let edges: Vec<EdgeIx> = arcs
                .iter()
                .filter_map(|&arc| network.arc_edge[arc])
                .collect();
            route_from_edges(snapshot, request.source, edges)
        })
        .collect();
    routes.sort_by(|a, b| {
        a.hop_count
            .cmp(&b.hop_count)
            .then_with(|| a.nodes.cmp(&b.nodes))
    });
    if let Some(limit) = request.max_routes {
        routes.truncate(limit);
    }

    // The minimum cut is the saturated frontier of the residual-reachable set,
    // which is what actually explains "why only N routes".
    let reachable = network.residual_reachable(source);
    let mut min_cut_links = Vec::new();
    let mut min_cut_nodes = Vec::new();
    for arc in (0..network.head.len()).step_by(2) {
        let from = network.head[arc ^ 1];
        let to = network.head[arc];
        if !reachable[from] || reachable[to] || original[arc] == 0 {
            continue;
        }
        match network.arc_edge[arc] {
            Some(edge_ix) => {
                let edge = &snapshot.edges[edge_ix as usize];
                min_cut_links.push((edge.from, edge.to));
            }
            // A saturated split arc means the *node* is the bottleneck.
            None => min_cut_nodes.push((from / 2) as NodeIx),
        }
    }
    min_cut_links.sort_unstable();
    min_cut_nodes.sort_unstable();

    Ok(IndependentRouteResult {
        mode: request.mode,
        max_route_count: flow.max(0) as usize,
        routes,
        min_cut_links,
        min_cut_nodes,
        shared_nodes: Vec::new(),
        shared_risk_groups: Vec::new(),
        warnings: Vec::new(),
    })
}

/// Heuristic risk-disjoint routes: a bounded candidate pool, then the largest conflict-free
/// subset. Always warns `RiskDisjointNotProvenOptimal`; no cut is reported.
fn risk_based_routes(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    request: &IndependentRouteRequest,
    cancel: &CancellationToken,
    warnings: &mut Vec<AnalysisWarning>,
) -> Result<IndependentRouteResult, AnalysisError> {
    // Stage 1 of §13: grow a bounded pool of good routes by penalizing links already used,
    // then pick the largest mutually risk-disjoint subset (stage 2, below).
    let mut edge_penalty = vec![0u32; snapshot.edges.len()];
    let mut pool: Vec<DisjointRoute> = Vec::new();
    let mut seen: BTreeSet<Vec<NodeIx>> = BTreeSet::new();

    for _ in 0..request.risk_pool_cap.max(1) {
        cancel.check()?;
        let Some(edges) = penalized_shortest_route(
            snapshot,
            policy,
            request.source,
            request.destination,
            &edge_penalty,
        ) else {
            break;
        };
        let route = route_from_edges(snapshot, request.source, edges);
        if !seen.insert(route.nodes.clone()) {
            break;
        }
        for &edge_ix in &route.edges {
            // Each reuse costs four extra hops, enough to prefer a modestly longer detour.
            edge_penalty[edge_ix as usize] = edge_penalty[edge_ix as usize].saturating_add(4);
        }
        pool.push(route);
    }

    if pool.len() >= request.risk_pool_cap.max(1) {
        warnings.push(AnalysisWarning::ExactModeAborted {
            reason: "risk candidate pool reached its configured cap".into(),
        });
    }
    if pool.is_empty() {
        return Ok(IndependentRouteResult {
            mode: request.mode,
            max_route_count: 0,
            routes: Vec::new(),
            min_cut_links: Vec::new(),
            min_cut_nodes: Vec::new(),
            shared_nodes: Vec::new(),
            shared_risk_groups: Vec::new(),
            warnings: Vec::new(),
        });
    }

    let risk_sets: Vec<BTreeSet<String>> = pool
        .iter()
        .map(|route| risk_set(snapshot, route, request.ignore_endpoint_risk))
        .collect();
    // The node budget bounds the otherwise exponential search.
    let (chosen, budget_exhausted) = largest_risk_disjoint_subset(&risk_sets, 200_000, cancel)?;
    if budget_exhausted {
        warnings.push(AnalysisWarning::ExactModeAborted {
            reason: "risk-disjoint search hit its node budget".to_string(),
        });
    }
    warnings.push(AnalysisWarning::RiskDisjointNotProvenOptimal);

    let mut routes: Vec<DisjointRoute> = chosen.iter().map(|&i| pool[i].clone()).collect();
    routes.sort_by(|a, b| {
        a.hop_count
            .cmp(&b.hop_count)
            .then_with(|| a.nodes.cmp(&b.nodes))
    });
    let max_route_count = routes.len();
    if let Some(limit) = request.max_routes {
        routes.truncate(limit);
    }

    Ok(IndependentRouteResult {
        mode: request.mode,
        max_route_count,
        routes,
        min_cut_links: Vec::new(),
        min_cut_nodes: Vec::new(),
        shared_nodes: Vec::new(),
        shared_risk_groups: Vec::new(),
        warnings: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::fixtures::{self, SnapshotBuilder, any_link};

    fn run(
        snapshot: &NetworkSnapshot,
        source: NodeIx,
        destination: NodeIx,
        mode: DisjointMode,
    ) -> IndependentRouteResult {
        independent_routes(
            snapshot,
            &any_link(),
            &IndependentRouteRequest::new(source, destination, mode),
            &CancellationToken::default(),
        )
        .unwrap()
    }

    #[test]
    fn a_diamond_carries_two_edge_and_node_disjoint_routes() {
        let snapshot = fixtures::diamond();
        for mode in [DisjointMode::Edge, DisjointMode::Node] {
            let result = run(&snapshot, 0, 3, mode);
            assert_eq!(result.max_route_count, 2, "{mode:?}");
            assert_eq!(result.routes.len(), 2, "{mode:?}");
            assert!(result.shared_nodes.is_empty(), "{mode:?}");
        }
    }

    #[test]
    fn a_chain_carries_exactly_one_route() {
        let result = run(&fixtures::chain(4), 0, 3, DisjointMode::Edge);
        assert_eq!(result.max_route_count, 1);
        assert_eq!(result.routes[0].nodes, vec![0, 1, 2, 3]);
    }

    #[test]
    fn routes_sharing_an_intermediate_node_are_edge_disjoint_but_not_node_disjoint() {
        // Two parallel ways into 1 and two ways out, all funneling through 1.
        let snapshot = SnapshotBuilder::with_nodes(6)
            .directed(0, 1, 20.0)
            .directed(0, 2, 20.0)
            .directed(2, 1, 20.0)
            .directed(1, 3, 20.0)
            .directed(1, 4, 20.0)
            .directed(3, 5, 20.0)
            .directed(4, 5, 20.0)
            .build();

        let edge = run(&snapshot, 0, 5, DisjointMode::Edge);
        assert_eq!(edge.max_route_count, 2);
        assert_eq!(edge.shared_nodes, vec![1]);

        let node = run(&snapshot, 0, 5, DisjointMode::Node);
        assert_eq!(node.max_route_count, 1);
        assert_eq!(node.min_cut_nodes, vec![1]);
    }

    #[test]
    fn every_returned_route_is_a_valid_simple_path_between_the_requested_nodes() {
        let snapshot = SnapshotBuilder::with_nodes(7)
            .mutual(0, 1)
            .mutual(0, 2)
            .mutual(0, 3)
            .mutual(1, 4)
            .mutual(2, 5)
            .mutual(3, 5)
            .mutual(4, 6)
            .mutual(5, 6)
            .build();
        let result = run(&snapshot, 0, 6, DisjointMode::Edge);
        assert!(result.max_route_count >= 2);
        assert_eq!(result.routes.len(), result.max_route_count);

        for route in &result.routes {
            assert_eq!(*route.nodes.first().unwrap(), 0);
            assert_eq!(*route.nodes.last().unwrap(), 6);
            assert_eq!(route.edges.len(), route.nodes.len() - 1);
            let unique: BTreeSet<NodeIx> = route.nodes.iter().copied().collect();
            assert_eq!(unique.len(), route.nodes.len(), "path must be simple");
            for (window, &edge_ix) in route.nodes.windows(2).zip(&route.edges) {
                let edge = &snapshot.edges[edge_ix as usize];
                assert_eq!((edge.from, edge.to), (window[0], window[1]));
                assert!(any_link().accepts(edge));
            }
        }

        // Edge-disjoint means literally no shared directed link.
        let mut used: BTreeSet<EdgeIx> = BTreeSet::new();
        for route in &result.routes {
            for &edge_ix in &route.edges {
                assert!(used.insert(edge_ix), "routes must not share a link");
            }
        }
    }

    #[test]
    fn the_minimum_cut_explains_the_route_count() {
        let result = run(&fixtures::chain(4), 0, 3, DisjointMode::Edge);
        assert_eq!(result.min_cut_links.len(), result.max_route_count);
        // Cutting the reported links must actually sever the graph.
        assert!(!result.min_cut_links.is_empty());
    }

    #[test]
    fn asymmetric_links_are_respected_in_both_directions() {
        // 0 -> 1 -> 2 exists; the reverse direction is missing at the last hop.
        let snapshot = SnapshotBuilder::with_nodes(3)
            .mutual(0, 1)
            .directed(1, 2, 20.0)
            .build();
        assert_eq!(run(&snapshot, 0, 2, DisjointMode::Edge).max_route_count, 1);
        assert_eq!(run(&snapshot, 2, 0, DisjointMode::Edge).max_route_count, 0);
    }

    #[test]
    fn routes_on_distinct_nodes_sharing_a_tower_are_not_risk_disjoint() {
        let snapshot = fixtures::diamond_one_shared_risk();
        let graph_disjoint = run(&snapshot, 0, 3, DisjointMode::Node);
        assert_eq!(graph_disjoint.max_route_count, 2);
        // Graph-disjoint, but both alternatives die with the same tower, and the
        // result says so instead of implying two independent routes.
        assert_eq!(graph_disjoint.shared_risk_groups, vec!["tower:beacon"]);

        let risk = run(&snapshot, 0, 3, DisjointMode::Risk);
        assert_eq!(risk.max_route_count, 1);
        assert!(risk.shared_risk_groups.is_empty());
        assert!(
            risk.warnings
                .contains(&AnalysisWarning::RiskDisjointNotProvenOptimal)
        );
    }

    #[test]
    fn two_towers_give_two_risk_disjoint_routes() {
        let snapshot = SnapshotBuilder::with_nodes(4)
            .risk(1, "tower:north")
            .risk(2, "tower:south")
            .mutual(0, 1)
            .mutual(0, 2)
            .mutual(1, 3)
            .mutual(2, 3)
            .build();
        let result = run(&snapshot, 0, 3, DisjointMode::Risk);
        assert_eq!(result.max_route_count, 2);
        assert!(result.shared_risk_groups.is_empty());
    }

    #[test]
    fn an_unreachable_destination_returns_no_routes_rather_than_an_error() {
        let result = run(&fixtures::two_components(), 0, 3, DisjointMode::Edge);
        assert_eq!(result.max_route_count, 0);
        assert!(result.routes.is_empty());
    }

    #[test]
    fn invalid_endpoints_are_rejected_before_any_search() {
        let snapshot = fixtures::diamond();
        let same = independent_routes(
            &snapshot,
            &any_link(),
            &IndependentRouteRequest::new(1, 1, DisjointMode::Edge),
            &CancellationToken::default(),
        );
        assert!(matches!(same, Err(AnalysisError::InvalidInput(_))));

        let out_of_range = independent_routes(
            &snapshot,
            &any_link(),
            &IndependentRouteRequest::new(0, 99, DisjointMode::Edge),
            &CancellationToken::default(),
        );
        assert!(matches!(out_of_range, Err(AnalysisError::InvalidInput(_))));
    }

    #[test]
    fn a_canceled_risk_search_stops_before_growing_the_candidate_pool() {
        let snapshot = fixtures::diamond();
        let cancel = CancellationToken::default();
        cancel.cancel();
        let result = independent_routes(
            &snapshot,
            &any_link(),
            &IndependentRouteRequest::new(0, 3, DisjointMode::Risk),
            &cancel,
        );
        assert!(matches!(result, Err(AnalysisError::Canceled)));
    }

    #[test]
    fn a_policy_floor_can_remove_the_second_route() {
        let snapshot = SnapshotBuilder::with_nodes(4)
            .mutual_at(0, 1, 20.0)
            .mutual_at(1, 3, 20.0)
            .mutual_at(0, 2, 4.0)
            .mutual_at(2, 3, 4.0)
            .build();
        let request = IndependentRouteRequest::new(0, 3, DisjointMode::Edge);
        let cancel = CancellationToken::default();
        assert_eq!(
            independent_routes(&snapshot, &any_link(), &request, &cancel)
                .unwrap()
                .max_route_count,
            2
        );
        assert_eq!(
            independent_routes(&snapshot, &fixtures::at_least(10.0), &request, &cancel)
                .unwrap()
                .max_route_count,
            1
        );
    }

    #[test]
    fn results_are_identical_across_repeated_runs() {
        let snapshot = fixtures::diamond();
        let first = run(&snapshot, 0, 3, DisjointMode::Edge);
        let second = run(&snapshot, 0, 3, DisjointMode::Edge);
        let route_nodes = |r: &IndependentRouteResult| {
            r.routes.iter().map(|x| x.nodes.clone()).collect::<Vec<_>>()
        };
        assert_eq!(route_nodes(&first), route_nodes(&second));
    }
}

/// Cross-checks the flow machinery against exhaustive search on small graphs.
///
/// Max-flow, its decomposition, and the minimum cut are each easy to get subtly
/// wrong in ways that still look plausible — a route count that is right but a
/// cut that is not, or paths that share an edge only on dense inputs. Brute
/// force over every vertex subset is independent of the algorithm under test,
/// so agreement is evidence rather than a restatement.
#[cfg(test)]
mod brute_force_tests {
    use super::*;
    use crate::analysis::fixtures::{SnapshotBuilder, any_link};
    use std::collections::BTreeSet;

    /// Deterministic xorshift, so any failure is reproducible.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn chance(&mut self, percent: u64) -> bool {
            self.next() % 100 < percent
        }
    }

    fn random_graph(rng: &mut Rng, node_count: usize, density: u64) -> NetworkSnapshot {
        let mut builder = SnapshotBuilder::with_nodes(node_count);
        for from in 0..node_count as NodeIx {
            for to in 0..node_count as NodeIx {
                if from != to && rng.chance(density) {
                    builder = builder.directed(from, to, 20.0);
                }
            }
        }
        builder.build()
    }

    fn edge_exists(snapshot: &NetworkSnapshot, from: NodeIx, to: NodeIx) -> bool {
        snapshot.find_edge(from, to).is_some()
    }

    /// Minimum s-t edge cut, by trying every vertex subset containing the source
    /// but not the sink. Exponential, which is why the graphs stay tiny.
    fn brute_force_min_edge_cut(snapshot: &NetworkSnapshot, source: NodeIx, sink: NodeIx) -> usize {
        let node_count = snapshot.nodes.len();
        let mut best = usize::MAX;
        for mask in 0u32..(1 << node_count) {
            let in_set = |node: NodeIx| mask & (1 << u32::from(node)) != 0;
            if !in_set(source) || in_set(sink) {
                continue;
            }
            let mut crossing = 0;
            for from in 0..node_count as NodeIx {
                if !in_set(from) {
                    continue;
                }
                for to in 0..node_count as NodeIx {
                    if !in_set(to) && edge_exists(snapshot, from, to) {
                        crossing += 1;
                    }
                }
            }
            best = best.min(crossing);
        }
        best
    }

    /// Whether the sink is reachable from the source with `removed` deleted.
    fn reachable_without(
        snapshot: &NetworkSnapshot,
        source: NodeIx,
        sink: NodeIx,
        removed: &BTreeSet<NodeIx>,
    ) -> bool {
        let mut seen = vec![false; snapshot.nodes.len()];
        let mut stack = vec![source];
        seen[usize::from(source)] = true;
        while let Some(node) = stack.pop() {
            if node == sink {
                return true;
            }
            for &edge_ix in snapshot.outgoing[usize::from(node)].iter() {
                let next = snapshot.edges[edge_ix as usize].to;
                if removed.contains(&next) || seen[usize::from(next)] {
                    continue;
                }
                seen[usize::from(next)] = true;
                stack.push(next);
            }
        }
        false
    }

    /// Smallest set of intermediate vertices whose removal separates the pair.
    /// By Menger's theorem that equals the number of node-disjoint paths.
    fn brute_force_min_vertex_cut(
        snapshot: &NetworkSnapshot,
        source: NodeIx,
        sink: NodeIx,
    ) -> Option<usize> {
        if edge_exists(snapshot, source, sink) {
            // A direct edge cannot be cut by removing intermediates, so the
            // vertex form of Menger's theorem does not apply to this pair.
            return None;
        }
        let node_count = snapshot.nodes.len();
        let intermediates: Vec<NodeIx> = (0..node_count as NodeIx)
            .filter(|&node| node != source && node != sink)
            .collect();
        for size in 0..=intermediates.len() {
            for mask in 0u32..(1u32 << intermediates.len()) {
                if (mask.count_ones() as usize) != size {
                    continue;
                }
                let removed: BTreeSet<NodeIx> = intermediates
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| mask & (1 << i) != 0)
                    .map(|(_, &node)| node)
                    .collect();
                if !reachable_without(snapshot, source, sink, &removed) {
                    return Some(size);
                }
            }
        }
        unreachable!("removing every intermediate must disconnect the pair")
    }

    fn run(snapshot: &NetworkSnapshot, mode: DisjointMode) -> IndependentRouteResult {
        independent_routes(
            snapshot,
            &any_link(),
            &IndependentRouteRequest::new(0, 1, mode),
            &CancellationToken::default(),
        )
        .unwrap()
    }

    #[test]
    fn edge_disjoint_count_equals_the_minimum_edge_cut() {
        let mut rng = Rng(0x5EED_1234_ABCD_0001);
        for case in 0..300 {
            let snapshot = random_graph(&mut rng, 6, 35);
            let result = run(&snapshot, DisjointMode::Edge);
            let expected = brute_force_min_edge_cut(&snapshot, 0, 1);
            assert_eq!(
                result.max_route_count, expected,
                "case {case}: max flow disagrees with the minimum cut"
            );
            assert_eq!(
                result.min_cut_links.len(),
                expected,
                "case {case}: reported cut is the wrong size"
            );
        }
    }

    #[test]
    fn every_decomposed_route_is_simple_valid_and_edge_disjoint() {
        let mut rng = Rng(0x5EED_1234_ABCD_0002);
        for case in 0..300 {
            let snapshot = random_graph(&mut rng, 6, 40);
            let result = run(&snapshot, DisjointMode::Edge);

            // One concrete route per unit of flow, or the count is a claim the
            // result cannot back up.
            assert_eq!(
                result.routes.len(),
                result.max_route_count,
                "case {case}: route count does not match the flow"
            );

            let mut used_edges: BTreeSet<EdgeIx> = BTreeSet::new();
            for route in &result.routes {
                assert_eq!(*route.nodes.first().unwrap(), 0, "case {case}");
                assert_eq!(*route.nodes.last().unwrap(), 1, "case {case}");
                assert_eq!(route.edges.len(), route.nodes.len() - 1, "case {case}");

                let unique: BTreeSet<NodeIx> = route.nodes.iter().copied().collect();
                assert_eq!(
                    unique.len(),
                    route.nodes.len(),
                    "case {case}: path is not simple"
                );

                for (pair, &edge_ix) in route.nodes.windows(2).zip(&route.edges) {
                    let edge = &snapshot.edges[edge_ix as usize];
                    assert_eq!((edge.from, edge.to), (pair[0], pair[1]), "case {case}");
                    assert!(used_edges.insert(edge_ix), "case {case}: shared edge");
                }
            }
        }
    }

    #[test]
    fn cutting_the_reported_links_actually_separates_the_pair() {
        let mut rng = Rng(0x5EED_1234_ABCD_0003);
        for case in 0..200 {
            let snapshot = random_graph(&mut rng, 6, 35);
            let result = run(&snapshot, DisjointMode::Edge);
            if result.max_route_count == 0 {
                continue;
            }

            let cut: BTreeSet<(NodeIx, NodeIx)> = result.min_cut_links.iter().copied().collect();
            let mut seen = vec![false; snapshot.nodes.len()];
            let mut stack = vec![0 as NodeIx];
            seen[0] = true;
            while let Some(node) = stack.pop() {
                for &edge_ix in snapshot.outgoing[usize::from(node)].iter() {
                    let edge = &snapshot.edges[edge_ix as usize];
                    if cut.contains(&(edge.from, edge.to)) || seen[usize::from(edge.to)] {
                        continue;
                    }
                    seen[usize::from(edge.to)] = true;
                    stack.push(edge.to);
                }
            }
            assert!(
                !seen[1],
                "case {case}: destination still reachable after removing the reported cut"
            );
        }
    }

    #[test]
    fn node_disjoint_count_equals_the_minimum_vertex_cut() {
        let mut rng = Rng(0x5EED_1234_ABCD_0004);
        let mut checked = 0;
        for case in 0..300 {
            let snapshot = random_graph(&mut rng, 6, 35);
            let Some(expected) = brute_force_min_vertex_cut(&snapshot, 0, 1) else {
                continue;
            };
            checked += 1;
            let result = run(&snapshot, DisjointMode::Node);
            assert_eq!(
                result.max_route_count, expected,
                "case {case}: node-disjoint count disagrees with the vertex cut"
            );

            let mut used: BTreeSet<NodeIx> = BTreeSet::new();
            for route in &result.routes {
                for &node in &route.nodes[1..route.nodes.len() - 1] {
                    assert!(used.insert(node), "case {case}: shared intermediate node");
                }
            }
        }
        assert!(checked > 50, "the generator produced too few usable cases");
    }
}
