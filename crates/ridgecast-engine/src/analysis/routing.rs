use super::snapshot::{EdgeIx, LinkPolicy, NetworkSnapshot, NodeIx};
use crate::analysis::jobs::CancellationToken;
use std::cmp::Ordering;
use std::collections::BinaryHeap;

/// What a route search minimizes (or, for `HighestBottleneckMargin`, maximizes).
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteObjective {
    /// Sum of `1 / (success * phy_rate)` per hop: a proxy for time on air per bit.
    LowestAirtime,
    /// Widest path: maximize the smallest fade margin along the route.
    HighestBottleneckMargin,
    /// Maximize the product of per-hop success probabilities.
    HighestReliability,
    /// Needs an explicit latency model; unmodeled latency yields no route.
    LowestLatency,
    FewestHops,
    /// Costed exactly like `LowestAirtime` today. The plan's fuller definition (airtime first,
    /// then higher bottleneck margin, then fewer hops) is not implemented, because the margin
    /// tie-break is not additive and would need a second pass over equal-cost routes.
    Hybrid,
}

/// A source/destination query over dense `NodeIx` values.
#[derive(Clone, Debug)]
pub struct RouteRequest {
    pub source: NodeIx,
    pub destination: NodeIx,
    pub policy: LinkPolicy,
    pub objective: RouteObjective,
    // Constraints
    /// Extra per-link margin floor, in tenths of a dB, on top of `policy`.
    pub minimum_margin_db_tenths: Option<i16>,
    /// Nodes the route may not enter. Not applied to the source.
    pub avoid_nodes: Vec<NodeIx>,
    /// Shared-risk groups the route may not use: a link carrying one of these groups, or a
    /// node (other than the source) that does, is skipped. Empty means no restriction.
    pub avoid_risk_groups: Vec<String>,
}

/// Whether `edge`, or the node it enters, belongs to a risk group the request avoids.
///
/// The node check uses the far endpoint only, matching `avoid_nodes`: the source is where the
/// route starts, so it cannot be avoided.
fn uses_avoided_risk_group(
    snapshot: &NetworkSnapshot,
    req: &RouteRequest,
    edge: &super::snapshot::AnalysisEdge,
) -> bool {
    if req.avoid_risk_groups.is_empty() {
        return false;
    }
    let node_groups = snapshot
        .nodes
        .get(usize::from(edge.to))
        .map_or(&[][..], |node| &node.shared_risk_groups[..]);
    edge.shared_risk_groups
        .iter()
        .chain(node_groups.iter())
        .any(|group| req.avoid_risk_groups.contains(group))
}

/// A route from source to destination. `nodes` has one more entry than `edges`.
#[derive(Clone, Debug)]
pub struct RouteResult {
    pub nodes: Vec<NodeIx>,
    pub edges: Vec<EdgeIx>,
    pub hop_count: u16,
    /// Objective value in the objective's own units (hops, ms, summed airtime proxy, summed
    /// `-ln(success)`). For `HighestBottleneckMargin` it is the bottleneck margin in dB, where
    /// larger is better.
    pub total_cost: f64,
    pub bottleneck_margin_db: Option<f32>,
    /// Never filled by routing; reserved for the throughput model.
    pub bottleneck_goodput_bps: Option<f64>,
    /// Product of per-hop success probabilities.
    pub expected_reliability: Option<f64>,
    /// `None` when the snapshot has no latency model, rather than a misleading 0.
    pub total_latency_ms: Option<f64>,
}

#[derive(Copy, Clone, PartialEq)]
struct State {
    cost: f64,
    position: NodeIx,
}

impl Eq for State {}

impl Ord for State {
    fn cmp(&self, other: &Self) -> Ordering {
        // Costs are compared in reverse so `BinaryHeap` (a max-heap) pops the lowest first.
        // Ties compare positions to keep `Ord` consistent with `PartialEq`.
        other
            .cost
            .partial_cmp(&self.cost)
            .unwrap_or(Ordering::Equal)
            .then_with(|| self.position.cmp(&other.position))
    }
}

