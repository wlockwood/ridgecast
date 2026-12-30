//! Shared, versioned background analysis for connectivity opportunity views.

use super::{
    background_cache::LatestCache, graph_colors::GraphColorKey,
    network_document::NetworkDocumentState,
};
use crate::graph::{connectivity::ConnectivityScores, routing::MeshNetwork};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// Holds back optional background pre-warming while the network is being edited.
///
/// Every node move bumps the topology revision, so without this a drag would cancel and respawn
/// the pre-warm workers (and make the UI thread copy the graph under them) on every frame.
#[derive(Default)]
pub(crate) struct PrewarmGate {
    seen: Option<(u64, Instant)>,
}

impl PrewarmGate {
    /// How long the topology must stay unchanged before pre-warming may start.
    pub(crate) const QUIET: Duration = Duration::from_millis(750);

    /// `None` once `revision` has been stable for [`Self::QUIET`]; otherwise the time left.
    pub(crate) fn wait(&mut self, revision: u64, now: Instant) -> Option<Duration> {
        match self.seen {
            Some((seen, since)) if seen == revision => {
                let quiet = now.saturating_duration_since(since);
                (quiet < Self::QUIET).then(|| Self::QUIET - quiet)
            }
            _ => {
                self.seen = Some((revision, now));
                Some(Self::QUIET)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key {
    graph: GraphColorKey,
    retention: u64,
    include_links: bool,
}

#[derive(Default)]
pub(crate) struct ConnectivityCache {
    cache: LatestCache<Key, ConnectivityScores>,
    retained: Option<(Key, Arc<ConnectivityScores>)>,
}

fn satisfies(key: Key, graph: GraphColorKey, retention: f64, need_links: bool) -> bool {
    key.graph == graph
        && (!need_links || (key.include_links && key.retention == retention.to_bits()))
}

impl ConnectivityCache {
    fn retire_retained(&mut self) {
        if let Some(old) = self.retained.take() {
            rayon::spawn(move || drop(old));
        }
    }

    pub fn update(
        &mut self,
        mesh: &MeshNetwork,
        document: &NetworkDocumentState,
        request: Option<bool>,
        threshold: f64,
        retention: f64,
        ctx: &egui::Context,
    ) {
        let graph = GraphColorKey::new(mesh, document, None, threshold);
        if self
            .retained
            .as_ref()
            .is_some_and(|(key, _)| key.graph != graph)
        {
            self.retire_retained();
        }
        let Some(include_links) = request else {
            self.retire_retained();
            self.cache.update_with(None, |_, _| mpsc::channel().1);
            return;
        };
        if let Some((key, _)) = &self.retained
            && satisfies(*key, graph, retention, include_links)
        {
            // Keep retained scores resident and cancel any superseded worker.
            self.cache.update_with(None, |_, _| mpsc::channel().1);
            return;
        }
        let key = Key {
            graph,
            retention: if include_links {
                retention.to_bits()
            } else {
                0
            },
            include_links,
        };
        if let Some(scores) = self.cache.update_with(Some(key), |key, cancel| {
            let source = mesh.graph_color_source();
            let ctx = ctx.clone();
            let (tx, rx) = mpsc::channel();
            rayon::spawn(move || {
                let scores =
                    source.compute_connectivity(threshold, retention, key.include_links, &|| {
                        cancel.is_canceled()
                    });
                let _ = tx.send(scores);
                ctx.request_repaint();
            });
            rx
        }) {
            let old = self.retained.replace((key, scores));
            if let Some(old) = old {
                rayon::spawn(move || drop(old));
            }
        }
    }

    /// Retains completed connectivity scores for the current graph while canceling
    /// any pending worker when no connectivity view is active.
    pub fn retain_for_graph(
        &mut self,
        mesh: &MeshNetwork,
        document: &NetworkDocumentState,
        threshold: f64,
    ) {
        let graph = GraphColorKey::new(mesh, document, None, threshold);
        if self
            .retained
            .as_ref()
            .is_some_and(|(key, _)| key.graph != graph)
        {
            self.retire_retained();
        }
        self.cache.update_with(None, |_, _| mpsc::channel().1);
    }

    /// Validate against live inputs as well as the requested generation: popup
    /// edits can occur after this frame's poll, and must never export stale colors.
    pub fn current(
        &self,
        mesh: &MeshNetwork,
        document: &NetworkDocumentState,
        threshold: f64,
        retention: f64,
        need_links: bool,
    ) -> Option<Arc<ConnectivityScores>> {
        let graph = GraphColorKey::new(mesh, document, None, threshold);
        if let Some((key, scores)) = &self.retained
            && satisfies(*key, graph, retention, need_links)
        {
            return Some(scores.clone());
        }
        let key = self.cache.requested()?;
        if !satisfies(key, graph, retention, need_links) {
            return None;
        }
        self.cache.ready()
    }
}

impl super::RidgeCastApp {
    /// Whether optional pre-warming (work no visible view is waiting for) may run now: the
    /// network has been unchanged for [`PrewarmGate::QUIET`] and no coverage run is active.
    /// Views that need a result immediately do not consult this.
    pub(crate) fn background_prewarm_allowed(&mut self, ctx: &egui::Context) -> bool {
        if let Some(remaining) = self
            .prewarm_gate
            .wait(self.mesh.topology_revision(), Instant::now())
        {
            ctx.request_repaint_after(remaining);
            return false;
        }
        !self.coverage_run.is_calculating_coverage
    }

    pub(crate) fn poll_connectivity(&mut self, ctx: &egui::Context) {
        let links = self.link_view_mode == super::LinkViewMode::ConnectivityPotential
            || (self.link_display.window_open && self.link_display.potential_section_open);
        let nodes = self.node_icon_view == super::NodeIconView::HarmonicConnectivity;
        let prewarm = !self.link_run.is_calculating
            && self.mesh.node_count() > 0
            && self.mesh.node_count() <= 2_500
            && self.mesh.link_count() <= 30_000
            && self.background_prewarm_allowed(ctx);
        if !self.link_run.is_calculating && (links || nodes || prewarm) {
            self.graph_display.connectivity_cache.update(
                &self.mesh,
                &self.network_document,
                Some(links || prewarm),
                self.global_snr_threshold,
                self.link_display.hop_retention,
                ctx,
            );
        } else {
            self.graph_display.connectivity_cache.retain_for_graph(
                &self.mesh,
                &self.network_document,
                self.global_snr_threshold,
            );
        }
    }

    pub(crate) fn connectivity_scores(&self, links: bool) -> Option<Arc<ConnectivityScores>> {
        self.graph_display.connectivity_cache.current(
            &self.mesh,
            &self.network_document,
            self.global_snr_threshold,
            self.link_display.hop_retention,
            links,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prewarm_waits_for_the_topology_to_hold_still() {
        let mut gate = PrewarmGate::default();
        let t0 = Instant::now();
        assert_eq!(gate.wait(1, t0), Some(PrewarmGate::QUIET));
        let half = t0 + PrewarmGate::QUIET / 2;
        assert_eq!(gate.wait(1, half), Some(PrewarmGate::QUIET / 2));
        // A drag bumps the revision, which restarts the quiet period.
        assert_eq!(gate.wait(2, half), Some(PrewarmGate::QUIET));
        assert_eq!(
            gate.wait(2, half + PrewarmGate::QUIET / 2),
            Some(PrewarmGate::QUIET / 2)
        );
        assert_eq!(gate.wait(2, half + PrewarmGate::QUIET), None);
        // Still quiet later, so it stays allowed.
        assert_eq!(gate.wait(2, half + PrewarmGate::QUIET * 4), None);
    }

    #[test]
    fn warm_worker_results_are_shared_and_live_input_changes_never_leak_stale_scores() {
        let ctx = egui::Context::default();
        let mut mesh = MeshNetwork::new();
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 1,
            ..Default::default()
        });
        let mut document = NetworkDocumentState::default();
        let mut cache = ConnectivityCache::default();
        let start = std::time::Instant::now();
        let first = loop {
            cache.update(&mesh, &document, Some(true), 0.0, 0.5, &ctx);
            if let Some(value) = cache.current(&mesh, &document, 0.0, 0.5, true) {
                break value;
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(10));
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        cache.update(&mesh, &document, Some(true), 0.0, 0.5, &ctx);
        assert!(Arc::ptr_eq(
            &first,
            &cache.current(&mesh, &document, 0.0, 0.5, true).unwrap()
        ));
        assert!(cache.current(&mesh, &document, 1.0, 0.5, true).is_none());
        assert!(cache.current(&mesh, &document, 0.0, 0.75, true).is_none());
        // Node harmonic scores do not depend on link hop retention.
        assert!(cache.current(&mesh, &document, 0.0, 0.75, false).is_some());
        document.revision = document.revision.wrapping_add(1);
        assert!(cache.current(&mesh, &document, 0.0, 0.5, true).is_none());
        document.revision = document.revision.wrapping_sub(1);
        document.epoch = document.epoch.wrapping_add(1);
        assert!(cache.current(&mesh, &document, 0.0, 0.5, true).is_none());
        document.epoch = document.epoch.wrapping_sub(1);
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 2,
            ..Default::default()
        });
        assert!(cache.current(&mesh, &document, 0.0, 0.5, true).is_none());
        cache.update(&mesh, &document, None, 0.0, 0.5, &ctx);
        assert!(cache.current(&mesh, &document, 0.0, 0.5, true).is_none());
    }

    #[test]
    fn retain_for_graph_preserves_connectivity_scores_across_view_switches() {
        let ctx = egui::Context::default();
        let mut mesh = MeshNetwork::new();
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 1,
            ..Default::default()
        });
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 2,
            ..Default::default()
        });
        mesh.add_link(crate::graph::models::DirectedLink {
            source_id: 1,
            target_id: 2,
            snr_db: 15.0,
            path_loss_db: 90.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        mesh.add_link(crate::graph::models::DirectedLink {
            source_id: 2,
            target_id: 1,
            snr_db: 15.0,
            path_loss_db: 90.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let document = NetworkDocumentState::default();
        let mut cache = ConnectivityCache::default();
        let start = std::time::Instant::now();
        let full = loop {
            cache.update(&mesh, &document, Some(true), 0.0, 0.5, &ctx);
            if let Some(value) = cache.current(&mesh, &document, 0.0, 0.5, true) {
                break value;
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(10));
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        // Leaving connectivity views preserves the retained full scores.
        cache.retain_for_graph(&mesh, &document, 0.0);
        let retained_links = cache.current(&mesh, &document, 0.0, 0.5, true).unwrap();
        assert!(Arc::ptr_eq(&full, &retained_links));
        // Switching to node-only HarmonicConnectivity reuses the same Arc.
        cache.update(&mesh, &document, Some(false), 0.0, 0.5, &ctx);
        let reused_nodes = cache.current(&mesh, &document, 0.0, 0.5, false).unwrap();
        assert!(Arc::ptr_eq(&full, &reused_nodes));
        // Topology mutations retire stale retained scores.
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 3,
            ..Default::default()
        });
        cache.retain_for_graph(&mesh, &document, 0.0);
        assert!(cache.current(&mesh, &document, 0.0, 0.5, true).is_none());
    }
}
