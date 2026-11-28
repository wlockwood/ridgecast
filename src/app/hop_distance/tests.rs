use super::*;
use crate::app::test_frame::RunTestFrame;
use crate::graph::hop_distance::HopDistanceSnapshot;
use crate::graph::models::{DirectedLink, NodeProfile};
use std::collections::HashMap;

/// A four-node chain 0-1-2-3 with SNR equal to the lower node id; `reverse` flips link direction.
fn fixture(reverse: bool) -> MeshNetwork {
    let mut mesh = MeshNetwork::new();
    for id in 0..4 {
        mesh.add_node(NodeProfile {
            id,
            ..Default::default()
        });
    }
    for id in 0..3 {
        mesh.add_link(DirectedLink {
            source_id: if reverse { id + 1 } else { id },
            target_id: if reverse { id } else { id + 1 },
            snr_db: id as f64,
            path_loss_db: 100.0,
            rsl_dbm: -90.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
    }
    mesh
}

struct Job {
    key: HopKey,
    cancel: CancellationToken,
    snapshot: HopDistanceSnapshot,
    tx: mpsc::Sender<Option<HopDistances>>,
}

impl Job {
    // Deliberately allows a canceled job to send a completed result. This
    // exercises publication races rather than relying on worker cooperation.
    fn finish(self) {
        let result = self.snapshot.compute(
            self.key.source,
            f64::from_bits(self.key.threshold_bits),
            || false,
        );
        self.tx.send(result).unwrap();
    }
}

/// Runs one cache frame, queuing launched jobs in `jobs` instead of spawning workers.
fn frame(
    cache: &mut HopDistanceCache,
    key: Option<HopKey>,
    mesh: &MeshNetwork,
    jobs: &mut Vec<Job>,
) -> HopFrame {
    cache.update_with(key, |key, cancel| {
        let (tx, rx) = mpsc::channel();
        jobs.push(Job {
            key,
            cancel,
            snapshot: mesh.hop_distance_snapshot(),
            tx,
        });
        rx
    })
}

/// Finishes the single queued job and returns the resulting ready frame.
fn complete(
    cache: &mut HopDistanceCache,
    key: HopKey,
    mesh: &MeshNetwork,
    jobs: &mut Vec<Job>,
) -> HopFrame {
    assert_eq!(jobs.len(), 1);
    jobs.pop().unwrap().finish();
    let ready = frame(cache, Some(key), mesh, jobs);
    assert!(!ready.pending());
    assert!(jobs.is_empty());
    ready
}

#[test]
fn cold_then_warm_frames_reuse_one_result_without_recapturing_or_recomputing() {
    let mesh = fixture(false);
    let key = HopKey::new(&mesh, &Default::default(), 0, 0.0);
    let mut cache = HopDistanceCache::default();
    let mut jobs = Vec::new();
    let cold = frame(&mut cache, Some(key), &mesh, &mut jobs);
    assert!(cold.pending());
    assert_eq!(cold.color(0), egui::Color32::WHITE);
    assert_eq!(cold.color(1), egui::Color32::from_gray(140));
    for _ in 0..100 {
        assert!(frame(&mut cache, Some(key), &mesh, &mut jobs).pending());
        assert_eq!(jobs.len(), 1);
    }
    let ready = complete(&mut cache, key, &mesh, &mut jobs);
    for _ in 0..1000 {
        let warm = frame(&mut cache, Some(key), &mesh, &mut jobs);
        assert!(Arc::ptr_eq(
            ready.result.as_ref().unwrap(),
            warm.result.as_ref().unwrap()
        ));
        assert!(jobs.is_empty());
    }
    eprintln!(
        "hop cache work: 1 capture/compute for cold + 100 pending + 1000 warm frames; zero additional launches/captures on warm hits (deterministic worker scheduling)"
    );
}

#[test]
fn completed_colors_keep_the_original_distance_normalization() {
    let mesh = fixture(false);
    for source in 0..=4 {
        let result = mesh
            .hop_distance_snapshot()
            .compute(source, 0.0, || false)
            .unwrap();
        let maximum = result.hops.values().copied().max().unwrap_or(1).max(1);
        let frame = HopFrame {
            source: Some(source),
            result: Some(Arc::new(result)),
        };
        for node in 0..=5 {
            let expected = match frame.result.as_ref().unwrap().hops.get(&node) {
                Some(&0) => egui::Color32::WHITE,
                Some(&hops) => crate::app::ui::relative_color(hops as f64 / maximum as f64),
                None => egui::Color32::from_gray(80),
            };
            assert_eq!(frame.color(node), expected);
        }
    }
    assert_eq!(
        HopFrame {
            source: None,
            result: None
        }
        .color(0),
        egui::Color32::from_gray(80)
    );
}

#[test]
fn selection_and_stronger_palettes_launch_only_when_hop_colors_are_used() {
    let mesh = fixture(false);
    let mut cache = HopDistanceCache::default();
    let mut jobs = Vec::new();
    for view in [
        NodeIconView::ConnectivityHealth,
        NodeIconView::SiteFinderNetwork,
        NodeIconView::SiteFinderVisible,
        NodeIconView::SiteFinderPopulation,
        NodeIconView::HopDistance,
    ] {
        for mode in [
            CoverageMergeMode::MaxFadeMargin,
            CoverageMergeMode::Redundancy,
            CoverageMergeMode::BestUnit,
            CoverageMergeMode::UniqueCoverage,
        ] {
            for selected in [HashSet::new(), HashSet::from([0]), HashSet::from([0, 1])] {
                let source = active_source(view, mode, &selected);
                let expected = (view == NodeIconView::HopDistance
                    && matches!(
                        mode,
                        CoverageMergeMode::MaxFadeMargin | CoverageMergeMode::Redundancy
                    )
                    && selected.len() == 1)
                    .then_some(0);
                assert_eq!(source, expected);
                if source.is_none() {
                    assert!(!frame(&mut cache, None, &mesh, &mut jobs).pending());
                    assert!(jobs.is_empty());
                }
            }
        }
    }
}

#[test]
fn source_threshold_and_document_identity_invalidate_completed_results() {
    let mesh = fixture(false);
    let mut document = NetworkDocumentState::default();
    let mut cache = HopDistanceCache::default();
    let mut jobs = Vec::new();
    let mut key = HopKey::new(&mesh, &document, 0, 0.0);
    frame(&mut cache, Some(key), &mesh, &mut jobs);
    complete(&mut cache, key, &mesh, &mut jobs);
    let nan = f64::from_bits(0x7ff8_0000_0000_0001);
    for (source, threshold) in [
        (1, 0.0),
        (1, -0.0),
        (1, 2.0),
        (1, f64::INFINITY),
        (1, f64::NEG_INFINITY),
        (1, nan),
        (1, f64::NAN),
    ] {
        let next = HopKey::new(&mesh, &document, source, threshold);
        assert_ne!(key, next);
        key = next;
        let pending = frame(&mut cache, Some(key), &mesh, &mut jobs);
        assert!(pending.pending());
        assert!(pending.result.is_none());
        let result = complete(&mut cache, key, &mesh, &mut jobs).result.unwrap();
        assert_eq!(
            *result,
            mesh.hop_distance_snapshot()
                .compute(source, threshold, || false)
                .unwrap()
        );
    }
    document.changed();
    let changed = HopKey::new(&mesh, &document, 1, f64::NAN);
    assert_ne!(changed, key);
    assert!(frame(&mut cache, Some(changed), &mesh, &mut jobs).pending());
    complete(&mut cache, changed, &mesh, &mut jobs);
    document.replace(Arc::new(mesh.to_state()));
    let replaced = HopKey::new(&mesh, &document, 1, f64::NAN);
    assert_ne!(replaced, changed);
    assert!(frame(&mut cache, Some(replaced), &mesh, &mut jobs).pending());
    complete(&mut cache, replaced, &mesh, &mut jobs);
}

#[test]
fn equal_count_link_node_and_whole_mesh_replacements_cannot_reuse_old_maps() {
    let mut mesh = fixture(false);
    let mut document = NetworkDocumentState::default();
    let mut cache = HopDistanceCache::default();
    let mut jobs = Vec::new();
    let key = HopKey::new(&mesh, &document, 0, 0.0);
    frame(&mut cache, Some(key), &mesh, &mut jobs);
    let original = complete(&mut cache, key, &mesh, &mut jobs);
    mesh.clear_links();
    for link in fixture(true).links() {
        mesh.add_link(link.clone());
    }
    assert_eq!(mesh.links().count(), 3);
    let changed = HopKey::new(&mesh, &document, 0, 0.0);
    assert_ne!(key, changed);
    assert!(frame(&mut cache, Some(changed), &mesh, &mut jobs).pending());
    let reversed = complete(&mut cache, changed, &mesh, &mut jobs);
    assert_ne!(original.result, reversed.result);
    let mut node = mesh.get_node(1).unwrap().clone();
    node.hidden = !node.hidden;
    node.enabled = !node.enabled;
    mesh.update_node(1, node);
    assert_eq!(mesh.nodes().count(), 4);
    let edited = HopKey::new(&mesh, &document, 0, 0.0);
    assert_ne!(edited, changed);
    assert!(frame(&mut cache, Some(edited), &mesh, &mut jobs).pending());
    assert_eq!(
        complete(&mut cache, edited, &mesh, &mut jobs).result,
        reversed.result
    );

    // Loaded documents can have identical local graph revisions. Undo/merge
    // replacement within a document is distinguished by document revision.
    let first = fixture(false);
    let second = fixture(true);
    assert_eq!(first.topology_revision(), second.topology_revision());
    document.replace(Arc::new(first.to_state()));
    let loaded = HopKey::new(&first, &document, 0, 0.0);
    assert!(frame(&mut cache, Some(loaded), &first, &mut jobs).pending());
    complete(&mut cache, loaded, &first, &mut jobs);
    document.changed();
    let undo = HopKey::new(&second, &document, 0, 0.0);
    assert_ne!(loaded, undo);
    assert!(frame(&mut cache, Some(undo), &second, &mut jobs).pending());
    let result = complete(&mut cache, undo, &second, &mut jobs)
        .result
        .unwrap();
    assert_eq!(result.hops, HashMap::from([(0, 0)]));
}

#[test]
fn rapid_supersession_retains_one_worker_and_discards_stale_completion() {
    let mesh = fixture(false);
    let mut cache = HopDistanceCache::default();
    let mut jobs = Vec::new();
    let initial = HopKey::new(&mesh, &Default::default(), 0, 0.0);
    frame(&mut cache, Some(initial), &mesh, &mut jobs);
    let mut latest = initial;
    for revision in 1..=1000 {
        latest.document_revision = revision;
        latest.source = 3;
        let pending = frame(&mut cache, Some(latest), &mesh, &mut jobs);
        assert!(pending.pending());
        assert!(pending.result.is_none());
        assert_eq!(pending.color(0), egui::Color32::from_gray(140));
        assert_eq!(pending.color(3), egui::Color32::WHITE);
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].cancel.is_canceled());
    }
    jobs.pop().unwrap().finish();
    let pending = frame(&mut cache, Some(latest), &mesh, &mut jobs);
    assert!(pending.pending());
    assert!(pending.result.is_none());
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].key, latest);
    assert!(!jobs[0].cancel.is_canceled());
    assert_eq!(
        complete(&mut cache, latest, &mesh, &mut jobs)
            .result
            .unwrap()
            .hops,
        HashMap::from([(3, 0)])
    );
}