impl PartialOrd for State {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Dijkstra (or widest-path for `HighestBottleneckMargin`) from source to destination.
///
/// Returns `None` when no policy-accepted route exists, when source equals destination, or when
/// `LowestLatency` is requested without a latency model. Edge costs may be infinite (airtime
/// with an unavailable PHY rate), which makes such links effectively unusable for that objective.
pub fn find_best_route(snapshot: &NetworkSnapshot, req: &RouteRequest) -> Option<RouteResult> {
    // Do not turn a missing latency model into a fictional zero-latency route.
    let latency_modeled = snapshot.latency_modeled;
    if req.objective == RouteObjective::LowestLatency && !latency_modeled {
        return None;
    }

    let num_nodes = snapshot.nodes.len();
    let mut dist = vec![f64::INFINITY; num_nodes];
    let mut previous_edge = vec![None; num_nodes];
    let mut previous_node = vec![None; num_nodes];
    let mut heap = BinaryHeap::new();

    // `State` orders so the heap pops the *smallest* key first, which is what
    // Dijkstra wants. Widest path wants the largest width first, so in that mode
    // the key is the negated width and `value` below converts back. Getting this
    // wrong is not a slow search but a wrong answer: the loop stops the moment
    // the destination is popped, so a bad pop order returns the first path found
    // rather than the best one.
    let is_widest = req.objective == RouteObjective::HighestBottleneckMargin;

    if is_widest {
        dist.fill(f64::NEG_INFINITY);
        dist[usize::from(req.source)] = f64::INFINITY;
        heap.push(State {
            cost: f64::NEG_INFINITY,
            position: req.source,
        });
    } else {
        dist[usize::from(req.source)] = 0.0;
        heap.push(State {
            cost: 0.0,
            position: req.source,
        });
    }

    while let Some(State { cost, position }) = heap.pop() {
        let value = if is_widest { -cost } else { cost };
        if position == req.destination {
            break;
        }

        // Stale heap entry: a better way to this node was found after it was queued.
        if !is_widest && value > dist[usize::from(position)] {
            continue;
        }
        if is_widest && value < dist[usize::from(position)] {
            continue;
        }

        for &edge_ix in snapshot.outgoing[usize::from(position)].iter() {
            let edge = &snapshot.edges[edge_ix as usize];
            if !req.policy.accepts(edge) {
                continue;
            }
            if req.objective == RouteObjective::LowestLatency
                && (!edge.latency_ms.is_finite() || edge.latency_ms < 0.0)
            {
                continue;
            }
            if req.avoid_nodes.contains(&edge.to) || uses_avoided_risk_group(snapshot, req, edge) {
                continue;
            }
            if let Some(min_margin) = req.minimum_margin_db_tenths {
                let margin_tenths = (edge.rx_margin_db * 10.0).round() as i16;
                if margin_tenths < min_margin {
                    continue;
                }
            }

            let next = edge.to;
            let next_i = usize::from(next);

            if is_widest {
                let min_margin_on_path = value.min(edge.rx_margin_db as f64);
                if min_margin_on_path > dist[next_i] {
                    dist[next_i] = min_margin_on_path;
                    previous_edge[next_i] = Some(edge_ix);
                    previous_node[next_i] = Some(position);
                    heap.push(State {
                        cost: -min_margin_on_path,
                        position: next,
                    });
                }
            } else {
                let edge_cost = match req.objective {
                    RouteObjective::LowestAirtime => {
                        let success = (edge.success_probability as f64).clamp(1e-6, 1.0);
                        // Simplified proxy for airtime: expected transmissions per bit-time.
                        // Unavailable rate (0 bps) is infinite cost, not a free link.
                        if edge.phy_rate_bps > 0.0 {
                            (1.0 / success) * (1.0 / edge.phy_rate_bps)
                        } else {
                            f64::INFINITY
                        }
                    }
                    RouteObjective::HighestReliability => {
                        let success = (edge.success_probability as f64).clamp(1e-9, 1.0);
                        -success.ln()
                    }
                    RouteObjective::LowestLatency => edge.latency_ms as f64,
                    RouteObjective::FewestHops => 1.0,
                    RouteObjective::Hybrid => {
                        let success = (edge.success_probability as f64).clamp(1e-6, 1.0);
                        if edge.phy_rate_bps > 0.0 {
                            (1.0 / success) * (1.0 / edge.phy_rate_bps)
                        } else {
                            f64::INFINITY
                        }
                    }
                    RouteObjective::HighestBottleneckMargin => unreachable!(),
                };

                let next_cost = value + edge_cost;

                if next_cost < dist[next_i] {
                    heap.push(State {
                        cost: next_cost,
                        position: next,
                    });
                    dist[next_i] = next_cost;
                    previous_edge[next_i] = Some(edge_ix);
                    previous_node[next_i] = Some(position);
                }
            }
        }
    }

    // Reconstruct path
    let dest_i = usize::from(req.destination);
    previous_node[dest_i]?;

    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut current = req.destination;

    let mut min_margin: Option<f32> = None;
    let mut rel = 1.0;
    let mut lat = 0.0;

    while current != req.source {
        nodes.push(current);
        let curr_i = usize::from(current);
        let p_edge = previous_edge[curr_i].unwrap();
        let p_node = previous_node[curr_i].unwrap();
        edges.push(p_edge);

        let edge = &snapshot.edges[p_edge as usize];
        if min_margin.is_none() || edge.rx_margin_db < min_margin.unwrap() {
            min_margin = Some(edge.rx_margin_db);
        }
        rel *= edge.success_probability as f64;
        lat += edge.latency_ms as f64;

        current = p_node;
    }
    nodes.push(req.source);

    nodes.reverse();
    edges.reverse();

    let hop_count = edges.len() as u16;
    Some(RouteResult {
        nodes,
        edges,
        hop_count,
        total_cost: dist[dest_i],
        bottleneck_margin_db: min_margin,
        bottleneck_goodput_bps: None, // Requires throughput model
        expected_reliability: Some(rel),
        total_latency_ms: (latency_modeled && lat.is_finite()).then_some(lat),
    })
}

/// Finds up to `limit` distinct simple routes, ordered by the requested cost.
///
/// This intentionally enumerates only loop-free paths: a route that revisits a
/// node cannot improve either hop count or end-to-end reliability. Network
/// planning graphs are modest enough that the bounded result set is more
/// useful here than a heavyweight all-path precomputation.
///
/// Returns nothing for `HighestBottleneckMargin` (not a summed cost) or `LowestLatency` without
/// a latency model. On a dense graph the search stops at a step budget and may return a
/// non-optimal or short list without saying so.
pub fn find_best_routes(
    snapshot: &NetworkSnapshot,
    req: &RouteRequest,
    limit: usize,
) -> Vec<RouteResult> {
    find_best_routes_cancellable(snapshot, req, limit, &CancellationToken::new())
}

/// Finds up to `limit` distinct simple routes, respecting cancellation and a bounded
/// exploration step budget to prevent combinatorial explosion on dense networks.
pub fn find_best_routes_cancellable(
    snapshot: &NetworkSnapshot,
    req: &RouteRequest,
    limit: usize,
    cancel: &CancellationToken,
) -> Vec<RouteResult> {
    if limit == 0
        || (req.objective == RouteObjective::LowestLatency && !snapshot.latency_modeled)
        || cancel.is_canceled()
    {
        return Vec::new();
    }

    #[derive(Clone)]
    struct Candidate {
        nodes: Vec<NodeIx>,
        edges: Vec<EdgeIx>,
        cost: f64,
        bottleneck_margin_db: f32,
        reliability: f64,
        latency_ms: f64,
    }

    let mut candidates: Vec<Candidate> = Vec::with_capacity(limit);
    let mut visited = vec![false; snapshot.nodes.len()];
    let mut path = Candidate {
        nodes: vec![req.source],
        edges: Vec::new(),
        cost: 0.0,
        bottleneck_margin_db: f32::INFINITY,
        reliability: 1.0,
        latency_ms: 0.0,
    };
    visited[usize::from(req.source)] = true;

    // Visit budget across the whole DFS; keeps the worst case (millions of simple paths on a
    // dense graph) bounded on the caller's thread.
    const MAX_SEARCH_STEPS: usize = 50_000;
    let mut steps = 0usize;

    #[expect(
        clippy::too_many_arguments,
        reason = "Recursive search reuses visited, path and candidate buffers across branches"
    )]
    fn visit(
        snapshot: &NetworkSnapshot,
        req: &RouteRequest,
        node: NodeIx,
        limit: usize,
        visited: &mut [bool],
        path: &mut Candidate,
        candidates: &mut Vec<Candidate>,
        steps: &mut usize,
        cancel: &CancellationToken,
    ) {
        if cancel.is_canceled() || *steps >= MAX_SEARCH_STEPS {
            return;
        }
        *steps += 1;

        if node == req.destination {
            if !path.edges.is_empty() {
                let pos = candidates
                    .binary_search_by(|c: &Candidate| {
                        c.cost
                            .partial_cmp(&path.cost)
                            .unwrap_or(Ordering::Equal)
                            .then_with(|| c.nodes.cmp(&path.nodes))
                    })
                    .unwrap_or_else(|e| e);

                if pos < limit {
                    candidates.insert(pos, path.clone());
                    if candidates.len() > limit {
                        candidates.pop();
                    }
                }
            }
            return;
        }

        let mut outgoing: Vec<(f64, EdgeIx, NodeIx)> = snapshot.outgoing[usize::from(node)]
            .iter()
            .filter_map(|&edge_ix| {
                let edge = &snapshot.edges[edge_ix as usize];
                let next = edge.to;
                if visited[usize::from(next)]
                    || !req.policy.accepts(edge)
                    || req.avoid_nodes.contains(&next)
                    || uses_avoided_risk_group(snapshot, req, edge)
                {
                    return None;
                }
                if let Some(min_margin) = req.minimum_margin_db_tenths
                    && ((edge.rx_margin_db * 10.0).round() as i16) < min_margin
                {
                    return None;
                }

                let edge_cost = match req.objective {
                    RouteObjective::FewestHops => 1.0,
                    RouteObjective::HighestReliability => {
                        -(edge.success_probability as f64).clamp(1e-9, 1.0).ln()
                    }
                    RouteObjective::LowestLatency => {
                        if !edge.latency_ms.is_finite() || edge.latency_ms < 0.0 {
                            return None;
                        }
                        edge.latency_ms as f64
                    }
                    RouteObjective::LowestAirtime | RouteObjective::Hybrid => {
                        let success = (edge.success_probability as f64).clamp(1e-6, 1.0);
                        if edge.phy_rate_bps > 0.0 {
                            (1.0 / success) * (1.0 / edge.phy_rate_bps)
                        } else {
                            f64::INFINITY
                        }
                    }
                    RouteObjective::HighestBottleneckMargin => return None,
                };
                Some((edge_cost, edge_ix, next))
            })
            .collect();

        outgoing.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(Ordering::Equal));

        for (edge_cost, edge_ix, next) in outgoing {
            if cancel.is_canceled() || *steps >= MAX_SEARCH_STEPS {
                return;
            }

            let worst_best_cost = if candidates.len() >= limit {
                candidates.last().map(|c| c.cost).unwrap_or(f64::INFINITY)
            } else {
                f64::INFINITY
            };

            if candidates.len() >= limit && path.cost + edge_cost > worst_best_cost {
                // Outgoing is sorted ascending by edge_cost; later edges will also exceed.
                // Valid because all edge costs are non-negative.
                break;
            }

            let edge = &snapshot.edges[edge_ix as usize];
            let previous_cost = path.cost;
            let previous_bottleneck = path.bottleneck_margin_db;
            let previous_reliability = path.reliability;
            let previous_latency = path.latency_ms;

            visited[usize::from(next)] = true;
            path.nodes.push(next);
            path.edges.push(edge_ix);
            path.cost += edge_cost;
            path.bottleneck_margin_db = path.bottleneck_margin_db.min(edge.rx_margin_db);
            path.reliability *= edge.success_probability as f64;
            path.latency_ms += edge.latency_ms as f64;

            visit(
                snapshot, req, next, limit, visited, path, candidates, steps, cancel,
            );

            path.latency_ms = previous_latency;
            path.reliability = previous_reliability;
            path.bottleneck_margin_db = previous_bottleneck;
            path.cost = previous_cost;
            path.edges.pop();
            path.nodes.pop();
            visited[usize::from(next)] = false;
        }
    }

    visit(
        snapshot,
        req,
        req.source,
        limit,
        &mut visited,
        &mut path,
        &mut candidates,
        &mut steps,
        cancel,
    );

    candidates
        .into_iter()
        .map(|candidate| RouteResult {
            hop_count: candidate.edges.len() as u16,
            nodes: candidate.nodes,
            edges: candidate.edges,
            total_cost: candidate.cost,
            bottleneck_margin_db: Some(candidate.bottleneck_margin_db),
            bottleneck_goodput_bps: None,
            expected_reliability: Some(candidate.reliability),
            total_latency_ms: (snapshot.latency_modeled && candidate.latency_ms.is_finite())
                .then_some(candidate.latency_ms),
        })
        .collect()
}

