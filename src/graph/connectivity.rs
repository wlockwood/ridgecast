//! Cycle-safe graph opportunity measures. All computation belongs on a worker.

use super::{
    models::{NodeId, NodeType},
    routing::MeshNetwork,
};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug)]
pub(crate) struct LinkPotential {
    /// Side counts include one unit at each endpoint for the tested connection.
    pub side_a: f64,
    pub side_b: f64,
    pub score: f64,
}

#[derive(Debug, Default)]
pub(crate) struct ConnectivityScores {
    /// Raw harmonic centrality: sum(1 / shortest hops), excluding the source.
    pub nodes: HashMap<NodeId, f64>,
    pub node_hop_bands: HashMap<NodeId, [HarmonicHopBand; HARMONIC_HOP_BANDS]>,
    pub links: HashMap<(NodeId, NodeId), LinkPotential>,
    node_min: f64,
    node_max: f64,
}

// Group longer paths to bound both cache size and tooltip height.
pub(crate) const HARMONIC_HOP_BANDS: usize = 6;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HarmonicHopBand {
    pub count: usize,
    pub contribution: f64,
}

impl ConnectivityScores {
    pub fn normalized_node(&self, id: NodeId) -> Option<f64> {
        self.nodes
            .get(&id)
            .map(|score| (score - self.node_min) / (self.node_max - self.node_min).max(1e-9))
    }
    pub fn link(&self, a: NodeId, b: NodeId) -> Option<&LinkPotential> {
        self.links.get(&(a.min(b), a.max(b)))
    }
}

pub(crate) struct ConnectivityInput {
    ids: Vec<NodeId>,
    pairs: Vec<(usize, usize)>,
    adjacent: Vec<Vec<(usize, usize)>>,
}

impl ConnectivityInput {
    pub(crate) fn from_mesh(
        mesh: &MeshNetwork,
        threshold: f64,
        canceled: &dyn Fn() -> bool,
    ) -> Option<Self> {
        if !threshold.is_finite() || canceled() {
            return None;
        }
        let mut ids = Vec::new();
        for node in mesh.nodes() {
            if canceled() {
                return None;
            }
            if node.enabled && !node.hidden && node.node_type != NodeType::Marker {
                ids.push(node.id);
            }
        }
        ids.sort_unstable();
        let indices: HashMap<_, _> = ids.iter().enumerate().map(|(ix, id)| (*id, ix)).collect();
        let mut directions = BTreeMap::new();
        for link in mesh.links() {
            if canceled() {
                return None;
            }
            if !link.snr_db.is_finite()
                || link.snr_db < threshold
                || link.source_id == link.target_id
            {
                continue;
            }
            let (Some(&a), Some(&b)) = (indices.get(&link.source_id), indices.get(&link.target_id))
            else {
                continue;
            };
            let mask = if a < b { 1u8 } else { 2u8 };
            *directions.entry((a.min(b), a.max(b))).or_insert(0u8) |= mask;
        }
        let mut pairs = Vec::new();
        let mut adjacent = vec![Vec::new(); ids.len()];
        for ((a, b), mask) in directions {
            if canceled() {
                return None;
            }
            if mask != 3 {
                continue;
            }
            let edge = pairs.len();
            pairs.push((a, b));
            adjacent[a].push((b, edge));
            adjacent[b].push((a, edge));
        }
        Some(Self {
            ids,
            pairs,
            adjacent,
        })
    }

    fn bfs(
        &self,
        root: usize,
        excluded: Option<usize>,
        canceled: &dyn Fn() -> bool,
    ) -> Option<Vec<usize>> {
        let mut hops = vec![usize::MAX; self.ids.len()];
        hops[root] = 0;
        let mut queue = VecDeque::from([root]);
        while let Some(node) = queue.pop_front() {
            if canceled() {
                return None;
            }
            for &(next, edge) in &self.adjacent[node] {
                if canceled() {
                    return None;
                }
                if Some(edge) != excluded && hops[next] == usize::MAX {
                    hops[next] = hops[node] + 1;
                    queue.push_back(next);
                }
            }
        }
        Some(hops)
    }
}

