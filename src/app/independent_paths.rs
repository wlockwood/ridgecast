//! The map's independent-paths overlay: up to three routes between two nodes that share no
//! intermediate node, drawn best first (solid yellow, then dashed cyan and green).
//!
//! A pair is shown when it is pinned from the node context menu, or, with View → Independent
//! Paths on, whenever exactly two nodes are selected. The search runs on a worker through
//! [`LatestCache`], keyed by the document and graph revisions so edits recompute it.

use super::background_cache::LatestCache;
use super::network_document::NetworkDocumentState;
use crate::graph::models::NodeId;
use crate::graph::routing::MeshNetwork;
use eframe::egui;
use std::collections::HashSet;
use std::sync::{Arc, mpsc};

/// One route: its total cost, its overlap with the first route (normally 0, since used nodes
/// are blocked), and its node IDs from source to target.
pub(crate) type IndependentPath = (f64, f64, Vec<NodeId>);

/// The best route plus up to two alternates.
const PATH_COUNT: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PathsKey {
    document_epoch: u64,
    // Undo and merges can replace the graph within one document with the same topology
    // revision, so the document revision is part of the identity too.
    document_revision: u64,
    topology_revision: u64,
    /// `(source, target)`: links are directed, so the order matters.
    pair: (NodeId, NodeId),
}

#[derive(Default)]
pub(crate) struct IndependentPaths {
    /// A pair chosen from the context menu; shown until unpinned, whatever is selected.
    pinned: Option<(NodeId, NodeId)>,
    cache: LatestCache<PathsKey, Vec<IndependentPath>>,
}

impl IndependentPaths {
    /// Shows routes from `source` to `target` until [`Self::unpin`].
    pub(crate) fn pin(&mut self, source: NodeId, target: NodeId) {
        self.pinned = Some((source, target));
    }

    pub(crate) fn unpin(&mut self) {
        self.pinned = None;
    }

    pub(crate) fn pinned(&self) -> Option<(NodeId, NodeId)> {
        self.pinned
    }

    /// Called every paint frame on the UI thread: returns the routes for the pair being shown
    /// once they are ready, starting the search on a worker when the pair or graph changed.
    pub(crate) fn frame(
        &mut self,
        mesh: &MeshNetwork,
        document: &NetworkDocumentState,
        follow_selection: bool,
        selection_order: &[NodeId],
        selected: &HashSet<NodeId>,
        ctx: &egui::Context,
    ) -> Option<Arc<Vec<IndependentPath>>> {
        let pair = self
            .pinned
            .or_else(|| follow_selection.then(|| selected_pair(selection_order, selected))?);
        let key = pair.map(|pair| PathsKey {
            document_epoch: document.epoch,
            document_revision: document.revision,
            topology_revision: mesh.topology_revision(),
            pair,
        });
        self.cache.update_with(key, |key, cancel| {
            // A constant-time capture; the search and the release run off the UI thread.
            let source = mesh.graph_color_source();
            let ctx = ctx.clone();
            let (tx, rx) = mpsc::channel();
            rayon::spawn(move || {
                let paths = source
                    .disjoint_paths(key.pair.0, key.pair.1, PATH_COUNT, &|| cancel.is_canceled());
                let _ = tx.send(paths);
                ctx.request_repaint();
            });
            rx
        })
    }
}

/// The `(source, target)` pair for a selection of exactly two nodes: the one selected first is
/// the source. Falls back to ID order when the selection order does not cover both.
pub(crate) fn selected_pair(
    selection_order: &[NodeId],
    selected: &HashSet<NodeId>,
) -> Option<(NodeId, NodeId)> {
    if selected.len() != 2 {
        return None;
    }
    let ordered: Vec<NodeId> = selection_order
        .iter()
        .copied()
        .filter(|id| selected.contains(id))
        .collect();
    if let [source, target] = ordered[..] {
        return Some((source, target));
    }
    let mut ids: Vec<NodeId> = selected.iter().copied().collect();
    ids.sort_unstable();
    Some((ids[0], ids[1]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_selected_node_is_the_source() {
        let selected = HashSet::from([7, 3]);
        assert_eq!(selected_pair(&[7, 3], &selected), Some((7, 3)));
        assert_eq!(selected_pair(&[3, 7], &selected), Some((3, 7)));
        // Without a usable order the pair still resolves, by ID.
        assert_eq!(selected_pair(&[], &selected), Some((3, 7)));
        assert_eq!(selected_pair(&[3], &HashSet::from([3])), None);
    }

    #[test]
    fn a_pinned_pair_is_searched_on_a_worker_and_wins_over_the_selection() {
        let mut mesh = MeshNetwork::new();
        for id in 0..4 {
            mesh.add_node(crate::graph::models::NodeProfile {
                id,
                ..Default::default()
            });
        }
        // Two routes from 0 to 3: via 1 and via 2. The search only uses links that work both
        // ways, so each hop gets a link in each direction.
        for (a, b) in [(0, 1), (1, 3), (0, 2), (2, 3)]
            .into_iter()
            .flat_map(|(a, b)| [(a, b), (b, a)])
        {
            mesh.add_link(crate::graph::models::DirectedLink {
                source_id: a,
                target_id: b,
                snr_db: 20.0,
                path_loss_db: 100.0,
                rsl_dbm: -90.0,
                receiver_noise: None,
                provenance: Default::default(),
            });
        }
        let document = NetworkDocumentState::default();
        let ctx = egui::Context::default();
        let mut overlay = IndependentPaths::default();
        overlay.pin(0, 3);
        let selection = HashSet::from([1, 2]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let paths = loop {
            if let Some(paths) = overlay.frame(&mesh, &document, true, &[1, 2], &selection, &ctx) {
                break paths;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "search never finished"
            );
            std::thread::yield_now();
        };
        assert_eq!(paths.len(), 2);
        assert!(
            paths
                .iter()
                .all(|(_, _, path)| path.first() == Some(&0) && path.last() == Some(&3))
        );
        overlay.unpin();
        assert_eq!(overlay.pinned(), None);
    }
}