/// The limiting edge on a route for each metric; `None` only for an empty route. Unknown (NaN)
/// latency never counts as the highest.
#[derive(Clone, Debug)]
pub struct WeakestLinkResult {
    pub lowest_rf_margin_edge: Option<EdgeIx>,
    pub lowest_success_prob_edge: Option<EdgeIx>,
    pub lowest_phy_rate_edge: Option<EdgeIx>,
    pub highest_latency_edge: Option<EdgeIx>,
}

pub fn analyze_weakest_link(
    snapshot: &NetworkSnapshot,
    route_edges: &[EdgeIx],
) -> WeakestLinkResult {
    let mut min_margin = f32::INFINITY;
    let mut min_success = f32::INFINITY;
    let mut min_phy = f64::INFINITY;
    let mut max_lat = f32::NEG_INFINITY;

    let mut r = WeakestLinkResult {
        lowest_rf_margin_edge: None,
        lowest_success_prob_edge: None,
        lowest_phy_rate_edge: None,
        highest_latency_edge: None,
    };

    for &edge_ix in route_edges {
        let edge = &snapshot.edges[edge_ix as usize];

        if edge.rx_margin_db < min_margin {
            min_margin = edge.rx_margin_db;
            r.lowest_rf_margin_edge = Some(edge_ix);
        }
        if edge.success_probability < min_success {
            min_success = edge.success_probability;
            r.lowest_success_prob_edge = Some(edge_ix);
        }
        if edge.phy_rate_bps < min_phy {
            min_phy = edge.phy_rate_bps;
            r.lowest_phy_rate_edge = Some(edge_ix);
        }
        if edge.latency_ms > max_lat {
            max_lat = edge.latency_ms;
            r.highest_latency_edge = Some(edge_ix);
        }
    }

    r
}

