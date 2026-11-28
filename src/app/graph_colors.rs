//! One completed graph palette and at most one background construction. Superseding
//! requests cancel the worker; only the latest key is retained while it exits.

use super::background_cache::LatestCache;
use super::network_document::NetworkDocumentState;
use super::{CoverageMergeMode, NodeIconView};
use crate::analysis::jobs::CancellationToken;
use crate::graph::color_metrics::{GraphColorMetrics, LinkCounts};
use crate::graph::models::NodeId;
use crate::graph::routing::{MeshNetwork, RouteReliability};
use eframe::egui;
use std::collections::HashSet;
use std::sync::{Arc, mpsc};

/// Everything the palette depends on; a changed key invalidates the cached result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GraphColorKey {
    document_epoch: u64,
    document_revision: u64,
    topology_revision: u64,
    source: Option<NodeId>,
    // `f64::to_bits` so the key stays `Eq`; compared bitwise, so -0.0 and 0.0 differ.
    threshold_bits: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GraphId {
    document_epoch: u64,
    document_revision: u64,
    topology_revision: u64,
    threshold_bits: u64,
}

impl GraphColorKey {
    pub(super) fn new(
        mesh: &MeshNetwork,
        document: &NetworkDocumentState,
        source: Option<NodeId>,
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

/// Which coloring actually applies to node icons. Only `Connectivity` needs the background worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EffectivePalette {
    Owners,
    SiteFinder,
    HopDistance,
    Connectivity,
    HarmonicConnectivity,
}

impl EffectivePalette {
    /// Owner-based merge modes override the icon view: they always color by owning unit.
    pub(super) fn resolve(view: NodeIconView, mode: CoverageMergeMode) -> Self {
        if matches!(
            mode,
            CoverageMergeMode::BestUnit | CoverageMergeMode::UniqueCoverage
        ) {
            Self::Owners
        } else if view.is_site_finder() {
            Self::SiteFinder
        } else if view == NodeIconView::HopDistance {
            Self::HopDistance
        } else if view == NodeIconView::HarmonicConnectivity {
            Self::HarmonicConnectivity
        } else {
            Self::Connectivity
        }
    }
}

impl GraphColorKey {
    /// The cache key for this frame, or `None` when the palette needs no computed metrics.
    /// Connectivity colors relative to the selected node only when exactly one is selected.
    pub(super) fn for_frame(
        mesh: &MeshNetwork,
        document: &NetworkDocumentState,
        palette: EffectivePalette,
        selected: &HashSet<NodeId>,
        threshold: f64,
    ) -> Option<Self> {
        (palette == EffectivePalette::Connectivity).then(|| {
            let source = (selected.len() == 1)
                .then(|| selected.iter().next().copied())
                .flatten();
            Self::new(mesh, document, source, threshold)
        })
    }
}

/// What one paint frame needs: whether metrics are wanted and the result if it is ready.
pub(super) struct GraphColorFrame {
    active: bool,
    result: Option<Arc<GraphColorMetrics>>,
}

impl GraphColorFrame {
    pub(super) fn pending(&self) -> bool {
        self.active && self.result.is_none()
    }

    pub(super) fn reliability(&self, node: NodeId) -> Option<(NodeId, &RouteReliability)> {
        let reliability = self.result.as_ref()?.reliability.as_ref()?;
        Some((reliability.source, reliability.values.get(&node)?))
    }

    pub(super) fn link_count(&self, node: NodeId) -> Option<(usize, LinkCounts)> {
        let result = self.result.as_ref()?;
        let count = *result.degrees.counts.get(&node)?;
        Some((
            count,
            result.link_counts.get(&node).copied().unwrap_or_default(),
        ))
    }

    /// Neutral gray until the worker finishes. Per-node reliability wins over degree when present.
    pub(super) fn color(&self, node: NodeId) -> egui::Color32 {
        let Some(result) = &self.result else {
            return egui::Color32::from_gray(140);
        };
        let t = if let Some(reliability) = &result.reliability
            && let Some(details) = reliability.values.get(&node)
        {
            (details.probability - reliability.min) / (reliability.max - reliability.min)
        } else {
            result.degrees.normalized(node)
        };
        super::ui::score_color(t)
    }
}

const MAX_RETAINED_SOURCES: usize = 16;
const MAX_RETAINED_NODE_ENTRIES: usize = 64_000;
const WARM_BASE_MAX_NODES: usize = 10_000;

#[derive(Default)]
pub(crate) struct GraphColorCache {
    cache: LatestCache<GraphColorKey, GraphColorMetrics>,
    retained_graph: Option<GraphId>,
    retained_base: Option<Arc<GraphColorMetrics>>,
    retained_sources: Vec<(NodeId, Arc<GraphColorMetrics>)>,
    warming: bool,
}

impl GraphColorCache {
    fn sync_retained_graph(&mut self, graph: GraphId) {
        if self.retained_graph == Some(graph) {
            return;
        }
        self.retained_graph = Some(graph);
        let old_base = self.retained_base.take();
        let old_sources = std::mem::take(&mut self.retained_sources);
        if old_base.is_some() || !old_sources.is_empty() {
            rayon::spawn(move || {
                drop(old_base);
                drop(old_sources);
            });
        }
    }

