use super::{
    DirEdge, HexelDeliveryOptions, HexelDeliverySummary, IngressObservation, PointDeliveryOutcome,
    RelayReachabilityResult, exact_s_t_reachability, hop_probability, monte_carlo_reachability,
};
use crate::analysis::jobs::{AnalysisError, CancellationToken};
use crate::analysis::snapshot::{LinkPolicy, NetworkSnapshot};
use crate::graph::models::NodeId;
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;

pub(crate) const ROUTE_LIMIT: usize = 50;
// Bounds the alternate-path search on dense meshes. The shortest-path tree
// still gives an exact best route for each filter, regardless of this budget.
const SEARCH_BUDGET: usize = 100_000;

#[derive(Clone, Copy)]
pub(crate) struct RouteExit {
    /// None denotes a direct transmission from the origin.
    pub node_id: Option<NodeId>,
    /// Point success or mean final-hop success across the target circle.
    pub probability: f64,
    pub representative_probability: f32,
    pub margin_db: f32,
    pub coords: (f64, f64),
}

pub(crate) fn point_route_exits(
    point: &PointDeliveryOutcome,
    target: (f64, f64),
    origin_node: Option<NodeId>,
) -> Vec<RouteExit> {
    let mut exits: Vec<_> = point
        .repeater_rows
        .iter()
        .filter_map(|row| {
            Some(RouteExit {
                node_id: Some(row.node_id).filter(|id| Some(*id) != origin_node),
                probability: f64::from(row.link_prob),
                representative_probability: row.link_prob,
                margin_db: row.tx_margin_db?,
                coords: target,
            })
        })
        .collect();
    if !point.direct_deduplicated_as_origin_repeater
        && let (Some(probability), Some(margin_db)) = (point.direct_prob, point.direct_margin_db)
    {
        exits.push(RouteExit {
            node_id: None,
            probability,
            representative_probability: probability as f32,
            margin_db: margin_db as f32,
            coords: target,
        });
    }
    exits
}