#[cfg(test)]
mod widest_path_tests {
    use super::*;
    use crate::analysis::fixtures::{SnapshotBuilder, any_link};

    /// A one-hop path with a poor margin against a two-hop path with good
    /// margins. "Highest bottleneck margin" must prefer the wider two-hop route.
    #[test]
    fn widest_path_prefers_margin_over_a_short_weak_hop() {
        let snapshot = SnapshotBuilder::with_nodes(3)
            .directed(0, 2, 5.0)
            .directed(0, 1, 30.0)
            .directed(1, 2, 30.0)
            .build();

        let request = RouteRequest {
            source: 0,
            destination: 2,
            policy: any_link(),
            objective: RouteObjective::HighestBottleneckMargin,
            minimum_margin_db_tenths: None,
            avoid_nodes: vec![],
            avoid_risk_groups: vec![],
        };
        let route = find_best_route(&snapshot, &request).unwrap();
        assert_eq!(route.nodes, vec![0, 1, 2]);
        assert_eq!(route.bottleneck_margin_db, Some(30.0));
    }

    /// Fewest hops still takes the short weak hop on the same graph, so the two
    /// objectives are genuinely doing different things.
    #[test]
    fn fewest_hops_still_takes_the_direct_weak_hop() {
        let snapshot = SnapshotBuilder::with_nodes(3)
            .directed(0, 2, 5.0)
            .directed(0, 1, 30.0)
            .directed(1, 2, 30.0)
            .build();

        let request = RouteRequest {
            source: 0,
            destination: 2,
            policy: any_link(),
            objective: RouteObjective::FewestHops,
            minimum_margin_db_tenths: None,
            avoid_nodes: vec![],
            avoid_risk_groups: vec![],
        };
        let route = find_best_route(&snapshot, &request).unwrap();
        assert_eq!(route.nodes, vec![0, 2]);
    }