    fn retained_lookup(&mut self, key: GraphColorKey) -> Option<Arc<GraphColorMetrics>> {
        self.sync_retained_graph(key.graph_id());
        let Some(source) = key.source else {
            return self.retained_base.clone();
        };
        let pos = self
            .retained_sources
            .iter()
            .position(|(cached_source, _)| *cached_source == source)?;
        if pos + 1 != self.retained_sources.len() {
            let entry = self.retained_sources.remove(pos);
            self.retained_sources.push(entry);
        }
        self.retained_sources
            .last()
            .map(|(_, metrics)| Arc::clone(metrics))
    }

    fn store_retained(&mut self, key: GraphColorKey, metrics: &Arc<GraphColorMetrics>) {
        self.sync_retained_graph(key.graph_id());
        let Some(source) = key.source else {
            if let Some(old) = self.retained_base.replace(Arc::clone(metrics))
                && !Arc::ptr_eq(&old, metrics)
            {
                rayon::spawn(move || drop(old));
            }
            return;
        };
        if let Some(pos) = self
            .retained_sources
            .iter()
            .position(|(cached_source, _)| *cached_source == source)
        {
            let (_, old) = self.retained_sources.remove(pos);
            if !Arc::ptr_eq(&old, metrics) {
                rayon::spawn(move || drop(old));
            }
        }
        self.retained_sources.push((source, Arc::clone(metrics)));
        let mut total_entries = self
            .retained_base
            .as_ref()
            .map_or(0, |base| base.degrees.counts.len())
            + self
                .retained_sources
                .iter()
                .map(|(_, m)| m.degrees.counts.len())
                .sum::<usize>();
        let mut evicted = Vec::new();
        while self.retained_sources.len() > MAX_RETAINED_SOURCES
            || (total_entries > MAX_RETAINED_NODE_ENTRIES && self.retained_sources.len() > 1)
        {
            let (_, old) = self.retained_sources.remove(0);
            total_entries = total_entries.saturating_sub(old.degrees.counts.len());
            evicted.push(old);
        }
        if !evicted.is_empty() {
            rayon::spawn(move || drop(evicted));
        }
    }

    fn spawn_worker(
        key: GraphColorKey,
        mesh: &MeshNetwork,
        ctx: &egui::Context,
        cancel: CancellationToken,
    ) -> mpsc::Receiver<Option<GraphColorMetrics>> {
        // Capture only on a miss and only after the previous worker exits.
        // Degree scans, destination-specific paths and releasing the capture
        // all run off the painted UI thread.
        let snapshot = mesh.graph_color_source();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        rayon::spawn(move || {
            let result = snapshot.compute(f64::from_bits(key.threshold_bits), key.source, &|| {
                cancel.is_canceled()
            });
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        rx
    }

    /// Pre-warms base graph metrics (`source == None`) on a background thread so
    /// switching back to Connectivity Health view updates instantaneously.
    pub(crate) fn warm_base(
        &mut self,
        mesh: &MeshNetwork,
        document: &NetworkDocumentState,
        threshold: f64,
        ctx: &egui::Context,
    ) {
        let count = mesh.node_count();
        if count == 0 || count > WARM_BASE_MAX_NODES {
            return;
        }
        let base_key = GraphColorKey::new(mesh, document, None, threshold);
        self.sync_retained_graph(base_key.graph_id());
        if self.retained_base.is_some() {
            if self.warming {
                self.warming = false;
                let _ = self.cache.update_with(None, |_, _| mpsc::channel().1);
            }
            return;
        }
        if !self.warming && self.cache.requested().is_some() {
            return;
        }
        self.warming = true;
        if let Some(metrics) = self.cache.update_with(Some(base_key), |key, cancel| {
            Self::spawn_worker(key, mesh, ctx, cancel)
        }) {
            self.store_retained(base_key, &metrics);
            self.warming = false;
            let _ = self.cache.update_with(None, |_, _| mpsc::channel().1);
        }
    }

    /// Called every paint frame on the UI thread; returns immediately and launches the compute on
    /// rayon only when `key` changed and no worker is still draining.
    pub(super) fn frame(
        &mut self,
        key: Option<GraphColorKey>,
        mesh: &MeshNetwork,
        ctx: &egui::Context,
    ) -> GraphColorFrame {
        self.update_with(key, |key, cancel| {
            Self::spawn_worker(key, mesh, ctx, cancel)
        })
    }

    fn update_with(
        &mut self,
        key: Option<GraphColorKey>,
        launch: impl FnOnce(
            GraphColorKey,
            CancellationToken,
        ) -> mpsc::Receiver<Option<GraphColorMetrics>>,
    ) -> GraphColorFrame {
        let Some(k) = key else {
            if self.warming {
                if let Some(warm_key) = self.cache.requested()
                    && let Some(metrics) = self
                        .cache
                        .update_with(Some(warm_key), |_, _| mpsc::channel().1)
                {
                    self.store_retained(warm_key, &metrics);
                    self.warming = false;
                    let _ = self.cache.update_with(None, |_, _| mpsc::channel().1);
                }
            } else {
                let _ = self.cache.update_with(None, launch);
            }
            return GraphColorFrame {
                active: false,
                result: None,
            };
        };

        self.warming = false;
        if let Some(hit) = self.retained_lookup(k) {
            let _ = self.cache.update_with(None, |_, _| mpsc::channel().1);
            return GraphColorFrame {
                active: true,
                result: Some(hit),
            };
        }
        let result = self.cache.update_with(Some(k), launch);
        if let Some(metrics) = &result {
            self.store_retained(k, metrics);
        }
        GraphColorFrame {
            active: self.cache.requested().is_some(),
            result,
        }
    }
}

#[cfg(test)]
#[path = "graph_colors/tests.rs"]
mod tests;