#[test]
fn deactivate_reactivate_same_key_and_cache_drop_cancel_old_worker() {
    let mesh = fixture(false);
    let mut cache = HopDistanceCache::default();
    let mut jobs = Vec::new();
    let key = HopKey::new(&mesh, &Default::default(), 0, 0.0);
    frame(&mut cache, Some(key), &mesh, &mut jobs);
    let idle = frame(&mut cache, None, &mesh, &mut jobs);
    assert!(!idle.pending());
    assert!(jobs[0].cancel.is_canceled());
    assert!(frame(&mut cache, Some(key), &mesh, &mut jobs).pending());
    jobs.pop().unwrap().finish();
    assert!(frame(&mut cache, Some(key), &mesh, &mut jobs).pending());
    assert_eq!(jobs.len(), 1); // Old identical key is rejected by generation.
    drop(cache);
    assert!(jobs[0].cancel.is_canceled());
}

#[test]
fn disconnected_worker_is_replaced_without_leaving_a_permanent_pending_result() {
    let mesh = fixture(false);
    let key = HopKey::new(&mesh, &Default::default(), 0, 0.0);
    let mut cache = HopDistanceCache::default();
    let mut jobs = Vec::new();
    frame(&mut cache, Some(key), &mesh, &mut jobs);
    jobs.clear();
    assert!(frame(&mut cache, Some(key), &mesh, &mut jobs).pending());
    assert_eq!(jobs.len(), 1);
    complete(&mut cache, key, &mesh, &mut jobs);
}