    /// A node in an avoided risk group is routed around, for both the single-route search and
    /// the k-best search; an empty list changes nothing.
    #[test]
    fn avoided_risk_groups_force_a_detour() {
        let snapshot = SnapshotBuilder::with_nodes(4)
            .directed(0, 1, 30.0)
            .directed(1, 3, 30.0)
            .directed(0, 2, 30.0)
            .directed(2, 3, 30.0)
            .risk(1, "tower:a")
            .build();
        let mut request = RouteRequest {
            source: 0,
            destination: 3,
            policy: any_link(),
            objective: RouteObjective::FewestHops,
            minimum_margin_db_tenths: None,
            avoid_nodes: vec![],
            avoid_risk_groups: vec![],
        };
        assert_eq!(find_best_routes(&snapshot, &request, 5).len(), 2);
        request.avoid_risk_groups = vec!["tower:a".into()];
        assert_eq!(
            find_best_route(&snapshot, &request).unwrap().nodes,
            vec![0, 2, 3]
        );
        let routes = find_best_routes(&snapshot, &request, 5);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].nodes, vec![0, 2, 3]);
    }
}

#[cfg(test)]
mod best_routes_tests {
    use super::*;
    use crate::analysis::fixtures::{SnapshotBuilder, any_link};
    use crate::analysis::snapshot::AnalysisEdge;
    use std::sync::Arc;

    fn request(objective: RouteObjective) -> RouteRequest {
        RouteRequest {
            source: 0,
            destination: 3,
            policy: any_link(),
            objective,
            minimum_margin_db_tenths: None,
            avoid_nodes: Vec::new(),
            avoid_risk_groups: Vec::new(),
        }
    }

