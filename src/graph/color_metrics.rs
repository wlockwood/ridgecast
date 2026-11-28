//! Exact graph inputs for Connectivity Health node colors. Run on a worker.

use super::models::NodeId;
use super::routing::{MeshNetwork, RouteReliability};
use std::collections::HashMap;

/// Per-node link counts for visible, enabled nodes; `min`/`max` span only those nodes.
/// With no eligible nodes `min` stays `usize::MAX` and `max` stays 0.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DegreeMetrics {
    pub(crate) counts: HashMap<NodeId, usize>,
    pub(crate) min: usize,
    pub(crate) max: usize,
}

impl DegreeMetrics {
    /// Maps a node's degree onto 0..=1 across the eligible range. The range is widened by one
    /// when empty or flat so the divisor is never zero; unknown nodes count as degree 0.
    pub(crate) fn normalized(&self, node: NodeId) -> f64 {
        let (min, max) = if self.min == usize::MAX {
            (0, 1)
        } else if self.max <= self.min {
            (self.min, self.min + 1)
        } else {
            (self.min, self.max)
        };
        let degree = self.counts.get(&node).copied().unwrap_or(0);
        (degree as f64 - min as f64) / (max as f64 - min as f64)
    }
}

/// Multi-hop reliability (probability, 0..=1) from the chosen source to each other eligible node.
#[derive(Debug)]
pub(crate) struct ReliabilityMetrics {
    pub(crate) source: NodeId,
    pub(crate) values: HashMap<NodeId, RouteReliability>,
    pub(crate) min: f64,
    pub(crate) max: f64,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LinkCounts {
    pub(crate) incoming: usize,
    pub(crate) outgoing: usize,
    pub(crate) self_links: usize,
}

#[derive(Debug)]
pub(crate) struct GraphColorMetrics {
    pub(crate) degrees: DegreeMetrics,
    pub(crate) link_counts: HashMap<NodeId, LinkCounts>,
    pub(crate) reliability: Option<ReliabilityMetrics>,
}

/// Counts links at or above `threshold` (SNR dB) per node and, when `source` is given, computes
/// reliability from it to every eligible node. Returns `None` if `canceled` fires at any point.
/// The reliability pass is expensive (one graph search per node), so run it on a worker.
pub(crate) fn compute(
    mesh: &MeshNetwork,
    threshold: f64,
    source: Option<NodeId>,
    canceled: &dyn Fn() -> bool,
) -> Option<GraphColorMetrics> {
    let mut link_counts: HashMap<NodeId, LinkCounts> = HashMap::new();
    for link in mesh.links() {
        #[cfg(test)]
        tests::record_link_visit();
        if canceled() {
            return None;
        }
        if link.snr_db >= threshold {
            // Count a self-link once and retain distinct directed records.
            if link.target_id == link.source_id {
                link_counts.entry(link.source_id).or_default().self_links += 1;
            } else {
                link_counts.entry(link.source_id).or_default().outgoing += 1;
                link_counts.entry(link.target_id).or_default().incoming += 1;
            }
        }
    }
    let mut eligible_counts = HashMap::new();
    let mut min = usize::MAX;
    let mut max = 0;
    for node in mesh.nodes() {
        if canceled() {
            return None;
        }
        if node.hidden || !node.enabled {
            continue;
        }
        let counts = link_counts.get(&node.id).copied().unwrap_or_default();
        let degree = counts.incoming + counts.outgoing + counts.self_links;
        eligible_counts.insert(node.id, degree);
        min = min.min(degree);
        max = max.max(degree);
    }
    let degrees = DegreeMetrics {
        counts: eligible_counts,
        min,
        max,
    };
    let reliability = if let Some(source) = source {
        let mut values = HashMap::new();
        let mut min = f64::MAX;
        let mut max = f64::MIN;
        for node in mesh.nodes() {
            if canceled() {
                return None;
            }
            if node.hidden || !node.enabled || node.id == source {
                continue;
            }
            #[cfg(test)]
            tests::record_reliability_call();
            let details = mesh.route_reliability_cancellable(source, node.id, canceled)?;
            min = min.min(details.probability);
            max = max.max(details.probability);
            values.insert(node.id, details);
        }
        // Keep a nonzero span so a flat (or empty) range still normalizes without dividing by 0.
        if max <= min {
            max = min + 0.01;
        }
        Some(ReliabilityMetrics {
            source,
            values,
            min,
            max,
        })
    } else {
        None
    };
    (!canceled()).then_some(GraphColorMetrics {
        degrees,
        link_counts,
        reliability,
    })
}

#[cfg(test)]
#[path = "color_metrics/tests.rs"]
mod tests;
