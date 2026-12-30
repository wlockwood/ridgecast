//! Versioned background scores for the connection-weakness display.

use crate::graph::{models::NodeId, routing::MeshNetwork};
use eframe::egui;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

/// Worker result, tagged with the `(document epoch, generation)` it was started
/// for. `scores` is `None` when the run was canceled.
struct Reply {
    key: (u64, u64),
    scores: Option<HashMap<NodeId, usize>>,
}
/// Connection-weakness scores for the Vulnerability view, computed off the UI
/// thread. `generation` bumps on every invalidation so a late reply from an
/// older snapshot is dropped.
pub(crate) struct NodeHealthState {
    generation: u64,
    dirty: bool,
    receiver: Option<mpsc::Receiver<Reply>>,
    cancel: Arc<AtomicBool>,
    topology_revision: Option<u64>,
}
impl Default for NodeHealthState {
    fn default() -> Self {
        Self {
            generation: 0,
            dirty: true,
            receiver: None,
            cancel: Arc::new(AtomicBool::new(false)),
            topology_revision: None,
        }
    }
}
impl NodeHealthState {
    fn key(&self, epoch: u64) -> (u64, u64) {
        (epoch, self.generation)
    }
    fn accepts(&self, key: (u64, u64), epoch: u64) -> bool {
        key == self.key(epoch)
    }
    fn should_start(&self, is_calculating: bool, node_count: usize) -> bool {
        self.dirty && !is_calculating && node_count > 0
    }
    /// Cancels any run in flight and marks the scores stale.
    pub(crate) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cancel.store(true, Ordering::Relaxed);
        self.receiver = None;
        self.dirty = true;
    }
    /// Spawns the scoring worker on an isolated snapshot, so later edits on the
    /// UI thread do not copy the graph under it.
    fn start(&mut self, mesh: MeshNetwork, epoch: u64, ctx: &egui::Context) {
        self.dirty = false;
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let key = self.key(epoch);
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let scores = mesh.calculate_vulnerability_cancellable(&cancel);
            let _ = tx.send(Reply { key, scores });
            ctx.request_repaint();
        });
    }
}
impl super::RidgeCastApp {
    pub(crate) fn invalidate_node_health(&mut self) {
        self.node_health.invalidate();
        self.graph_display.centrality_cache.clear();
    }
    /// Per-frame driver: starts scoring in the background whenever topology
    /// changed and no link calculation is running, keeping Vulnerability
    /// statistics resident so switching views is instantaneous. Applies a
    /// reply only if still current.
    pub(crate) fn poll_node_health(&mut self, ctx: &egui::Context) {
        let revision = self.mesh.topology_revision();
        if self.node_health.topology_revision != Some(revision) {
            self.invalidate_node_health();
            self.node_health.topology_revision = Some(revision);
        }
        // Scores are kept resident for instant switching, but nothing waits on them unless the
        // Vulnerability view is showing, so they follow the same quiet-period rule as other
        // pre-warming instead of restarting on every step of a node drag.
        let may_start = self.view_mode == super::ViewMode::Vulnerability
            || self.background_prewarm_allowed(ctx);
        if may_start
            && self
                .node_health
                .should_start(self.link_run.is_calculating, self.mesh.node_count())
        {
            self.node_health.start(
                self.mesh.analysis_source_snapshot(),
                self.network_document.epoch,
                ctx,
            );
        }
        if let Some(receiver) = &self.node_health.receiver {
            match receiver.try_recv() {
                Ok(reply) => {
                    self.node_health.receiver = None;
                    if self
                        .node_health
                        .accepts(reply.key, self.network_document.epoch)
                        && let Some(scores) = reply.scores
                    {
                        self.graph_display.centrality_cache = scores;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if self.view_mode == super::ViewMode::Vulnerability {
                        ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.node_health.receiver = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod menu_overlay_regression_tests {
    use super::*;

    #[test]
    fn menu_overlay_regression_previous_generation_cannot_replace_current_scores() {
        let mut state = NodeHealthState::default();
        let key = state.key(7);
        state.invalidate();
        assert!(!state.accepts(key, 7));
        assert!(!state.accepts(state.key(7), 8));
        assert!(state.accepts(state.key(8), 8));
    }

    #[test]
    fn menu_overlay_regression_canceled_scoring_returns_no_scores() {
        let mesh = crate::graph::routing::MeshNetwork::new();
        let cancel = std::sync::atomic::AtomicBool::new(true);
        assert!(mesh.calculate_vulnerability_cancellable(&cancel).is_none());
    }

    fn link(
        source_id: NodeId,
        target_id: NodeId,
        snr_db: f64,
    ) -> crate::graph::models::DirectedLink {
        crate::graph::models::DirectedLink {
            source_id,
            target_id,
            snr_db,
            path_loss_db: 100.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        }
    }

    #[test]
    fn menu_overlay_regression_snapshot_isolates_link_changes_and_deletion() {
        let mut mesh = MeshNetwork::new();
        for id in 1..=3 {
            mesh.add_node(crate::graph::models::NodeProfile {
                id,
                ..Default::default()
            });
        }
        mesh.add_link(link(1, 2, 20.0));
        mesh.add_link(link(2, 1, 5.0));
        let capture = mesh.analysis_source_snapshot();
        let revision = mesh.topology_revision();
        mesh.clear_links();
        mesh.add_link(link(1, 2, 0.0));
        mesh.add_link(link(2, 1, 5.0));
        assert_ne!(mesh.topology_revision(), revision);
        assert_eq!(capture.calculate_vulnerability()[&1], 10);
        assert_eq!(mesh.calculate_vulnerability()[&1], 17);
        mesh.remove_node(2);
        assert_eq!(mesh.calculate_vulnerability()[&1], 20);
        assert!(!mesh.calculate_vulnerability().contains_key(&2));
        assert_eq!(capture.calculate_vulnerability()[&2], 10);
    }

    #[test]
    fn menu_overlay_regression_large_network_runs_in_worker() {
        let mut mesh = MeshNetwork::new();
        for id in 1..=10_000 {
            mesh.add_node(crate::graph::models::NodeProfile {
                id,
                ..Default::default()
            });
        }
        for id in 1..10_000 {
            mesh.add_link(link(id, id + 1, 20.0));
        }
        let capture_started = std::time::Instant::now();
        let capture = mesh.analysis_source_snapshot();
        let captured_in = capture_started.elapsed();
        let mut state = NodeHealthState::default();
        state.start(capture, 4, &egui::Context::default());
        let reply = state
            .receiver
            .as_ref()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        let scores = reply.scores.unwrap();
        assert_eq!(reply.key, state.key(4));
        assert_eq!(scores.len(), 2);
        assert_eq!(scores[&1], 10);
        assert_eq!(scores[&10_000], 10);
        eprintln!(
            "10,000-node snapshot: {captured_in:?}; worker completed: {:?}",
            capture_started.elapsed()
        );
    }

    #[test]
    fn menu_overlay_regression_prewarms_when_idle_and_non_empty() {
        let mut state = NodeHealthState::default();
        assert!(!state.should_start(false, 0));
        assert!(!state.should_start(true, 10));
        assert!(state.should_start(false, 10));
        state.dirty = false;
        assert!(!state.should_start(false, 10));
        state.invalidate();
        assert!(state.should_start(false, 10));
    }
}