/// Owned compact topology, with no graph/profile Arc retained. Extract this on
/// the worker, release the source capture, then run the expensive BFS phase.
impl ConnectivityInput {
    /// Complexity O((N + include_links*M)*(N+M)), memory O(N+M).
    pub(crate) fn compute(
        self,
        retention: f64,
        include_links: bool,
        canceled: &(dyn Fn() -> bool + Sync),
    ) -> Option<ConnectivityScores> {
        if !retention.is_finite() || !(0.0..=1.0).contains(&retention) || canceled() {
            return None;
        }
        let graph = self;
        let stopped = AtomicBool::new(false);
        let check_canceled = || {
            if stopped.load(Ordering::Relaxed) || canceled() {
                stopped.store(true, Ordering::Relaxed);
                true
            } else {
                false
            }
        };

        let per_node: Option<Vec<(NodeId, f64, [HarmonicHopBand; HARMONIC_HOP_BANDS])>> = (0
            ..graph.ids.len())
            .into_par_iter()
            .map(|root| {
                if check_canceled() {
                    return None;
                }
                let id = graph.ids[root];
                let hops = graph.bfs(root, None, &check_canceled)?;
                let mut harmonic = 0.0;
                let mut bands = [HarmonicHopBand::default(); HARMONIC_HOP_BANDS];
                for distance in hops {
                    if check_canceled() {
                        return None;
                    }
                    if distance != 0 && distance != usize::MAX {
                        let contribution = 1.0 / distance as f64;
                        harmonic += contribution;
                        let band = &mut bands[distance.min(HARMONIC_HOP_BANDS) - 1];
                        band.count += 1;
                        band.contribution += contribution;
                    }
                }
                Some((id, harmonic, bands))
            })
            .collect();
        let per_node = per_node?;

        let mut result = ConnectivityScores {
            nodes: HashMap::with_capacity(per_node.len()),
            node_hop_bands: HashMap::with_capacity(per_node.len()),
            links: HashMap::new(),
            node_min: f64::INFINITY,
            node_max: 0.0,
        };
        for (id, harmonic, bands) in per_node {
            result.nodes.insert(id, harmonic);
            result.node_hop_bands.insert(id, bands);
            result.node_min = result.node_min.min(harmonic);
            result.node_max = result.node_max.max(harmonic);
        }

        if include_links {
            // Precompute retention^depth once: powf(0) = 1.0 even for retention = 0.0.
            let max_depth = graph.ids.len();
            let retention_table: Vec<f64> = (0..=max_depth)
                .map(|depth| retention.powf(depth as f64))
                .collect();
            let per_link: Option<Vec<((NodeId, NodeId), LinkPotential)>> = graph
                .pairs
                .par_iter()
                .enumerate()
                .map(|(excluded, &(a, b))| {
                    if check_canceled() {
                        return None;
                    }
                    let from_a = graph.bfs(a, Some(excluded), &check_canceled)?;
                    let from_b = graph.bfs(b, Some(excluded), &check_canceled)?;
                    let (mut side_a, mut side_b) = (1.0, 1.0);
                    for (edge, &(u, v)) in graph.pairs.iter().enumerate() {
                        if check_canceled() {
                            return None;
                        }
                        if edge == excluded {
                            continue;
                        }
                        let da = from_a[u].min(from_a[v]);
                        let db = from_b[u].min(from_b[v]);
                        let depth = da.min(db);
                        if depth == usize::MAX {
                            continue;
                        }
                        let credit = retention_table
                            .get(depth)
                            .copied()
                            .unwrap_or_else(|| retention.powf(depth as f64));
                        match da.cmp(&db) {
                            std::cmp::Ordering::Less => side_a += credit,
                            std::cmp::Ordering::Greater => side_b += credit,
                            std::cmp::Ordering::Equal => {
                                side_a += credit * 0.5;
                                side_b += credit * 0.5;
                            }
                        }
                    }
                    // Balanced support: a very large region on only one side cannot
                    // overwhelm the leaf on the other. Both totals are at least one.
                    let score = 2.0 * side_a * side_b / (side_a + side_b);
                    Some((
                        (graph.ids[a], graph.ids[b]),
                        LinkPotential {
                            side_a,
                            side_b,
                            score,
                        },
                    ))
                })
                .collect();
            let per_link = per_link?;
            result.links.reserve(per_link.len());
            for (pair, potential) in per_link {
                result.links.insert(pair, potential);
            }
        }
        (!check_canceled()).then_some(result)
    }
}

