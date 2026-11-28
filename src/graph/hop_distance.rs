//! Directed hop distances for map coloring, computed from an immutable capture.

use super::models::{DirectedLink, NodeId, NodeProfile};
use petgraph::graph::DiGraph;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

pub(crate) struct HopDistanceSnapshot {
    pub(super) graph: Arc<DiGraph<Arc<NodeProfile>, DirectedLink>>,
}

/// Hop counts reachable from the source; unreachable nodes are absent. `max_hops` is at least 1
/// so callers can normalize by it even when only the source is reachable.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HopDistances {
    pub(crate) hops: HashMap<NodeId, usize>,
    pub(crate) predecessors: HashMap<NodeId, NodeId>,
    pub(crate) max_hops: usize,
}

impl HopDistanceSnapshot {
    /// Breadth-first search following directed links with `snr_db >= threshold`. Returns `None`
    /// if `canceled` fires; checked per link and per edge expansion, so safe on a worker.
    pub(crate) fn compute(
        &self,
        source: NodeId,
        threshold: f64,
        canceled: impl Fn() -> bool,
    ) -> Option<HopDistances> {
        let mut outgoing: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
        for link in self.graph.edge_weights() {
            #[cfg(test)]
            tests::record_link_visit();
            if canceled() {
                return None;
            }
            // Keep the exact directed predicate: NaN never qualifies, and
            // hidden/disabled endpoints remain part of the original traversal.
            if link.snr_db >= threshold {
                outgoing
                    .entry(link.source_id)
                    .or_default()
                    .push(link.target_id);
            }
        }
        let mut hops = HashMap::from([(source, 0usize)]);
        let mut predecessors = HashMap::new();
        let mut frontier = VecDeque::from([source]);
        let mut max_hops = 1;
        while let Some(current) = frontier.pop_front() {
            if canceled() {
                return None;
            }
            let next_hop = hops[&current] + 1;
            for &target in outgoing.get(&current).into_iter().flatten() {
                #[cfg(test)]
                tests::record_outgoing_visit();
                if canceled() {
                    return None;
                }
                if let std::collections::hash_map::Entry::Vacant(entry) = hops.entry(target) {
                    entry.insert(next_hop);
                    predecessors.insert(target, current);
                    max_hops = max_hops.max(next_hop);
                    frontier.push_back(target);
                }
            }
        }
        (!canceled()).then_some(HopDistances {
            hops,
            predecessors,
            max_hops,
        })
    }
}

#[cfg(test)]
#[path = "hop_distance/tests.rs"]
mod tests;