pub(crate) fn circle_route_exits(
    summary: &HexelDeliverySummary,
    options: &HexelDeliveryOptions,
    origin_node: Option<NodeId>,
    cancel: &CancellationToken,
) -> Result<Vec<RouteExit>, AnalysisError> {
    let mut exits = HashMap::<NodeId, RouteExit>::new();
    for cell in summary.overlay_cells.iter() {
        if cancel.is_canceled() {
            return Err(AnalysisError::Canceled);
        }
        if cell.unavailable_offline || cell.polygon.is_empty() {
            continue;
        }
        let Some(coverage) = &cell.best_unit else {
            continue;
        };
        let coords = cell.center();
        for margin in &coverage.margins {
            let Some(node) = coverage.nodes.get(margin.node_index as usize) else {
                continue;
            };
            let probability = hop_probability(
                options.prob_model,
                margin.fade_margin_db,
                options.minimum_margin_db,
            );
            if probability <= 0.0 || probability < options.minimum_success_prob {
                continue;
            }
            let row = exits.entry(node.id).or_insert(RouteExit {
                node_id: Some(node.id).filter(|id| Some(*id) != origin_node),
                probability: 0.0,
                representative_probability: probability,
                margin_db: margin.fade_margin_db,
                coords,
            });
            row.probability += f64::from(probability);
            if margin.fade_margin_db > row.margin_db {
                row.representative_probability = probability;
                row.margin_db = margin.fade_margin_db;
                row.coords = coords;
            }
        }
    }
    let count = summary.total_evaluated_hexes.max(1) as f64;
    let mut exits: Vec<_> = exits.into_values().collect();
    exits.sort_by_key(|exit| exit.node_id);
    for exit in &mut exits {
        exit.probability /= count;
    }
    Ok(exits)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RouteFilter {
    pub entry: Option<NodeId>,
    pub exit: Option<NodeId>,
}

#[derive(Clone, Copy)]
pub(crate) struct PacketRouteHop {
    pub margin_db: f32,
    pub probability: f64,
}

pub(crate) struct PacketRoute {
    pub repeaters: Vec<NodeId>,
    pub label: String,
    pub probability: f64,
    pub hops: Vec<PacketRouteHop>,
    pub target: (f64, f64),
}

impl PacketRoute {
    pub fn matches(&self, filter: RouteFilter) -> bool {
        filter
            .entry
            .is_none_or(|id| self.repeaters.first() == Some(&id))
            && filter
                .exit
                .is_none_or(|id| self.repeaters.last() == Some(&id))
    }
}

#[derive(Default)]
pub(crate) struct PacketRouteList {
    pub paths: Vec<Arc<PacketRoute>>,
    pub direct: Option<Arc<PacketRoute>>,
    pub limited: bool,
}

pub(crate) struct RouteEndpoint {
    pub node_id: NodeId,
    pub name: String,
    pub hop_probability: f64,
    pub delivery_probability: f64,
}

#[derive(Clone, Copy)]
struct Edge {
    from: usize,
    to: usize,
    hop: PacketRouteHop,
    cost: f64,
    target: Option<(f64, f64)>,
}

pub(crate) struct PacketRouteGraph {
    nodes: Vec<(NodeId, String)>,
    edges: Vec<Edge>,
    outgoing: Vec<Vec<usize>>,
    incoming: Vec<Vec<usize>>,
}

#[derive(Clone, Copy, PartialEq)]
struct Distance {
    cost: f64,
    hops: usize,
}

impl Distance {
    const ZERO: Self = Self { cost: 0.0, hops: 0 };
    const UNREACHED: Self = Self {
        cost: f64::INFINITY,
        hops: usize::MAX,
    };

    fn then(self, tail: Self) -> Self {
        Self {
            cost: self.cost + tail.cost,
            hops: self.hops.saturating_add(tail.hops),
        }
    }

    fn with_edge(self, cost: f64) -> Self {
        self.then(Self { cost, hops: 1 })
    }

    fn probability(self) -> f64 {
        (-self.cost).exp()
    }
}

impl Eq for Distance {}
impl Ord for Distance {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cost
            .total_cmp(&other.cost)
            .then_with(|| self.hops.cmp(&other.hops))
    }
}
impl PartialOrd for Distance {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct RouteTree {
    distance: Vec<Distance>,
    next_edge: Vec<Option<usize>>,
}

struct Prefix {
    node: usize,
    previous: Option<(usize, usize)>,
    distance: Distance,
}

impl PacketRouteGraph {
    pub fn new(
        snapshot: &NetworkSnapshot,
        policy: &LinkPolicy,
        reachability: &RelayReachabilityResult,
        target_node: Option<NodeId>,
        ingress: &[IngressObservation],
        exits: &[RouteExit],
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        let n = snapshot.nodes.len();
        let mut relays = vec![false; n];
        for row in &reachability.node_rows {
            relays[usize::from(row.node_ix)] =
                row.can_relay && !row.is_origin_node && Some(row.node_id) != target_node;
        }
        let mut graph = Self {
            nodes: snapshot
                .nodes
                .iter()
                .map(|node| (node.project_id, node.display_name.clone()))
                .collect(),
            edges: Vec::new(),
            outgoing: vec![Vec::new(); n + 2],
            incoming: vec![Vec::new(); n + 2],
        };
        for edge in snapshot.edges.iter() {
            if cancel.is_canceled() {
                return Err(AnalysisError::Canceled);
            }
            let from = usize::from(edge.from);
            let to = usize::from(edge.to);
            if from != to && relays[from] && relays[to] && policy.accepts(edge) {
                graph.add_edge(
                    from,
                    to,
                    f64::from(edge.success_probability),
                    edge.rx_margin_db,
                    None,
                );
            }
        }
        for obs in ingress {
            let to = usize::from(obs.node_ix);
            if relays[to]
                && obs.policy_accepted
                && obs.ingress_prob > 0.0
                && let Some(margin) = obs.margin_db
            {
                graph.add_edge(
                    graph.source(),
                    to,
                    f64::from(obs.ingress_prob),
                    margin,
                    None,
                );
            }
        }
        // Snapshot nodes are not guaranteed to be ordered by project id, so index them explicitly.
        let index_by_id: HashMap<NodeId, usize> = graph
            .nodes
            .iter()
            .enumerate()
            .map(|(ix, (id, _))| (*id, ix))
            .collect();
        for exit in exits {
            let from = match exit.node_id {
                None => graph.source(),
                Some(id) if exit.representative_probability > 0.0 => {
                    let Some(&ix) = index_by_id.get(&id) else {
                        continue;
                    };
                    if !relays[ix] {
                        continue;
                    }
                    ix
                }
                Some(_) => continue,
            };
            graph.add_edge(
                from,
                graph.target(),
                exit.probability,
                exit.margin_db,
                Some(exit.coords),
            );
        }
        Ok(graph)
    }

    fn source(&self) -> usize {
        self.nodes.len()
    }
    fn target(&self) -> usize {
        self.nodes.len() + 1
    }