#[cfg(test)]
pub(crate) fn compute(
    mesh: &MeshNetwork,
    threshold: f64,
    retention: f64,
    include_links: bool,
    canceled: &(dyn Fn() -> bool + Sync),
) -> Option<ConnectivityScores> {
    ConnectivityInput::from_mesh(mesh, threshold, canceled)?.compute(
        retention,
        include_links,
        canceled,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{
        models::{DirectedLink, NodeProfile},
        routing::MeshNetwork,
    };

    fn mesh(count: u32, pairs: &[(u32, u32)]) -> MeshNetwork {
        let mut mesh = MeshNetwork::new();
        for id in 1..=count {
            mesh.add_node(NodeProfile {
                id,
                ..Default::default()
            });
        }
        for &(a, b) in pairs {
            for (source_id, target_id) in [(a, b), (b, a)] {
                mesh.add_link(DirectedLink {
                    source_id,
                    target_id,
                    snr_db: 20.0,
                    path_loss_db: 100.0,
                    rsl_dbm: -80.0,
                    receiver_noise: None,
                    provenance: Default::default(),
                });
            }
        }
        mesh
    }

    #[test]
    fn compact_worker_input_releases_the_shared_graph_before_breadth_first_search() {
        let mut graph = mesh(3, &[(1, 2), (2, 3)]);
        let original = graph.node_list_storage_probe();
        let source = graph.graph_color_source();
        assert_eq!(graph.node_list_storage_probe().0, original.0 + 1);
        let input = source.connectivity_input(0.0, &|| false).unwrap();
        assert_eq!(
            graph.node_list_storage_probe(),
            original,
            "only owned IDs/adjacency may remain before BFS"
        );
        let mut node = graph.get_node(2).unwrap().clone();
        node.hidden = true;
        graph.add_node(node);
        assert_eq!(
            graph.node_list_storage_probe().1,
            original.1,
            "editing must not clone the graph while BFS input exists"
        );
        assert_eq!(
            input.compute(0.5, true, &|| false).unwrap().nodes[&2],
            2.0,
            "worker input remains isolated from later edits"
        );
    }

    #[test]
    fn isolated_pair_and_two_hundred_link_sides_have_distinct_opportunity() {
        let pair = compute(&mesh(2, &[(1, 2)]), 0.0, 0.5, true, &|| false).unwrap();
        assert_eq!(pair.link(1, 2).unwrap().score, 1.0);
        assert_eq!(pair.nodes[&1], 1.0);
        let mut pairs = vec![(1, 2)];
        for id in 3..=101 {
            pairs.push((1, id));
        }
        for id in 102..=200 {
            pairs.push((2, id));
        }
        let scores = compute(&mesh(200, &pairs), 0.0, 0.5, true, &|| false).unwrap();
        let bridge = scores.link(1, 2).unwrap();
        assert_eq!(
            (bridge.side_a, bridge.side_b, bridge.score),
            (100.0, 100.0, 100.0)
        );
        assert!(
            scores.link(1, 3).unwrap().score < 2.0,
            "one rich side must not dominate a leaf"
        );
    }

    #[test]
    fn cycles_and_reciprocal_edges_never_multiply_the_counts() {
        let graph = mesh(4, &[(1, 2), (2, 3), (3, 4), (4, 1)]);
        let scores = compute(&graph, 0.0, 1.0, true, &|| false).unwrap();
        assert_eq!(scores.links.len(), 4);
        for edge in scores.links.values() {
            assert_eq!(
                edge.side_a + edge.side_b,
                5.0,
                "two endpoint baselines plus three unique other connections"
            );
        }
        assert_eq!(
            scores.link(1, 2).unwrap().score,
            scores.link(2, 1).unwrap().score
        );
        assert_eq!(scores.nodes[&1], 2.5);
        let bands = &scores.node_hop_bands[&1];
        assert_eq!(bands[0].count, 2);
        assert_eq!(bands[0].contribution, 2.0);
        assert_eq!(bands[1].count, 1);
        assert_eq!(bands[1].contribution, 0.5);
        assert_eq!(bands[2].count, 0);
    }

    #[test]
    fn long_chain_leaves_rank_below_central_nodes_and_unreachable_nodes_contribute_zero() {
        let graph = mesh(8, &[(1, 2), (2, 3), (3, 4), (4, 5), (5, 6), (6, 7)]);
        let scores = compute(&graph, 0.0, 0.5, true, &|| false).unwrap();
        assert!(scores.nodes[&4] > scores.nodes[&1]);
        assert_eq!(scores.nodes[&8], 0.0);
        assert!(scores.link(3, 4).unwrap().score > scores.link(1, 2).unwrap().score);
    }

    #[test]
    fn cancellation_and_invalid_analysis_parameters_never_publish_partial_scores() {
        let graph = mesh(3, &[(1, 2), (2, 3)]);
        assert!(compute(&graph, 0.0, 0.5, true, &|| true).is_none());
        assert!(compute(&graph, f64::NAN, 0.5, true, &|| false).is_none());
        assert!(compute(&graph, 0.0, f64::NAN, true, &|| false).is_none());
        let calls = std::sync::atomic::AtomicI32::new(0);
        assert!(
            compute(&graph, 0.0, 0.5, true, &|| {
                calls.fetch_add(1, Ordering::Relaxed) >= 15
            })
            .is_none()
        );
    }

    #[test]
    fn eligibility_requires_two_finite_directions_and_active_visible_radios() {
        let mut graph = mesh(6, &[(1, 2), (2, 3), (3, 4), (4, 5), (5, 6)]);
        let mut hidden = graph.get_node(3).unwrap().clone();
        hidden.hidden = true;
        graph.add_node(hidden);
        let mut disabled = graph.get_node(4).unwrap().clone();
        disabled.enabled = false;
        graph.add_node(disabled);
        let mut marker = graph.get_node(5).unwrap().clone();
        marker.node_type = crate::graph::models::NodeType::Marker;
        graph.add_node(marker);
        let baseline = compute(&graph, 0.0, 0.5, true, &|| false).unwrap();
        assert_eq!(baseline.links.len(), 1);
        assert_eq!(baseline.nodes.len(), 3);
        let mut link = graph
            .links()
            .find(|link| link.source_id == 1 && link.target_id == 2)
            .unwrap()
            .clone();
        let reverse = graph
            .links()
            .find(|link| link.source_id == 2 && link.target_id == 1)
            .unwrap()
            .clone();
        graph.add_link(link.clone());
        assert_eq!(
            compute(&graph, 0.0, 0.5, true, &|| false)
                .unwrap()
                .links
                .len(),
            1,
            "duplicates do not add connections"
        );
        for (margin, expected) in [(f64::INFINITY, 0), (f64::NAN, 0), (9.0, 0), (10.0, 1)] {
            graph.clear_links();
            graph.add_link(reverse.clone());
            link.snr_db = margin;
            graph.add_link(link.clone());
            assert_eq!(
                compute(&graph, 10.0, 0.5, true, &|| false)
                    .unwrap()
                    .links
                    .len(),
                expected
            );
        }
        assert!(
            compute(&mesh(2, &[(1, 1)]), 0.0, 0.5, true, &|| false)
                .unwrap()
                .links
                .is_empty()
        );
    }

    #[test]
    fn hop_retention_zero_is_local_one_is_full_reach_and_node_scores_are_independent() {
        let graph = mesh(6, &[(1, 2), (1, 3), (3, 4), (4, 5), (2, 6)]);
        let local = compute(&graph, 0.0, 0.0, true, &|| false).unwrap();
        let full = compute(&graph, 0.0, 1.0, true, &|| false).unwrap();
        assert_eq!(local.link(1, 2).unwrap().side_a, 2.0);
        assert_eq!(full.link(1, 2).unwrap().side_a, 4.0);
        assert_eq!(local.nodes, full.nodes);
        let nodes_only = compute(&graph, 0.0, 0.5, false, &|| false).unwrap();
        assert_eq!(nodes_only.nodes, local.nodes);
        assert!(nodes_only.links.is_empty());
    }

    #[test]
    fn five_hundred_sites_and_thousands_of_links_complete_with_exact_scores() {
        // Fifty 10-site cliques joined in a chain: 2,299 logical links.
        let mut pairs = Vec::new();
        for group in 0..50 {
            for a in 1..=10 {
                for b in (a + 1)..=10 {
                    pairs.push((group * 10 + a, group * 10 + b));
                }
            }
            if group > 0 {
                pairs.push(((group - 1) * 10 + 1, group * 10 + 1));
            }
        }
        let start = std::time::Instant::now();
        let scores = compute(&mesh(500, &pairs), 0.0, 0.5, true, &|| false).unwrap();
        assert_eq!(scores.nodes.len(), 500);
        assert_eq!(scores.links.len(), pairs.len());
        assert!(scores.nodes[&241] > scores.nodes[&1]);
        assert!(
            scores
                .links
                .values()
                .all(|link| link.score.is_finite() && link.score >= 1.0)
        );
        eprintln!(
            "500 sites / {} two-way links: {:?}",
            pairs.len(),
            start.elapsed()
        );
    }
}