    #[test]
    fn best_routes_returns_distinct_paths_ordered_by_requested_objective() {
        let mut snapshot = SnapshotBuilder::with_nodes(4)
            .directed(0, 3, 20.0)
            .directed(0, 1, 20.0)
            .directed(1, 3, 20.0)
            .directed(0, 2, 20.0)
            .directed(2, 3, 20.0)
            .build();
        let mut edges: Vec<AnalysisEdge> = snapshot.edges.to_vec();
        for edge in &mut edges {
            edge.success_probability = match (edge.from, edge.to) {
                (0, 3) => 0.6,
                (0, 1) | (1, 3) => 0.9,
                _ => 0.8,
            };
        }
        snapshot.edges = Arc::from(edges);

        let fewest = find_best_routes(&snapshot, &request(RouteObjective::FewestHops), 5);
        assert_eq!(
            fewest.iter().map(|route| &route.nodes).collect::<Vec<_>>(),
            vec![&vec![0, 3], &vec![0, 1, 3], &vec![0, 2, 3]]
        );

        let reliable = find_best_routes(&snapshot, &request(RouteObjective::HighestReliability), 5);
        assert_eq!(
            reliable
                .iter()
                .map(|route| &route.nodes)
                .collect::<Vec<_>>(),
            vec![&vec![0, 1, 3], &vec![0, 2, 3], &vec![0, 3]]
        );
    }
}

#[cfg(test)]
mod latency_tests {
    use super::*;
    use crate::analysis::fixtures::{SnapshotBuilder, any_link};

    fn request(objective: RouteObjective) -> RouteRequest {
        RouteRequest {
            source: 0,
            destination: 1,
            policy: any_link(),
            objective,
            minimum_margin_db_tenths: None,
            avoid_nodes: Vec::new(),
            avoid_risk_groups: Vec::new(),
        }
    }

    #[test]
    fn unmodeled_latency_is_not_exported_as_zero() {
        let snapshot = SnapshotBuilder::with_nodes(2)
            .mutual(0, 1)
            .without_latency_model()
            .build();
        let result = find_best_route(&snapshot, &request(RouteObjective::FewestHops)).unwrap();

        assert_eq!(result.total_latency_ms, None);
        assert!(find_best_route(&snapshot, &request(RouteObjective::LowestLatency)).is_none());
    }
}