    /// Solve the union of all relay paths to a single target. This uses the
    /// graph itself, so it accounts for shared hops even if the route list is truncated.
    pub(crate) fn point_repeater_probability(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(f64, bool), AnalysisError> {
        let source = self.source();
        let target = self.target();
        let relay_edges: Vec<_> = self
            .edges
            .iter()
            .filter(|edge| edge.from != source || edge.to != target)
            .map(|edge| DirEdge {
                from: edge.from,
                to: edge.to,
                prob: edge.hop.probability,
            })
            .collect();
        let vertices = self.outgoing.len();
        let (solved, exact) =
            exact_s_t_reachability(vertices, source, target, &relay_edges, cancel)?;
        if exact {
            return Ok((solved, true));
        }
        // Out of exact budget: `solved` is only a lower bound. Report the best estimate instead.
        let estimate = monte_carlo_reachability(vertices, source, &relay_edges, cancel)?[target];
        Ok((estimate.max(solved), false))
    }

    fn add_edge(
        &mut self,
        from: usize,
        to: usize,
        probability: f64,
        margin_db: f32,
        target: Option<(f64, f64)>,
    ) {
        if !(0.0 < probability && probability <= 1.0) || !margin_db.is_finite() {
            return;
        }
        let index = self.edges.len();
        self.edges.push(Edge {
            from,
            to,
            hop: PacketRouteHop {
                margin_db,
                probability,
            },
            cost: 0.0 - probability.ln(),
            target,
        });
        self.outgoing[from].push(index);
        self.incoming[to].push(index);
    }

    fn accepts(&self, edge: Edge, filter: RouteFilter) -> bool {
        if edge.from == self.source() && edge.to == self.target() {
            return false;
        }
        (edge.from != self.source()
            || filter
                .entry
                .is_none_or(|id| self.nodes.get(edge.to).is_some_and(|node| node.0 == id)))
            && (edge.to != self.target()
                || filter
                    .exit
                    .is_none_or(|id| self.nodes.get(edge.from).is_some_and(|node| node.0 == id)))
    }

    fn shortest_paths(
        &self,
        reverse: bool,
        filter: RouteFilter,
        cancel: &CancellationToken,
    ) -> Result<RouteTree, AnalysisError> {
        let (start, adj) = if reverse {
            (self.target(), &self.incoming)
        } else {
            (self.source(), &self.outgoing)
        };
        let mut tree = RouteTree {
            distance: vec![Distance::UNREACHED; adj.len()],
            next_edge: vec![None; adj.len()],
        };
        let mut heap = BinaryHeap::from([Reverse((Distance::ZERO, start))]);
        tree.distance[start] = Distance::ZERO;
        while let Some(Reverse((distance, node))) = heap.pop() {
            if cancel.is_canceled() {
                return Err(AnalysisError::Canceled);
            }
            if distance > tree.distance[node] {
                continue;
            }
            for &ix in &adj[node] {
                let edge = self.edges[ix];
                if !self.accepts(edge, filter) {
                    continue;
                }
                let next = if reverse { edge.from } else { edge.to };
                let candidate = distance.with_edge(edge.cost);
                if candidate < tree.distance[next] {
                    tree.distance[next] = candidate;
                    tree.next_edge[next] = Some(ix);
                    heap.push(Reverse((candidate, next)));
                }
            }
        }
        Ok(tree)
    }

    pub fn rank_endpoints(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(Vec<RouteEndpoint>, Vec<RouteEndpoint>), AnalysisError> {
        let from_source = self.shortest_paths(false, RouteFilter::default(), cancel)?;
        let to_target = self.shortest_paths(true, RouteFilter::default(), cancel)?;
        let rank = |edges: &[usize], entry: bool| {
            let mut rows: Vec<_> = edges
                .iter()
                .filter_map(|&ix| {
                    let edge = self.edges[ix];
                    let repeater = if entry { edge.to } else { edge.from };
                    let (node_id, name) = self.nodes.get(repeater)?;
                    let other_end = if entry {
                        to_target.distance[repeater]
                    } else {
                        from_source.distance[repeater]
                    };
                    Some(RouteEndpoint {
                        node_id: *node_id,
                        name: name.clone(),
                        hop_probability: edge.hop.probability,
                        delivery_probability: other_end.with_edge(edge.cost).probability(),
                    })
                })
                .collect();
            rows.sort_by(|a, b| {
                b.delivery_probability
                    .total_cmp(&a.delivery_probability)
                    .then_with(|| a.name.cmp(&b.name))
                    .then_with(|| a.node_id.cmp(&b.node_id))
            });
            rows
        };
        Ok((
            rank(&self.outgoing[self.source()], true),
            rank(&self.incoming[self.target()], false),
        ))
    }

    pub fn routes(
        &self,
        filter: RouteFilter,
        cancel: &CancellationToken,
    ) -> Result<PacketRouteList, AnalysisError> {
        let direct = if filter == RouteFilter::default() {
            self.outgoing[self.source()]
                .iter()
                .copied()
                .find(|&ix| self.edges[ix].to == self.target())
                .and_then(|ix| {
                    self.materialize(&[ix], Distance::ZERO.with_edge(self.edges[ix].cost))
                })
        } else {
            None
        };
        let mut found = PacketRouteList {
            direct,
            ..PacketRouteList::default()
        };
        let tree = self.shortest_paths(true, filter, cancel)?;
        if tree.next_edge[self.source()].is_none() {
            return Ok(found);
        }
        // Explore prefixes in best possible completion order. The reverse tree
        // is an optimistic bound when its suffix revisits a prefix node.
        let mut prefixes = vec![Prefix {
            node: self.source(),
            previous: None,
            distance: Distance::ZERO,
        }];
        let mut queue = BinaryHeap::from([Reverse((tree.distance[self.source()], 0))]);
        let mut inspections = 0;
        'search: while let Some(Reverse((_, index))) = queue.pop() {
            if cancel.is_canceled() {
                return Err(AnalysisError::Canceled);
            }
            let node = prefixes[index].node;
            if node == self.target() {
                if found.paths.len() == ROUTE_LIMIT {
                    found.limited = true;
                    break;
                }
                let mut path = Vec::new();
                let mut current = index;
                while let Some((previous, edge)) = prefixes[current].previous {
                    path.push(edge);
                    current = previous;
                }
                path.reverse();
                if let Some(route) = self.materialize(&path, prefixes[index].distance) {
                    found.paths.push(route);
                }
                continue;
            }
            for &ix in &self.outgoing[node] {
                inspections += 1;
                if inspections > SEARCH_BUDGET {
                    found.limited = true;
                    break 'search;
                }
                let edge = self.edges[ix];
                if !self.accepts(edge, filter) || !tree.distance[edge.to].cost.is_finite() {
                    continue;
                }
                let mut current = Some(index);
                while let Some(i) = current {
                    inspections += 1;
                    if inspections > SEARCH_BUDGET {
                        found.limited = true;
                        break 'search;
                    }
                    if prefixes[i].node == edge.to {
                        break;
                    }
                    current = prefixes[i].previous.map(|(previous, _)| previous);
                }
                if current.is_some() {
                    continue;
                }
                let distance = prefixes[index].distance.with_edge(edge.cost);
                queue.push(Reverse((
                    distance.then(tree.distance[edge.to]),
                    prefixes.len(),
                )));
                prefixes.push(Prefix {
                    node: edge.to,
                    previous: Some((index, ix)),
                    distance,
                });
            }
        }
        if found.paths.is_empty() {
            let mut path = Vec::new();
            let mut node = self.source();
            while let Some(ix) = tree.next_edge[node] {
                path.push(ix);
                node = self.edges[ix].to;
            }
            if let Some(route) = self.materialize(&path, tree.distance[self.source()]) {
                found.paths.push(route);
            }
        }
        found.paths.sort_by(|a, b| {
            b.probability
                .total_cmp(&a.probability)
                .then_with(|| a.hops.len().cmp(&b.hops.len()))
        });
        Ok(found)
    }

    /// Builds a route from edge indices. Returns `None` for a path that never reaches the target,
    /// which a well-formed graph does not produce but must not panic over.
    fn materialize(&self, path: &[usize], distance: Distance) -> Option<Arc<PacketRoute>> {
        let repeaters: Vec<_> = path
            .iter()
            .filter_map(|&ix| self.nodes.get(self.edges[ix].to))
            .collect();
        let label = if repeaters.is_empty() {
            "Direct delivery".to_string()
        } else {
            repeaters
                .iter()
                .map(|(_, name)| name.as_str())
                .collect::<Vec<_>>()
                .join(" → ")
        };
        let target = path.iter().find_map(|&ix| self.edges[ix].target)?;
        Some(Arc::new(PacketRoute {
            repeaters: repeaters.iter().map(|(id, _)| *id).collect(),
            label,
            probability: distance.probability(),
            hops: path.iter().map(|&ix| self.edges[ix].hop).collect(),
            target,
        }))
    }
}
