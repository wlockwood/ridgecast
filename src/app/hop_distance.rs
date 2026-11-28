//! One completed hop map and at most one background construction. Superseding
//! requests cancel the worker; only the latest key is retained while it exits.

use super::background_cache::LatestCache;
use super::network_document::NetworkDocumentState;
use super::{CoverageMergeMode, NodeIconView};
use crate::analysis::jobs::CancellationToken;
use crate::graph::hop_distance::HopDistances;
use crate::graph::models::NodeId;
use crate::graph::routing::MeshNetwork;
use eframe::egui;
use std::collections::HashSet;
use std::sync::{Arc, mpsc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HopKey {
    document_epoch: u64,
    document_revision: u64,
    topology_revision: u64,
    source: NodeId,
    threshold_bits: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GraphId {
    document_epoch: u64,
    document_revision: u64,
    topology_revision: u64,
    threshold_bits: u64,
}

impl HopKey {
    pub(super) fn new(
        mesh: &MeshNetwork,
        document: &NetworkDocumentState,
        source: NodeId,
        threshold: f64,
    ) -> Self {
        Self {
            document_epoch: document.epoch,
            // Undo and merges can replace the mesh within the same document,
            // reconstructing a graph with the same topology revision/counts.
            document_revision: document.revision,
            topology_revision: mesh.topology_revision(),
            source,
            threshold_bits: threshold.to_bits(),
        }
    }

    fn graph_id(self) -> GraphId {
        GraphId {
            document_epoch: self.document_epoch,
            document_revision: self.document_revision,
            topology_revision: self.topology_revision,
            threshold_bits: self.threshold_bits,
        }
    }
}

/// The single selected node to measure hops from, or `None` when the hop view is off, the merge
/// mode has no single source (best-unit, unique coverage), or the selection isn't exactly one.
pub(super) fn active_source(
    view: NodeIconView,
    mode: CoverageMergeMode,
    selected: &HashSet<NodeId>,
) -> Option<NodeId> {
    (view == NodeIconView::HopDistance
        && !matches!(
            mode,
            CoverageMergeMode::BestUnit | CoverageMergeMode::UniqueCoverage
        )
        && selected.len() == 1)
        .then(|| selected.iter().next().copied())
        .flatten()
}

/// What one paint frame needs: the requested source and the result if it is ready.
pub(super) struct HopFrame {
    source: Option<NodeId>,
    result: Option<Arc<HopDistances>>,
}

impl HopFrame {
    pub(super) fn pending(&self) -> bool {
        self.source.is_some() && self.result.is_none()
    }

    pub(super) fn source(&self) -> Option<NodeId> {
        self.source
    }

    pub(super) fn distances(&self) -> Option<&HopDistances> {
        self.result.as_deref()
    }

    /// Icon color: white for the source, a relative ramp by hop count, dark gray when
    /// unreachable or no source is active, lighter gray while the worker is still running.
    pub(super) fn color(&self, node: NodeId) -> egui::Color32 {
        if let Some(result) = &self.result {
            match result.hops.get(&node) {
                Some(&0) => egui::Color32::WHITE,
                Some(&hops) => super::ui::relative_color(hops as f64 / result.max_hops as f64),
                None => egui::Color32::from_gray(80),
            }
        } else if self.pending() {
            if self.source == Some(node) {
                egui::Color32::WHITE
            } else {
                egui::Color32::from_gray(140)
            }
        } else {
            egui::Color32::from_gray(80)
        }
    }
}

const MAX_RETAINED_SOURCES: usize = 16;
const MAX_RETAINED_NODE_ENTRIES: usize = 64_000;

#[derive(Default)]
pub(crate) struct HopDistanceCache {
    cache: LatestCache<HopKey, HopDistances>,
    retained_graph: Option<GraphId>,
    retained: Vec<(NodeId, Arc<HopDistances>)>,
}

impl HopDistanceCache {
    fn sync_retained_graph(&mut self, graph: GraphId) {
        if self.retained_graph == Some(graph) {
            return;
        }
        self.retained_graph = Some(graph);
        let old = std::mem::take(&mut self.retained);
        if !old.is_empty() {
            rayon::spawn(move || drop(old));
        }
    }

    fn retained_lookup(&mut self, key: HopKey) -> Option<Arc<HopDistances>> {
        self.sync_retained_graph(key.graph_id());
        let pos = self
            .retained
            .iter()
            .position(|(cached_source, _)| *cached_source == key.source)?;
        if pos + 1 != self.retained.len() {
            let entry = self.retained.remove(pos);
            self.retained.push(entry);
        }
        self.retained.last().map(|(_, map)| Arc::clone(map))
    }

    fn store_retained(&mut self, key: HopKey, distances: &Arc<HopDistances>) {
        self.sync_retained_graph(key.graph_id());
        if let Some(pos) = self
            .retained
            .iter()
            .position(|(cached_source, _)| *cached_source == key.source)
        {
            let (_, old) = self.retained.remove(pos);
            if !Arc::ptr_eq(&old, distances) {
                rayon::spawn(move || drop(old));
            }
        }
        self.retained.push((key.source, Arc::clone(distances)));
        let mut total_entries: usize = self.retained.iter().map(|(_, m)| m.hops.len()).sum();
        let mut evicted = Vec::new();
        while self.retained.len() > MAX_RETAINED_SOURCES
            || (total_entries > MAX_RETAINED_NODE_ENTRIES && self.retained.len() > 1)
        {
            let (_, old) = self.retained.remove(0);
            total_entries = total_entries.saturating_sub(old.hops.len());
            evicted.push(old);
        }
        if !evicted.is_empty() {
            rayon::spawn(move || drop(evicted));
        }
    }

    /// Called every paint frame on the UI thread; returns immediately and launches the BFS on
    /// rayon only when `key` changed and no worker is still draining.
    pub(super) fn frame(
        &mut self,
        key: Option<HopKey>,
        mesh: &MeshNetwork,
        ctx: &egui::Context,
    ) -> HopFrame {
        self.update_with(key, |key, cancel| {
            // Capture only on a miss and only after the previous worker exits.
            // Building adjacency, BFS, normalization and releasing the capture
            // all run off the painted UI thread.
            let snapshot = mesh.hop_distance_snapshot();
            let ctx = ctx.clone();
            let (tx, rx) = mpsc::channel();
            rayon::spawn(move || {
                let result =
                    snapshot.compute(key.source, f64::from_bits(key.threshold_bits), || {
                        cancel.is_canceled()
                    });
                drop(snapshot);
                let _ = tx.send(result);
                ctx.request_repaint();
            });
            rx
        })
    }

    fn update_with(
        &mut self,
        key: Option<HopKey>,
        launch: impl FnOnce(HopKey, CancellationToken) -> mpsc::Receiver<Option<HopDistances>>,
    ) -> HopFrame {
        let Some(k) = key else {
            let _ = self.cache.update_with(None, launch);
            return HopFrame {
                source: None,
                result: None,
            };
        };
        if let Some(hit) = self.retained_lookup(k) {
            let _ = self.cache.update_with(None, |_, _| mpsc::channel().1);
            return HopFrame {
                source: Some(k.source),
                result: Some(hit),
            };
        }
        let result = self.cache.update_with(Some(k), launch);
        if let Some(distances) = &result {
            self.store_retained(k, distances);
        }
        HopFrame {
            source: self.cache.requested().map(|key| key.source),
            result,
        }
    }
}

#[cfg(test)]
#[path = "hop_distance/tests.rs"]
mod tests;