/// Checks each route objective against every simple path in a small graph.
///
/// A shortest-path search that is subtly wrong still returns *a* path, and on a
/// hand-built example it is usually the right one. Enumerating all simple paths
/// and comparing the resulting metric is what catches an objective that
/// optimizes the wrong thing — as the widest-path ordering bug did.
#[cfg(test)]
mod objective_tests {
    use super::*;
    use crate::analysis::fixtures::{SnapshotBuilder, any_link};
    use crate::analysis::snapshot::AnalysisEdge;
    use std::sync::Arc;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        /// A value in `0.0..1.0`, quantised so equal costs actually occur and
        /// tie-breaking gets exercised.
        fn unit(&mut self) -> f64 {
            (self.next() % 20) as f64 / 20.0
        }
    }

    /// A random digraph with varied margin, reliability, and latency, since the
    /// fixtures deliberately hold those constant.
    fn random_graph(rng: &mut Rng, node_count: usize, density: u64) -> NetworkSnapshot {
        let mut builder = SnapshotBuilder::with_nodes(node_count);
        for from in 0..node_count as NodeIx {
            for to in 0..node_count as NodeIx {
                if from != to && rng.next() % 100 < density {
                    builder = builder.directed(from, to, 20.0);
                }
            }
        }
        let mut snapshot = builder.build();

        let mut edges: Vec<AnalysisEdge> = snapshot.edges.to_vec();
        for edge in edges.iter_mut() {
            edge.rx_margin_db = 5.0 + (rng.next() % 25) as f32;
            edge.success_probability = 0.5 + rng.unit() as f32 * 0.5;
            edge.latency_ms = 1.0 + (rng.next() % 10) as f32;
        }
        snapshot.edges = Arc::from(edges);
        snapshot
    }

    /// Every simple path from `source` to `destination`.
    fn all_simple_paths(
        snapshot: &NetworkSnapshot,
        source: NodeIx,
        destination: NodeIx,
    ) -> Vec<Vec<EdgeIx>> {
        fn walk(
            snapshot: &NetworkSnapshot,
            node: NodeIx,
            destination: NodeIx,
            visited: &mut Vec<bool>,
            path: &mut Vec<EdgeIx>,
            out: &mut Vec<Vec<EdgeIx>>,
        ) {
            if node == destination {
                out.push(path.clone());
                return;
            }
            for &edge_ix in snapshot.outgoing[usize::from(node)].iter() {
                let next = snapshot.edges[edge_ix as usize].to;
                if visited[usize::from(next)] {
                    continue;
                }
                visited[usize::from(next)] = true;
                path.push(edge_ix);
                walk(snapshot, next, destination, visited, path, out);
                path.pop();
                visited[usize::from(next)] = false;
            }
        }

        let mut visited = vec![false; snapshot.nodes.len()];
        visited[usize::from(source)] = true;
        let mut out = Vec::new();
        walk(
            snapshot,
            source,
            destination,
            &mut visited,
            &mut Vec::new(),
            &mut out,
        );
        out
    }

    fn request(snapshot: &NetworkSnapshot, objective: RouteObjective) -> Option<RouteResult> {
        let _ = snapshot;
        find_best_route(
            snapshot,
            &RouteRequest {
                source: 0,
                destination: 1,
                policy: any_link(),
                objective,
                minimum_margin_db_tenths: None,
                avoid_nodes: vec![],
                avoid_risk_groups: vec![],
            },
        )
    }

    #[test]
    fn each_objective_finds_the_optimum_over_every_simple_path() {
        let mut rng = Rng(0x0B7E_C710_0000_0001);
        let mut with_route = 0;

        for case in 0..250 {
            let snapshot = random_graph(&mut rng, 6, 35);
            let paths = all_simple_paths(&snapshot, 0, 1);

            if paths.is_empty() {
                // Unreachable destinations must be reported as such.
                for objective in [
                    RouteObjective::FewestHops,
                    RouteObjective::HighestBottleneckMargin,
                    RouteObjective::HighestReliability,
                    RouteObjective::LowestLatency,
                ] {
                    assert!(
                        request(&snapshot, objective).is_none(),
                        "case {case}: a route was returned where none exists"
                    );
                }
                continue;
            }
            with_route += 1;

            let edge = |ix: EdgeIx| &snapshot.edges[ix as usize];

            // Fewest hops.
            let best_hops = paths.iter().map(Vec::len).min().unwrap();
            let route = request(&snapshot, RouteObjective::FewestHops).unwrap();
            assert_eq!(
                usize::from(route.hop_count),
                best_hops,
                "case {case}: fewest hops"
            );

            // Widest path: maximise the smallest margin along the route.
            let best_margin = paths
                .iter()
                .map(|path| {
                    path.iter()
                        .map(|&ix| edge(ix).rx_margin_db)
                        .fold(f32::INFINITY, f32::min)
                })
                .fold(f32::NEG_INFINITY, f32::max);
            let route = request(&snapshot, RouteObjective::HighestBottleneckMargin).unwrap();
            assert!(
                (route.bottleneck_margin_db.unwrap() - best_margin).abs() < 1e-4,
                "case {case}: widest path found {:?}, best is {best_margin}",
                route.bottleneck_margin_db
            );

            // Highest reliability: maximise the product of per-hop success.
            let best_reliability = paths
                .iter()
                .map(|path| {
                    path.iter()
                        .map(|&ix| f64::from(edge(ix).success_probability))
                        .product::<f64>()
                })
                .fold(f64::NEG_INFINITY, f64::max);
            let route = request(&snapshot, RouteObjective::HighestReliability).unwrap();
            assert!(
                (route.expected_reliability.unwrap() - best_reliability).abs() < 1e-9,
                "case {case}: reliability found {:?}, best is {best_reliability}",
                route.expected_reliability
            );

            // Lowest latency.
            let best_latency = paths
                .iter()
                .map(|path| {
                    path.iter()
                        .map(|&ix| f64::from(edge(ix).latency_ms))
                        .sum::<f64>()
                })
                .fold(f64::INFINITY, f64::min);
            let route = request(&snapshot, RouteObjective::LowestLatency).unwrap();
            assert!(
                (route.total_latency_ms.unwrap() - best_latency).abs() < 1e-9,
                "case {case}: latency found {:?}, best is {best_latency}",
                route.total_latency_ms
            );
        }

        assert!(
            with_route > 100,
            "the generator produced too few reachable cases"
        );
    }

    /// Whatever the objective, the returned path must be a real walk through
    /// the graph from the requested source to the requested destination.
    #[test]
    fn every_returned_route_is_a_valid_simple_path() {
        let mut rng = Rng(0x0B7E_C710_0000_0002);
        for case in 0..250 {
            let snapshot = random_graph(&mut rng, 6, 40);
            for objective in [
                RouteObjective::FewestHops,
                RouteObjective::HighestBottleneckMargin,
                RouteObjective::HighestReliability,
                RouteObjective::LowestLatency,
            ] {
                let Some(route) = request(&snapshot, objective) else {
                    continue;
                };
                assert_eq!(*route.nodes.first().unwrap(), 0, "case {case}");
                assert_eq!(*route.nodes.last().unwrap(), 1, "case {case}");
                assert_eq!(route.edges.len(), route.nodes.len() - 1, "case {case}");
                assert_eq!(
                    usize::from(route.hop_count),
                    route.edges.len(),
                    "case {case}"
                );

                let mut seen = std::collections::BTreeSet::new();
                for &node in &route.nodes {
                    assert!(seen.insert(node), "case {case}: path revisits a node");
                }
                for (pair, &edge_ix) in route.nodes.windows(2).zip(&route.edges) {
                    let edge = &snapshot.edges[edge_ix as usize];
                    assert_eq!((edge.from, edge.to), (pair[0], pair[1]), "case {case}");
                }
            }
        }
    }

    /// A margin floor must be honoured by the search, not merely reported.
    #[test]
    fn a_margin_constraint_excludes_every_link_below_it() {
        let mut rng = Rng(0x0B7E_C710_0000_0003);
        for case in 0..200 {
            let snapshot = random_graph(&mut rng, 6, 40);
            let floor_tenths = 150; // 15.0 dB
            let route = find_best_route(
                &snapshot,
                &RouteRequest {
                    source: 0,
                    destination: 1,
                    policy: any_link(),
                    objective: RouteObjective::FewestHops,
                    minimum_margin_db_tenths: Some(floor_tenths),
                    avoid_nodes: vec![],
                    avoid_risk_groups: vec![],
                },
            );
            let Some(route) = route else { continue };
            for &edge_ix in &route.edges {
                let margin_tenths =
                    (snapshot.edges[edge_ix as usize].rx_margin_db * 10.0).round() as i16;
                assert!(
                    margin_tenths >= floor_tenths,
                    "case {case}: route uses a link below the margin floor"
                );
            }
        }
    }

    #[test]
    fn sibling_routes_do_not_contaminate_bottleneck_margins() {
        let snapshot = SnapshotBuilder::with_nodes(4)
            .directed(0, 1, 1.0)
            .directed(1, 3, 1.0)
            .directed(0, 2, 20.0)
            .directed(2, 3, 20.0)
            .build();
        let request = RouteRequest {
            source: 0,
            destination: 3,
            policy: any_link(),
            objective: RouteObjective::FewestHops,
            minimum_margin_db_tenths: None,
            avoid_nodes: Vec::new(),
            avoid_risk_groups: Vec::new(),
        };
        let routes = find_best_routes(&snapshot, &request, 5);
        assert!(!routes.is_empty(), "expected routes to be found");
        for route in &routes {
            let expected = route
                .edges
                .iter()
                .map(|e| snapshot.edges[*e as usize].rx_margin_db)
                .fold(f32::INFINITY, f32::min);
            assert_eq!(
                route.bottleneck_margin_db,
                Some(expected),
                "route {:?} reported incorrect bottleneck margin",
                route.nodes
            );
        }
    }

    #[test]
    fn dense_graph_best_paths_is_bounded_and_cancellable() {
        // Complete directed graph with 12 nodes: has ~9.8 million simple paths between 0 and 11
        let mut builder = SnapshotBuilder::with_nodes(12);
        for u in 0..12 {
            for v in 0..12 {
                if u != v {
                    builder = builder.directed(u, v, 10.0);
                }
            }
        }
        let snapshot = builder.build();
        let request = RouteRequest {
            source: 0,
            destination: 11,
            policy: any_link(),
            objective: RouteObjective::FewestHops,
            minimum_margin_db_tenths: None,
            avoid_nodes: Vec::new(),
            avoid_risk_groups: Vec::new(),
        };

        // Bounded search must finish quickly and return 5 best paths
        let routes = find_best_routes(&snapshot, &request, 5);
        assert_eq!(routes.len(), 5);
        // The first route must be the 1-hop direct route
        assert_eq!(routes[0].hop_count, 1);
        assert_eq!(routes[0].nodes, vec![0, 11]);
        // Subsequent routes must be 2-hop routes
        for r in &routes[1..] {
            assert_eq!(r.hop_count, 2);
        }

        // Test cancellation token halts immediately
        let cancel = CancellationToken::new();
        cancel.cancel();
        let cancelled_routes = find_best_routes_cancellable(&snapshot, &request, 5, &cancel);
        assert!(cancelled_routes.is_empty());
    }
}
