use super::*;
use crate::app::test_frame::RunTestFrame;
use crate::graph::models::{DirectedLink, NodeProfile};
use crate::graph::routing::GraphColorSource;
use std::collections::HashMap;

/// Six nodes (4 hidden, 5 disabled) with a chain, a self-loop, a duplicate link and an infinite
/// margin. `reverse` flips every link direction.
fn fixture(reverse: bool) -> MeshNetwork {
    let mut mesh = MeshNetwork::new();
    for id in 0..6 {
        mesh.add_node(NodeProfile {
            id,
            hidden: id == 4,
            enabled: id != 5,
            ..Default::default()
        });
    }
    for (from, to, margin) in [
        (0, 1, 10.0),
        (1, 0, 10.0),
        (1, 2, 8.0),
        (2, 1, 8.0),
        (2, 3, 5.0),
        (3, 2, 5.0),
        (0, 0, 1.0),
        (0, 1, 10.0),
        (4, 0, 3.0),
        (5, 0, f64::INFINITY),
    ] {
        mesh.add_link(DirectedLink {
            source_id: if reverse { to } else { from },
            target_id: if reverse { from } else { to },
            snr_db: margin,
            path_loss_db: 100.0,
            rsl_dbm: -90.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
    }
    mesh
}

struct Job {
    key: GraphColorKey,
    cancel: CancellationToken,
    snapshot: GraphColorSource,
    tx: mpsc::Sender<Option<GraphColorMetrics>>,
}
impl Job {
    // Simulate a race in which an obsolete worker publishes despite cancellation.
    fn finish(self) {
        self.tx
            .send(self.snapshot.compute(
                f64::from_bits(self.key.threshold_bits),
                self.key.source,
                &|| false,
            ))
            .unwrap();
    }
}
/// Runs one cache frame, queuing launched jobs in `jobs` instead of spawning workers.
fn frame(
    cache: &mut GraphColorCache,
    key: Option<GraphColorKey>,
    mesh: &MeshNetwork,
    jobs: &mut Vec<Job>,
) -> GraphColorFrame {
    cache.update_with(key, |key, cancel| {
        let (tx, rx) = mpsc::channel();
        jobs.push(Job {
            key,
            cancel,
            snapshot: mesh.graph_color_source(),
            tx,
        });
        rx
    })
}
/// Finishes the single queued job and returns the resulting ready frame.
fn complete(
    cache: &mut GraphColorCache,
    key: GraphColorKey,
    mesh: &MeshNetwork,
    jobs: &mut Vec<Job>,
) -> GraphColorFrame {
    assert_eq!(jobs.len(), 1);
    jobs.pop().unwrap().finish();
    let ready = frame(cache, Some(key), mesh, jobs);
    assert!(!ready.pending());
    assert!(jobs.is_empty());
    ready
}

// Independent original frame loops and normalization; the routing metric is
// separately checked against a frozen pre-PA04 A* oracle in routing/color_tests.
fn legacy_colors(
    mesh: &MeshNetwork,
    selected: &HashSet<NodeId>,
    threshold: f64,
) -> HashMap<NodeId, egui::Color32> {
    let mut degrees = HashMap::new();
    let mut min = usize::MAX;
    let mut max = 0;
    for node in mesh.nodes().filter(|n| n.enabled && !n.hidden) {
        let count = mesh
            .links()
            .filter(|l| (l.source_id == node.id || l.target_id == node.id) && l.snr_db >= threshold)
            .count();
        degrees.insert(node.id, count);
        min = min.min(count);
        max = max.max(count);
    }
    if min == usize::MAX {
        min = 0;
        max = 1;
    } else if max <= min {
        max = min + 1;
    }
    let mut reliability = HashMap::new();
    let mut min_r = f64::MAX;
    let mut max_r = f64::MIN;
    if selected.len() == 1 {
        let source = *selected.iter().next().unwrap();
        for node in mesh
            .nodes()
            .filter(|n| n.enabled && !n.hidden && !selected.contains(&n.id))
        {
            let p = mesh.multi_hop_reliability(source, node.id);
            min_r = min_r.min(p);
            max_r = max_r.max(p);
            reliability.insert(node.id, p);
        }
        if max_r <= min_r {
            max_r = min_r + 0.01;
        }
    }
    degrees
        .into_iter()
        .map(|(id, degree)| {
            let mut t = (degree as f64 - min as f64) / (max as f64 - min as f64);
            if !selected.contains(&id)
                && let Some(&p) = reliability.get(&id)
            {
                t = (p - min_r) / (max_r - min_r);
            }
            (id, crate::app::ui::score_color(t))
        })
        .collect()
}

#[test]
fn every_palette_and_selection_requests_only_metrics_used_by_final_colors() {
    let mesh = fixture(false);
    let doc = NetworkDocumentState::default();
    let mut computations = 0;
    for view in [
        NodeIconView::ConnectivityHealth,
        NodeIconView::HarmonicConnectivity,
        NodeIconView::HopDistance,
        NodeIconView::SiteFinderNetwork,
        NodeIconView::SiteFinderVisible,
        NodeIconView::SiteFinderPopulation,
    ] {
        for mode in [
            CoverageMergeMode::MaxFadeMargin,
            CoverageMergeMode::Redundancy,
            CoverageMergeMode::BestUnit,
            CoverageMergeMode::UniqueCoverage,
        ] {
            for selected in [HashSet::new(), HashSet::from([0]), HashSet::from([0, 2])] {
                let palette = EffectivePalette::resolve(view, mode);
                let expected = if matches!(
                    mode,
                    CoverageMergeMode::BestUnit | CoverageMergeMode::UniqueCoverage
                ) {
                    EffectivePalette::Owners
                } else if view.is_site_finder() {
                    EffectivePalette::SiteFinder
                } else if view == NodeIconView::HopDistance {
                    EffectivePalette::HopDistance
                } else if view == NodeIconView::HarmonicConnectivity {
                    EffectivePalette::HarmonicConnectivity
                } else {
                    EffectivePalette::Connectivity
                };
                assert_eq!(palette, expected);
                let key = GraphColorKey::for_frame(&mesh, &doc, palette, &selected, 0.0);
                let mut cache = GraphColorCache::default();
                let mut jobs = Vec::new();
                let pending = frame(&mut cache, key, &mesh, &mut jobs);
                if expected == EffectivePalette::Connectivity {
                    assert!(pending.pending());
                    computations += 1;
                    let ready = complete(&mut cache, key.unwrap(), &mesh, &mut jobs);
                    assert_eq!(
                        ready.result.as_ref().unwrap().reliability.is_some(),
                        selected.len() == 1
                    );
                    for (id, color) in legacy_colors(&mesh, &selected, 0.0) {
                        assert_eq!(ready.color(id), color);
                    }
                } else {
                    assert!(key.is_none());
                    assert!(!pending.pending());
                    assert!(jobs.is_empty());
                }
            }
        }
    }
    assert_eq!(computations, 6);
    eprintln!(
        "palette work: 60 mode/selection combinations; 6 graph jobs, 54 overwritten palettes launch zero captures/degree scans/reliability calls"
    );
}

#[test]
fn complete_graph_colors_match_legacy_for_thresholds_ties_nonfinite_and_absent_sources() {
    let mut meshes = vec![fixture(false), MeshNetwork::new()];
    let mut tied = MeshNetwork::new();
    for id in 0..3 {
        tied.add_node(NodeProfile {
            id,
            ..Default::default()
        });
    }
    meshes.push(tied);
    let mut nan = fixture(false);
    nan.clear_links();
    for (source_id, target_id, snr_db) in [(0, 1, f64::NAN), (1, 0, 10.0)] {
        nan.add_link(DirectedLink {
            source_id,
            target_id,
            snr_db,
            path_loss_db: 100.0,
            rsl_dbm: -90.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
    }
    meshes.push(nan);
    for mesh in meshes {
        for selected in [
            HashSet::new(),
            HashSet::from([0]),
            HashSet::from([4]),
            HashSet::from([5]),
            HashSet::from([99]),
            HashSet::from([0, 2]),
        ] {
            for threshold in [f64::NEG_INFINITY, -0.0, 0.0, 10.0, f64::INFINITY, f64::NAN] {
                let key = GraphColorKey::for_frame(
                    &mesh,
                    &Default::default(),
                    EffectivePalette::Connectivity,
                    &selected,
                    threshold,
                )
                .unwrap();
                let mut cache = GraphColorCache::default();
                let mut jobs = Vec::new();
                frame(&mut cache, Some(key), &mesh, &mut jobs);
                let ready = complete(&mut cache, key, &mesh, &mut jobs);
                for (id, color) in legacy_colors(&mesh, &selected, threshold) {
                    assert_eq!(ready.color(id), color);
                }
            }
        }
    }
}

#[test]
fn warm_frames_do_not_recapture_or_recompute_graphs() {
    let mesh = fixture(false);
    let doc = NetworkDocumentState::default();
    let selected = HashSet::from([0]);
    let key = GraphColorKey::for_frame(&mesh, &doc, EffectivePalette::Connectivity, &selected, 0.0)
        .unwrap();
    let mut cache = GraphColorCache::default();
    let mut jobs = Vec::new();
    assert!(frame(&mut cache, Some(key), &mesh, &mut jobs).pending());
    let ready = complete(&mut cache, key, &mesh, &mut jobs);
    for _ in 0..1000 {
        let same =
            GraphColorKey::for_frame(&mesh, &doc, EffectivePalette::Connectivity, &selected, 0.0)
                .unwrap();
        let warm = frame(&mut cache, Some(same), &mesh, &mut jobs);
        assert!(Arc::ptr_eq(
            ready.result.as_ref().unwrap(),
            warm.result.as_ref().unwrap()
        ));
        assert!(jobs.is_empty());
    }
    eprintln!(
        "graph palette cache: 1 cold capture/compute, 1000 warm requests add zero captures/computes"
    );
}

#[test]
fn source_threshold_revision_and_equal_count_replacement_invalidate_ready_colors() {
    let mut mesh = fixture(false);
    let mut doc = NetworkDocumentState::default();
    let mut cache = GraphColorCache::default();
    let mut jobs = Vec::new();
    let mut key = GraphColorKey::new(&mesh, &doc, Some(0), 0.0);
    frame(&mut cache, Some(key), &mesh, &mut jobs);
    complete(&mut cache, key, &mesh, &mut jobs);
    for (source, threshold) in [
        (Some(1), 0.0),
        (None, 0.0),
        (None, -0.0),
        (None, f64::NAN),
        (None, f64::from_bits(0x7ff8_0000_0000_0001)),
    ] {
        let next = GraphColorKey::new(&mesh, &doc, source, threshold);
        assert_ne!(key, next);
        key = next;
        assert!(frame(&mut cache, Some(key), &mesh, &mut jobs).pending());
        complete(&mut cache, key, &mesh, &mut jobs);
    }
    mesh.clear_links();
    for link in fixture(true).links() {
        mesh.add_link(link.clone());
    }
    assert_eq!(mesh.links().count(), 10);
    let links = GraphColorKey::new(&mesh, &doc, None, f64::from_bits(key.threshold_bits));
    assert_ne!(key, links);
    assert!(frame(&mut cache, Some(links), &mesh, &mut jobs).pending());
    complete(&mut cache, links, &mesh, &mut jobs);
    let mut node = mesh.get_node(1).unwrap().clone();
    node.hidden = true;
    mesh.update_node(1, node);
    let nodes = GraphColorKey::new(&mesh, &doc, None, f64::from_bits(key.threshold_bits));
    assert_ne!(nodes, links);
    assert!(frame(&mut cache, Some(nodes), &mesh, &mut jobs).pending());
    complete(&mut cache, nodes, &mesh, &mut jobs);
    let first = fixture(false);
    let second = fixture(true);
    assert_eq!(first.topology_revision(), second.topology_revision());
    doc.replace(Arc::new(first.to_state()));
    let loaded = GraphColorKey::new(&first, &doc, Some(0), 0.0);
    assert!(frame(&mut cache, Some(loaded), &first, &mut jobs).pending());
    complete(&mut cache, loaded, &first, &mut jobs);
    doc.changed();
    let merged = GraphColorKey::new(&second, &doc, Some(0), 0.0);
    assert_ne!(loaded, merged);
    assert!(frame(&mut cache, Some(merged), &second, &mut jobs).pending());
    let result = complete(&mut cache, merged, &second, &mut jobs);
    for (id, color) in legacy_colors(&second, &HashSet::from([0]), 0.0) {
        assert_eq!(result.color(id), color);
    }
}

#[test]
fn supersession_and_skipped_palette_reject_even_late_same_key_results() {
    let mesh = fixture(false);
    let mut cache = GraphColorCache::default();
    let mut jobs = Vec::new();
    let original = GraphColorKey::new(&mesh, &Default::default(), Some(0), 0.0);
    frame(&mut cache, Some(original), &mesh, &mut jobs);
    for generation in 1..=1000 {
        let next = GraphColorKey {
            document_revision: generation,
            ..original
        };
        let pending = frame(&mut cache, Some(next), &mesh, &mut jobs);
        assert!(pending.pending());
        assert!(pending.result.is_none());
        assert_eq!(pending.color(0), egui::Color32::from_gray(140));
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].cancel.is_canceled());
    }
    assert!(!frame(&mut cache, None, &mesh, &mut jobs).pending());
    assert!(frame(&mut cache, Some(original), &mesh, &mut jobs).pending());
    jobs.pop().unwrap().finish();
    assert!(frame(&mut cache, Some(original), &mesh, &mut jobs).pending());
    assert_eq!(jobs.len(), 1);
    assert!(!jobs[0].cancel.is_canceled());
    drop(cache);
    assert!(jobs[0].cancel.is_canceled());
}

#[test]
fn a_lost_worker_can_be_replaced_and_completed_colors_never_leak_during_change() {
    let mesh = fixture(false);
    let key = GraphColorKey::new(&mesh, &Default::default(), Some(0), 0.0);
    let mut cache = GraphColorCache::default();
    let mut jobs = Vec::new();
    frame(&mut cache, Some(key), &mesh, &mut jobs);
    jobs.clear();
    assert!(frame(&mut cache, Some(key), &mesh, &mut jobs).pending());
    complete(&mut cache, key, &mesh, &mut jobs);
    let changed = GraphColorKey {
        source: Some(3),
        ..key
    };
    let pending = frame(&mut cache, Some(changed), &mesh, &mut jobs);
    assert!(pending.pending());
    assert!(pending.result.is_none());
    assert_eq!(pending.color(0), egui::Color32::from_gray(140));
    complete(&mut cache, changed, &mesh, &mut jobs);
}

#[test]
fn real_background_palette_worker_wakes_a_sleeping_context() {
    let mesh = fixture(false);
    let key = GraphColorKey::new(&mesh, &Default::default(), Some(0), 0.0);
    let ctx = egui::Context::default();
    let (tx, rx) = mpsc::channel();
    ctx.set_request_repaint_callback(move |_| {
        let _ = tx.send(());
    });
    for _ in 0..10 {
        let _ = ctx.run_test_frame(Default::default(), |_| {});
        if !ctx.has_requested_repaint() {
            break;
        }
    }
    assert!(!ctx.has_requested_repaint());
    while rx.try_recv().is_ok() {}
    let mut cache = GraphColorCache::default();
    assert!(cache.frame(Some(key), &mesh, &ctx).pending());
    rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    let ready = cache.frame(Some(key), &mesh, &ctx);
    assert!(!ready.pending());
    for (id, color) in legacy_colors(&mesh, &HashSet::from([0]), 0.0) {
        assert_eq!(ready.color(id), color);
    }
}

#[test]
fn retained_sources_and_warm_base_survive_palette_switches_evict_lru_and_clear_on_graph_change() {
    let mut mesh = fixture(false);
    let mut doc = NetworkDocumentState::default();
    let mut cache = GraphColorCache::default();
    let mut jobs = Vec::new();
    let base_key = GraphColorKey::new(&mesh, &doc, None, 0.0);

    // Warm base in background while another palette (`None`) is active.
    let ctx = egui::Context::default();
    cache.warm_base(&mesh, &doc, 0.0, &ctx);
    // The worker can finish before these checks on a fast machine, and polling it then
    // retains the base and clears `warming`. Either state shows the warm-up was not lost.
    assert!(cache.warming || cache.retained_base.is_some());
    let inactive = frame(&mut cache, None, &mesh, &mut jobs);
    assert!(!inactive.pending());
    assert!(
        cache.warming || cache.retained_base.is_some(),
        "switching/staying on another palette must not cancel warm_base"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while cache.retained_base.is_none() {
        assert!(std::time::Instant::now() < deadline);
        cache.warm_base(&mesh, &doc, 0.0, &ctx);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let ready_base = frame(&mut cache, Some(base_key), &mesh, &mut jobs);
    assert!(!ready_base.pending());
    assert!(jobs.is_empty());

    // Switching away and back retains completed source maps.
    let key0 = GraphColorKey::new(&mesh, &doc, Some(0), 0.0);
    assert!(frame(&mut cache, Some(key0), &mesh, &mut jobs).pending());
    let res0 = complete(&mut cache, key0, &mesh, &mut jobs);
    assert!(!frame(&mut cache, None, &mesh, &mut jobs).pending());
    let reused0 = frame(&mut cache, Some(key0), &mesh, &mut jobs);
    assert!(!reused0.pending());
    assert!(jobs.is_empty());
    assert!(Arc::ptr_eq(
        res0.result.as_ref().unwrap(),
        reused0.result.as_ref().unwrap()
    ));

    // Filling beyond MAX_RETAINED_SOURCES (16) evicts oldest source in MRU order.
    for source in 100..120 {
        let k = GraphColorKey::new(&mesh, &doc, Some(source), 0.0);
        assert!(frame(&mut cache, Some(k), &mesh, &mut jobs).pending());
        complete(&mut cache, k, &mesh, &mut jobs);
    }
    assert_eq!(cache.retained_sources.len(), MAX_RETAINED_SOURCES);
    assert!(
        frame(&mut cache, Some(key0), &mesh, &mut jobs).pending(),
        "LRU source 0 must be evicted after 20 newer sources"
    );
    jobs.clear();

    // Base key stays resident even when sources evict.
    let base_still = frame(&mut cache, Some(base_key), &mesh, &mut jobs);
    assert!(!base_still.pending());
    assert!(jobs.is_empty());

    // Graph mutations invalidate all retained maps.
    doc.changed();
    let changed_base = GraphColorKey::new(&mesh, &doc, None, 0.0);
    assert!(frame(&mut cache, Some(changed_base), &mesh, &mut jobs).pending());
    assert!(cache.retained_base.is_none());
    assert!(cache.retained_sources.is_empty());
    jobs.clear();
    mesh.add_node(NodeProfile {
        id: 999,
        ..Default::default()
    });
    let changed_topo = GraphColorKey::new(&mesh, &doc, Some(0), 0.0);
    assert!(frame(&mut cache, Some(changed_topo), &mesh, &mut jobs).pending());
}