#[test]
fn production_worker_completes_and_requests_a_repaint() {
    let mesh = fixture(false);
    let key = HopKey::new(&mesh, &Default::default(), 0, 0.0);
    let ctx = egui::Context::default();
    let (repaint_tx, repaint_rx) = mpsc::channel();
    ctx.set_request_repaint_callback(move |_| {
        let _ = repaint_tx.send(());
    });
    // egui coalesces a request with any repaint already queued. Settle its
    // initial frames before checking that a sleeping UI is woken by the worker.
    for _ in 0..10 {
        let _ = ctx.run_test_frame(Default::default(), |_| {});
        if !ctx.has_requested_repaint() {
            break;
        }
    }
    assert!(!ctx.has_requested_repaint());
    while repaint_rx.try_recv().is_ok() {}
    let mut cache = HopDistanceCache::default();
    assert!(cache.frame(Some(key), &mesh, &ctx).pending());
    repaint_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    let ready = cache.frame(Some(key), &mesh, &ctx);
    assert!(!ready.pending());
    assert_eq!(
        ready.result.unwrap().hops,
        HashMap::from([(0, 0), (1, 1), (2, 2), (3, 3)])
    );
}

#[test]
fn completed_hop_maps_survive_view_switches_evict_lru_and_invalidate_on_graph_change() {
    let mut mesh = fixture(false);
    let mut doc = NetworkDocumentState::default();
    let mut cache = HopDistanceCache::default();
    let mut jobs = Vec::new();

    let key0 = HopKey::new(&mesh, &doc, 0, 0.0);
    assert!(frame(&mut cache, Some(key0), &mesh, &mut jobs).pending());
    let first0 = complete(&mut cache, key0, &mesh, &mut jobs);

    // Leaving hop view and returning preserves the completed map.
    let idle = frame(&mut cache, None, &mesh, &mut jobs);
    assert!(!idle.pending());
    let back0 = frame(&mut cache, Some(key0), &mesh, &mut jobs);
    assert!(!back0.pending());
    assert!(jobs.is_empty());
    assert!(Arc::ptr_eq(
        first0.result.as_ref().unwrap(),
        back0.result.as_ref().unwrap()
    ));

    // Touch key0 later via MRU promotion, then insert 18 more sources to verify LRU eviction.
    for source in 1..=MAX_RETAINED_SOURCES as NodeId {
        let k = HopKey::new(&mesh, &doc, source, 0.0);
        assert!(frame(&mut cache, Some(k), &mesh, &mut jobs).pending());
        complete(&mut cache, k, &mesh, &mut jobs);
    }
    assert_eq!(cache.retained.len(), MAX_RETAINED_SOURCES);
    assert!(
        frame(&mut cache, Some(key0), &mesh, &mut jobs).pending(),
        "source 0 must be evicted after 16 distinct sources"
    );
    jobs.clear();

    // Document/topology changes drop all retained hop maps.
    let key1 = HopKey::new(&mesh, &doc, 1, 0.0);
    assert!(!frame(&mut cache, Some(key1), &mesh, &mut jobs).pending());
    assert!(jobs.is_empty());
    doc.changed();
    let key1_new = HopKey::new(&mesh, &doc, 1, 0.0);
    assert!(frame(&mut cache, Some(key1_new), &mesh, &mut jobs).pending());
    assert!(cache.retained.is_empty());
    jobs.clear();
    mesh.add_node(NodeProfile {
        id: 99,
        ..Default::default()
    });
    let key1_topo = HopKey::new(&mesh, &doc, 1, 0.0);
    assert!(frame(&mut cache, Some(key1_topo), &mesh, &mut jobs).pending());
}
