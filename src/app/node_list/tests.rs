use super::*;
use crate::app::test_frame::RunTestFrame;
use crate::graph::models::{DirectedLink, NodeProfile};
use std::cell::Cell;
include!("oracle.rs");

#[test]
fn harmonic_connectivity_orders_chain_centers_before_leaves_and_isolates() {
    let mut mesh = MeshNetwork::new();
    for id in 1..=5 {
        mesh.add_node(NodeProfile {
            id,
            ..Default::default()
        });
    }
    for id in 1..4 {
        for (source_id, target_id) in [(id, id + 1), (id + 1, id)] {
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
    let order = prepare_node_order(
        &mesh,
        NodeSortMode::HarmonicConnectivity,
        0.0,
        |_, _| panic!("connectivity sort must not query terrain"),
        || false,
    )
    .unwrap();
    assert_eq!(order, vec![2, 3, 1, 4, 5]);
    let high_threshold = prepare_node_order(
        &mesh,
        NodeSortMode::HarmonicConnectivity,
        25.0,
        |_, _| panic!("no terrain"),
        || false,
    )
    .unwrap();
    assert_eq!(high_threshold, vec![1, 2, 3, 4, 5]);
}
thread_local! { static COPIES: Cell<usize> = const { Cell::new(0) }; }
pub(super) fn record_profile_input(original: &NodeProfile, copy: &NodeProfile) {
    if std::ptr::eq(original, copy) {
        return;
    }
    assert_eq!(original, copy);
    if !original.name.is_empty() {
        assert_ne!(original.name.as_ptr(), copy.name.as_ptr());
    }
    if !original.shared_risk_groups.is_empty() {
        assert_ne!(
            original.shared_risk_groups.as_ptr(),
            copy.shared_risk_groups.as_ptr()
        );
    }
    COPIES.set(COPIES.get() + 1);
}
fn mesh_fixture() -> MeshNetwork {
    let mut mesh = MeshNetwork::new();
    for (id, name) in [
        (9, "Beta"),
        (2, "alpha"),
        (7, "ALPHA"),
        (4, ""),
        (8, "Åland"),
        (5, "βeta"),
    ] {
        mesh.add_node(NodeProfile {
            id,
            name: name.into(),
            lat: id as f64,
            lon: -(id as f64),
            enabled: id != 2,
            hidden: id == 7,
            shared_risk_groups: vec!["authored nested value".repeat(30)],
            ..Default::default()
        });
    }
    for (source_id, target_id, snr_db) in [
        (9, 2, 10.0),
        (2, 9, 10.0),
        (7, 7, 5.0),
        (9, 2, 10.0),
        (4, 8, f64::INFINITY),
        (5, 8, f64::NAN),
        (8, 5, f64::NEG_INFINITY),
    ] {
        mesh.add_link(DirectedLink {
            source_id,
            target_id,
            snr_db,
            path_loss_db: 100.0,
            rsl_dbm: -90.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
    }
    mesh
}
#[test]
fn original_node_orders_match_for_every_mode_and_threshold() {
    let mesh = mesh_fixture();
    for mode in [
        NodeSortMode::Alphabetical,
        NodeSortMode::GoodLinks,
        NodeSortMode::Elevation,
    ] {
        for threshold in [f64::NEG_INFINITY, 0.0, 5.0, 10.0, f64::INFINITY, f64::NAN] {
            let elevation = |lat: f64, _| {
                [0.0, -0.0, f64::NAN, 12.0, f64::INFINITY, f64::NEG_INFINITY][lat as usize % 6]
            };
            assert_eq!(
                prepare_node_order(&mesh, mode, threshold, elevation, || false).unwrap(),
                original_order(&mesh, mode, threshold, elevation)
            );
        }
    }
}
#[test]
fn preparing_node_order_does_not_deep_clone_profiles() {
    let mesh = mesh_fixture();
    COPIES.set(0);
    for _ in 0..100 {
        let actual =
            prepare_node_order(&mesh, NodeSortMode::Alphabetical, 0.0, |_, _| 0.0, || false)
                .unwrap();
        assert_eq!(
            actual,
            original_order(&mesh, NodeSortMode::Alphabetical, 0.0, |_, _| 0.0)
        );
    }
    println!(
        "PA09 production profile deep copies for 100 preparations: {}",
        COPIES.get()
    );
    assert_eq!(
        COPIES.get(),
        0,
        "node-list preparation deep-copies authored profiles"
    );
}

#[derive(Default, Debug, PartialEq, Eq)]
struct Work {
    nodes: usize,
    links: usize,
    names: usize,
    elevations: usize,
    distances: usize,
}
thread_local! {
    static WORK: std::cell::RefCell<Work> = std::cell::RefCell::default();
    static ORIGINAL_VISITS: Cell<usize> = const { Cell::new(0) };
}
pub(super) fn record_node_visit() {
    WORK.with_borrow_mut(|w| w.nodes += 1);
}
pub(super) fn record_link_visit() {
    WORK.with_borrow_mut(|w| w.links += 1);
}
pub(super) fn record_name_key() {
    WORK.with_borrow_mut(|w| w.names += 1);
}
pub(super) fn record_elevation() {
    WORK.with_borrow_mut(|w| w.elevations += 1);
}
pub(super) fn record_distance() {
    WORK.with_borrow_mut(|w| w.distances += 1);
}
fn take_work() -> Work {
    WORK.with_borrow_mut(std::mem::take)
}
fn row_bits(row: &ExpectedRow) -> (String, bool, u64, u64) {
    (
        row.peer_name.clone(),
        row.is_incoming,
        row.snr_db.to_bits(),
        row.distance_m.to_bits(),
    )
}
fn actual_bits(_mesh: &MeshNetwork, row: &IncidentRow) -> (String, bool, u64, u64) {
    (
        row.peer_name.clone(),
        row.incoming,
        row.snr_db.to_bits(),
        row.distance_m.to_bits(),
    )
}
fn compare_rows(mesh: &MeshNetwork) {
    for mode in [
        LinkSortMode::Snr,
        LinkSortMode::Distance,
        LinkSortMode::Alphabetical,
    ] {
        for threshold in [
            f64::NEG_INFINITY,
            -0.0,
            0.0,
            5.0,
            10.0,
            f64::INFINITY,
            f64::NAN,
        ] {
            let actual = prepare_incident_rows(mesh, mode, threshold, || false).unwrap();
            for node in mesh.nodes() {
                let expected = original_rows(mesh, node, mode, threshold);
                let rows = actual.get(&node.id).map_or(&[][..], Vec::as_slice);
                assert_eq!(
                    rows.iter()
                        .map(|r| actual_bits(mesh, r))
                        .collect::<Vec<_>>(),
                    expected.iter().map(row_bits).collect::<Vec<_>>(),
                    "node {} / {mode:?} / {threshold}",
                    node.id
                );
            }
        }
    }
}
#[test]
fn incident_rows_match_original_names_direction_distance_bits_and_order() {
    let mut mesh = mesh_fixture();
    compare_rows(&mesh);
    // Distance NaNs and signed zeros use the original stable partial comparator.
    for (id, lat, lon) in [(7, f64::NAN, 0.0), (9, -0.0, 0.0), (2, 0.0, -0.0)] {
        let mut node = mesh.get_node(id).unwrap().clone();
        node.lat = lat;
        node.lon = lon;
        mesh.update_node(id, node);
    }
    compare_rows(&mesh);
    assert_eq!(
        prepare_incident_rows(&MeshNetwork::new(), LinkSortMode::Snr, 0.0, || false)
            .unwrap()
            .len(),
        0
    );
}
#[test]
fn randomized_orders_and_rows_match_original_with_stable_name_ties() {
    let mut seed = 918273645u64;
    let mut random = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        seed >> 32
    };
    for _ in 0..20 {
        let mut mesh = MeshNetwork::new();
        for id in (0..24).rev() {
            mesh.add_node(NodeProfile {
                id,
                name: ["tie", "TIE", "ß", "İ", "", "Ω"][random() as usize % 6].into(),
                lat: random() as f64 / u32::MAX as f64 * 60.0,
                lon: random() as f64 / u32::MAX as f64 * 120.0,
                hidden: random().is_multiple_of(2),
                enabled: !random().is_multiple_of(3),
                ..Default::default()
            });
        }
        for _ in 0..80 {
            mesh.add_link(DirectedLink {
                source_id: random() as u32 % 24,
                target_id: random() as u32 % 24,
                snr_db: [
                    -5.0,
                    -0.0,
                    0.0,
                    5.0,
                    10.0,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    f64::NAN,
                ][random() as usize % 8],
                path_loss_db: 0.0,
                rsl_dbm: 0.0,
                receiver_noise: None,
                provenance: Default::default(),
            });
        }
        for mode in [
            NodeSortMode::Alphabetical,
            NodeSortMode::GoodLinks,
            NodeSortMode::Elevation,
        ] {
            let elevation = |lat: f64, _| (lat * 10.0).floor();
            assert_eq!(
                prepare_node_order(&mesh, mode, 0.0, elevation, || false).unwrap(),
                original_order(&mesh, mode, 0.0, elevation)
            );
        }
        compare_rows(&mesh);
    }
}
#[test]
fn incident_work_is_one_link_pass_and_names_are_per_peer_keys() {
    let mesh = mesh_fixture();
    ORIGINAL_VISITS.set(0);
    for node in mesh.nodes() {
        original_rows(&mesh, node, LinkSortMode::Alphabetical, 0.0);
    }
    let old = ORIGINAL_VISITS.get();
    take_work();
    let rows = prepare_incident_rows(&mesh, LinkSortMode::Alphabetical, 0.0, || false).unwrap();
    let work = take_work();
    assert_eq!(old, mesh.nodes().count() * mesh.links().count());
    assert_eq!(work.links, mesh.links().count());
    assert_eq!(work.distances, rows.values().map(Vec::len).sum::<usize>());
    assert!(work.names <= mesh.nodes().count());
    println!(
        "PA09 actual incident scan visits: old={old}, new={}; distance calculations={}, lowercase peer keys={}",
        work.links, work.distances, work.names
    );
    let self_rows = &rows[&7];
    assert_eq!(self_rows.len(), 1);
    assert!(!self_rows[0].incoming);
}
fn terrain() -> (tempfile::TempDir, Arc<TerrainManager>) {
    let directory = tempfile::tempdir().unwrap();
    let manager = Arc::new(TerrainManager::with_config_prepared(
        Some(directory.path().into()),
        crate::engine::terrain::TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            fallback_elevation_m: -17.0,
            ..Default::default()
        },
    ));
    (directory, manager)
}
struct Job {
    key: NodeOrderKey,
    cancel: CancellationToken,
    source: crate::graph::routing::NodeListSource,
    tx: mpsc::Sender<Option<Vec<NodeId>>>,
}
impl Job {
    fn finish(self) {
        let mesh = self.source.into_mesh();
        // Deliberately publish even when canceled, to exercise the generation guard.
        let input = node_inputs(
            &mesh,
            self.key.mode,
            f64::from_bits(self.key.threshold_bits),
            &|| false,
        );
        drop(mesh);
        let result = input.and_then(|input| input.finish(|lat, _| lat, &|| false));
        self.tx.send(result).unwrap();
    }
}
thread_local! { static CACHE_CONTEXT: egui::Context = egui::Context::default(); }
fn held(
    cache: &mut PreparedCache<NodeOrderKey, Vec<NodeId>>,
    key: Option<NodeOrderKey>,
    mesh: &MeshNetwork,
    jobs: &mut Vec<Job>,
) -> Option<Arc<Vec<NodeId>>> {
    CACHE_CONTEXT.with(|ctx| {
        cache.update_with(key, ctx, |key, cancel| {
            let (tx, rx) = mpsc::channel();
            jobs.push(Job {
                key,
                cancel,
                source: mesh.node_list_source(),
                tx,
            });
            rx
        })
    })
}
fn after_retirement(
    cache: &mut PreparedCache<NodeOrderKey, Vec<NodeId>>,
    key: Option<NodeOrderKey>,
    mesh: &MeshNetwork,
    jobs: &mut Vec<Job>,
) -> Option<Arc<Vec<NodeId>>> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let result = held(cache, key.clone(), mesh, jobs);
        if cache.pending.as_ref().is_none_or(|job| job.key.is_some()) {
            return result;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "retirement must finish after frame references release"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
fn warm_cache_reuses_ids_without_profile_copies_scans_keys_or_queries() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_dir, terrain) = terrain();
    let mesh = mesh_fixture();
    let document = NetworkDocumentState::default();
    let key = NodeOrderKey::new(&mesh, &document, NodeSortMode::Alphabetical, 0.0, &terrain);
    let mut cache = PreparedCache::default();
    let mut jobs = Vec::new();
    assert!(held(&mut cache, Some(key.clone()), &mesh, &mut jobs).is_none());
    take_work();
    COPIES.set(0);
    jobs.pop().unwrap().finish();
    let cold = take_work();
    let ready = held(&mut cache, Some(key.clone()), &mesh, &mut jobs).unwrap();
    assert_eq!(
        *ready,
        original_order(&mesh, NodeSortMode::Alphabetical, 0.0, |_, _| 0.0)
    );
    assert_eq!(cold.nodes, mesh.nodes().count());
    assert_eq!(cold.names, mesh.nodes().count());
    assert_eq!(COPIES.get(), 0);
    take_work();
    for _ in 0..1000 {
        let frame = held(&mut cache, Some(key.clone()), &mesh, &mut jobs).unwrap();
        assert!(Arc::ptr_eq(&ready, &frame));
    }
    assert!(jobs.is_empty());
    assert_eq!(take_work(), Work::default());
    assert_eq!(
        mesh.node_list_storage_probe().0,
        1,
        "ready rows must not pin a graph"
    );
    println!(
        "PA09 1000 warm frames: zero captures, profile copies, scans, name keys or elevation queries; identical result Arc"
    );
}
#[test]
fn equal_count_replacements_mutations_document_sort_threshold_and_terrain_keys_refresh() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_dir, terrain) = terrain();
    let mut mesh = mesh_fixture();
    let mut document = NetworkDocumentState::default();
    let key = |mesh: &MeshNetwork,
               document: &NetworkDocumentState,
               mode,
               threshold,
               terrain: &Arc<TerrainManager>| {
        NodeOrderKey::new(mesh, document, mode, threshold, terrain)
    };
    let alpha = key(&mesh, &document, NodeSortMode::Alphabetical, 0.0, &terrain);
    assert_ne!(
        alpha,
        key(
            &mesh_fixture(),
            &document,
            NodeSortMode::Alphabetical,
            0.0,
            &terrain
        ),
        "equal-count same-revision new graph must differ"
    );
    assert_eq!(
        alpha,
        key(&mesh, &document, NodeSortMode::Alphabetical, 12.0, &terrain)
    );
    let mut profile = mesh.get_node(9).unwrap().clone();
    profile.name = "first".into();
    profile.lat += 1.0;
    profile.hidden = !profile.hidden;
    profile.enabled = !profile.enabled;
    mesh.update_node(9, profile);
    assert_ne!(
        alpha,
        key(&mesh, &document, NodeSortMode::Alphabetical, 0.0, &terrain)
    );
    let previous = key(&mesh, &document, NodeSortMode::GoodLinks, 0.0, &terrain);
    let links: Vec<_> = mesh.links().cloned().collect();
    let count = links.len();
    mesh.clear_links();
    for mut link in links {
        link.target_id = 9;
        link.snr_db = 42.0;
        mesh.add_link(link);
    }
    assert_eq!(
        mesh.links().count(),
        count,
        "replacement must retain the original link count"
    );
    assert_ne!(
        previous,
        key(&mesh, &document, NodeSortMode::GoodLinks, 0.0, &terrain)
    );
    assert_ne!(
        key(&mesh, &document, NodeSortMode::GoodLinks, 0.0, &terrain),
        key(&mesh, &document, NodeSortMode::GoodLinks, 5.0, &terrain)
    );
    let previous = key(&mesh, &document, NodeSortMode::Alphabetical, 0.0, &terrain);
    document.epoch += 1;
    assert_ne!(
        previous,
        key(&mesh, &document, NodeSortMode::Alphabetical, 0.0, &terrain)
    );
    let previous = key(&mesh, &document, NodeSortMode::Alphabetical, 0.0, &terrain);
    document.revision += 1;
    assert_ne!(
        previous,
        key(&mesh, &document, NodeSortMode::Alphabetical, 0.0, &terrain)
    );
    let elev = key(&mesh, &document, NodeSortMode::Elevation, 0.0, &terrain);
    let (_otherdir, other) = self::terrain();
    assert_ne!(
        elev,
        key(&mesh, &document, NodeSortMode::Elevation, 0.0, &other)
    );
    let alpha = key(&mesh, &document, NodeSortMode::Alphabetical, 0.0, &terrain);
    let mut config = terrain.config();
    config.fallback_elevation_m = 100.0;
    terrain.update_config(config);
    assert_ne!(
        elev,
        key(&mesh, &document, NodeSortMode::Elevation, 0.0, &terrain)
    );
    assert_eq!(
        alpha,
        key(&mesh, &document, NodeSortMode::Alphabetical, 0.0, &terrain)
    );
}
#[test]
fn supersession_deactivation_reactivation_and_drop_remain_bounded_and_reject_stale_rows() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_dir, terrain) = terrain();
    let mesh = mesh_fixture();
    let document = NetworkDocumentState::default();
    let initial = NodeOrderKey::new(&mesh, &document, NodeSortMode::Alphabetical, 0.0, &terrain);
    let mut key = initial.clone();
    let mut cache = PreparedCache::default();
    let mut jobs = Vec::new();
    assert!(held(&mut cache, Some(key.clone()), &mesh, &mut jobs).is_none());
    for revision in 1..1001 {
        key.graph.document_revision = revision;
        assert!(held(&mut cache, Some(key.clone()), &mesh, &mut jobs).is_none());
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].cancel.is_canceled());
    }
    jobs.pop().unwrap().finish();
    assert!(after_retirement(&mut cache, Some(key.clone()), &mesh, &mut jobs).is_none());
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].key, key);
    jobs.pop().unwrap().finish();
    assert!(held(&mut cache, Some(key.clone()), &mesh, &mut jobs).is_some());
    assert!(after_retirement(&mut cache, Some(initial.clone()), &mesh, &mut jobs).is_none());
    assert!(held(&mut cache, None, &mesh, &mut jobs).is_none());
    assert!(jobs[0].cancel.is_canceled());
    assert!(held(&mut cache, Some(initial.clone()), &mesh, &mut jobs).is_none());
    jobs.pop().unwrap().finish();
    assert!(after_retirement(&mut cache, Some(initial), &mesh, &mut jobs).is_none());
    drop(cache);
    assert!(jobs[0].cancel.is_canceled());
}
#[test]
fn canceled_capture_and_terrain_samples_stop_without_partial_publication() {
    let mesh = mesh_fixture();
    let calls = Cell::new(0usize);
    assert!(
        node_inputs(&mesh, NodeSortMode::Alphabetical, 0.0, &|| {
            calls.set(calls.get() + 1);
            calls.get() == 3
        })
        .is_none()
    );
    let input = node_inputs(&mesh, NodeSortMode::Elevation, 0.0, &|| false).unwrap();
    let samples = std::sync::atomic::AtomicI32::new(0);
    assert!(
        input
            .finish(
                |_, _| {
                    samples.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    0.0
                },
                &|| samples.load(std::sync::atomic::Ordering::Relaxed) == 2
            )
            .is_none()
    );
    assert_eq!(samples.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert!(incident_inputs(&mesh, LinkSortMode::Snr, 0.0, &|| true).is_none());
    assert!(
        incident_inputs(&mesh, LinkSortMode::Snr, 0.0, &|| false)
            .unwrap()
            .finish(&|| true)
            .is_none()
    );
}

fn settled_context() -> (egui::Context, mpsc::Receiver<()>) {
    let ctx = egui::Context::default();
    let (tx, rx) = mpsc::channel();
    ctx.set_request_repaint_callback(move |_| {
        let _ = tx.send(());
    });
    settle(&ctx, &rx);
    (ctx, rx)
}
fn settle(ctx: &egui::Context, rx: &mpsc::Receiver<()>) {
    for _ in 0..10 {
        let _ = ctx.run_test_frame(Default::default(), |_| {});
        if !ctx.has_requested_repaint() {
            break;
        }
    }
    assert!(!ctx.has_requested_repaint());
    while rx.try_recv().is_ok() {}
}
#[test]
fn real_order_and_incident_workers_request_repaint_and_publish_current_rows() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_dir, terrain) = terrain();
    let mesh = mesh_fixture();
    let document = NetworkDocumentState::default();
    let (ctx, wake) = settled_context();
    let mut cache = NodeRows::default();
    let key = NodeOrderKey::new(&mesh, &document, NodeSortMode::Alphabetical, 0.0, &terrain);
    assert!(
        cache
            .order
            .frame(Some(key.clone()), &mesh, &terrain, &ctx)
            .is_none()
    );
    wake.recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    let ready = cache.order.frame(Some(key), &mesh, &terrain, &ctx).unwrap();
    assert_eq!(
        *ready,
        original_order(&mesh, NodeSortMode::Alphabetical, 0.0, |_, _| 0.0)
    );
    settle(&ctx, &wake);
    let key = IncidentKey::new(&mesh, &document, LinkSortMode::Alphabetical, 0.0);
    assert!(cache.links.frame(Some(key.clone()), &mesh, &ctx).is_none());
    wake.recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    let ready = cache.links.frame(Some(key.clone()), &mesh, &ctx).unwrap();
    // Single/multiple selection changes need no new capture: each current ID
    // addresses the same completed all-owner index. No stale target is stored.
    for selected in [vec![9], vec![7, 2, 9], vec![1000]] {
        let frame = cache.links.frame(Some(key.clone()), &mesh, &ctx).unwrap();
        assert!(Arc::ptr_eq(&ready, &frame));
        for id in selected {
            if let Some(node) = mesh.get_node(id) {
                assert_eq!(
                    frame
                        .get(&id)
                        .map_or(&[][..], Vec::as_slice)
                        .iter()
                        .map(|r| actual_bits(&mesh, r))
                        .collect::<Vec<_>>(),
                    original_rows(&mesh, node, LinkSortMode::Alphabetical, 0.0)
                        .iter()
                        .map(row_bits)
                        .collect::<Vec<_>>()
                );
            } else {
                assert!(frame.get(&id).is_none());
            }
        }
    }
    assert_eq!(mesh.node_list_storage_probe().0, 1);
    assert!(cache.links.frame(None, &mesh, &ctx).is_none());
    assert!(cache.links.ready.is_none());
}
fn local_fixture(root: &std::path::Path, pixels: &[f32]) -> Arc<TerrainManager> {
    use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
    use tiff::tags::Tag;
    let path = root.join("survey.tif");
    let mut encoder = TiffEncoder::new(std::fs::File::create(&path).unwrap()).unwrap();
    let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
    image
        .encoder()
        .write_tag(Tag::ModelPixelScaleTag, &[0.1, 0.1, 0.0][..])
        .unwrap();
    image
        .encoder()
        .write_tag(
            Tag::ModelTiepointTag,
            &[0.0, 0.0, 0.0, -123.0, 48.0, 0.0][..],
        )
        .unwrap();
    image
        .encoder()
        .write_tag(
            Tag::GeoKeyDirectoryTag,
            &[
                1u16, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326,
            ][..],
        )
        .unwrap();
    image.write_data(pixels).unwrap();
    drop(encoder);
    let raster = crate::engine::local_raster::import(
        &path,
        root,
        crate::engine::local_raster::RasterRole::BareEarthDem,
        "metres",
        "test datum",
        &Default::default(),
    )
    .unwrap();
    Arc::new(TerrainManager::with_config_prepared(
        Some(root.into()),
        crate::engine::terrain::TerrainManagerConfig {
            local_dem_sources: vec![raster.source],
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            fallback_elevation_m: -17.0,
            ..Default::default()
        },
    ))
}
fn local_mesh() -> MeshNetwork {
    let mut mesh = MeshNetwork::new();
    for (id, lat, lon) in [
        (0, 47.95, -122.95),
        (1, 47.85, -122.85),
        (2, 0.0, 0.0),
        (3, 1.0, 1.0),
    ] {
        mesh.add_node(NodeProfile {
            id,
            name: format!("authored-{id}"),
            lat,
            lon,
            shared_risk_groups: vec!["large authored metadata".repeat(100)],
            ..Default::default()
        });
    }
    for (source_id, target_id) in [(0, 1), (1, 0), (3, 0)] {
        mesh.add_link(DirectedLink {
            source_id,
            target_id,
            snr_db: 10.0,
            path_loss_db: 0.0,
            rsl_dbm: 0.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
    }
    // Keep edge storage capacity for a realistic subsequent streamed append.
    mesh.remove_links_for_node(3);
    mesh
}
fn real_elevation_order(mesh: &MeshNetwork, terrain: &Arc<TerrainManager>) -> Vec<NodeId> {
    let key = NodeOrderKey::new(
        mesh,
        &Default::default(),
        NodeSortMode::Elevation,
        0.0,
        terrain,
    );
    let source = mesh.node_list_source();
    let manager = terrain.clone();
    spawn_order(
        source,
        key,
        CancellationToken::new(),
        egui::Context::default(),
        move |lat, lon| manager.get_elevation_cached_only(lat, lon),
    )
    .recv_timeout(std::time::Duration::from_secs(10))
    .unwrap()
    .unwrap()
}
#[test]
fn actual_cached_terrain_arrival_config_and_root_changes_refresh_elevation_order() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let terrain = local_fixture(root.path(), &[120.0, 140.0, 160.0, 180.0]);
    let mesh = local_mesh();
    let document = NetworkDocumentState::default();
    let before = NodeOrderKey::new(&mesh, &document, NodeSortMode::Elevation, 0.0, &terrain);
    assert_eq!(real_elevation_order(&mesh, &terrain), vec![0, 1, 2, 3]);
    assert!(
        terrain
            .restore_local_sources(&Default::default())
            .is_empty()
    );
    let loaded = NodeOrderKey::new(&mesh, &document, NodeSortMode::Elevation, 0.0, &terrain);
    assert_ne!(before, loaded);
    assert_eq!(
        terrain.get_elevation_cached_only(47.95, -122.95).to_bits(),
        120.0f64.to_bits()
    );
    assert_eq!(
        terrain.get_elevation_cached_only(47.85, -122.85).to_bits(),
        180.0f64.to_bits()
    );
    assert_eq!(real_elevation_order(&mesh, &terrain), vec![1, 0, 2, 3]);
    let mut config = terrain.config();
    config.fallback_elevation_m = 200.0;
    terrain.update_config(config);
    let changed = NodeOrderKey::new(&mesh, &document, NodeSortMode::Elevation, 0.0, &terrain);
    assert_ne!(loaded, changed);
    assert_eq!(real_elevation_order(&mesh, &terrain), vec![2, 3, 1, 0]);
    let other_root = tempfile::tempdir().unwrap();
    let other = local_fixture(other_root.path(), &[180.0, 160.0, 140.0, 120.0]);
    assert!(other.restore_local_sources(&Default::default()).is_empty());
    assert_ne!(
        loaded,
        NodeOrderKey::new(&mesh, &document, NodeSortMode::Elevation, 0.0, &other)
    );
    assert_eq!(real_elevation_order(&mesh, &other), vec![0, 1, 2, 3]);
    assert_eq!(Arc::strong_count(&terrain), 1);
    assert_eq!(Arc::strong_count(&other), 1);
}
#[test]
fn graph_is_released_before_real_terrain_phase_so_mutations_do_not_copy_its_storage() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let terrain = local_fixture(root.path(), &[120.0, 140.0, 160.0, 180.0]);
    assert!(
        terrain
            .restore_local_sources(&Default::default())
            .is_empty()
    );
    let mut mesh = local_mesh();
    let document = NetworkDocumentState::default();
    let key = NodeOrderKey::new(&mesh, &document, NodeSortMode::Elevation, 0.0, &terrain);
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let first = Cell::new(true);
    let manager = terrain.clone();
    let ui_thread = std::thread::current().id();
    let samples = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = samples.clone();
    let (ctx, wake) = settled_context();
    let mut cache = PreparedCache::default();
    assert!(
        cache
            .update_with(Some(key), &ctx, |key, cancel| spawn_order(
                mesh.node_list_source(),
                key,
                cancel,
                ctx.clone(),
                move |lat, lon| {
                    assert_ne!(std::thread::current().id(), ui_thread);
                    if first.replace(false) {
                        entered_tx.send(()).unwrap();
                        resume_rx
                            .recv_timeout(std::time::Duration::from_secs(10))
                            .unwrap();
                    }
                    let z = manager.get_elevation_cached_only(lat, lon);
                    recorded.lock().unwrap().push(z.to_bits());
                    z
                }
            ))
            .is_none()
    );
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    let before = mesh.node_list_storage_probe();
    assert_eq!(
        before.0, 1,
        "terrain phase must hold no strong graph snapshot"
    );
    let mut node = mesh.get_node(0).unwrap().clone();
    node.name = "renamed during terrain work".into();
    node.lat = 47.85;
    node.lon = -122.85;
    mesh.update_node(0, node);
    mesh.add_link(DirectedLink {
        source_id: 0,
        target_id: 2,
        snr_db: 7.0,
        path_loss_db: 0.0,
        rsl_dbm: 0.0,
        receiver_noise: None,
        provenance: Default::default(),
    });
    let after = mesh.node_list_storage_probe();
    assert_eq!(
        before, after,
        "rename/move and capacity-preserving streamed link append must retain node/edge allocations"
    );
    resume_tx.send(()).unwrap();
    wake.recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    assert_eq!(
        *samples.lock().unwrap(),
        [120.0f64, 180.0, -17.0, -17.0].map(f64::to_bits)
    );
    settle(&ctx, &wake);
    let latest = NodeOrderKey::new(&mesh, &document, NodeSortMode::Elevation, 0.0, &terrain);
    assert!(
        cache
            .frame(Some(latest.clone()), &mesh, &terrain, &ctx)
            .is_none(),
        "old-source rows must not display after rename/move/link replacement"
    );
    wake.recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    settle(&ctx, &wake);
    assert!(
        cache
            .frame(Some(latest.clone()), &mesh, &terrain, &ctx)
            .is_none(),
        "retirement completes before capturing the replacement source"
    );
    wake.recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    assert_eq!(
        *cache.frame(Some(latest), &mesh, &terrain, &ctx).unwrap(),
        vec![0, 1, 2, 3]
    );
    println!(
        "PA09 real terrain phase: 1 live graph owner; rename/move and streamed link append retain both graph storage allocations; obsolete rows rejected"
    );
}

struct DropProbe {
    ui: std::thread::ThreadId,
    dropped: mpsc::Sender<std::thread::ThreadId>,
}
impl Drop for DropProbe {
    fn drop(&mut self) {
        assert_ne!(
            std::thread::current().id(),
            self.ui,
            "row disposal must not run on the UI thread"
        );
        let _ = self.dropped.send(std::thread::current().id());
    }
}
#[test]
fn row_retirement_uses_one_slot_waits_for_frame_references_and_discards_stale_payloads_off_ui() {
    let (ctx, wake) = settled_context();
    let mut cache: PreparedCache<u64, DropProbe> = PreparedCache::default();
    let (tx, rx) = mpsc::channel();
    let (drop_tx, drop_rx) = mpsc::channel();
    let ui = std::thread::current().id();
    assert!(cache.update_with(Some(1), &ctx, |_, _| rx).is_none());
    tx.send(Some(DropProbe {
        ui,
        dropped: drop_tx.clone(),
    }))
    .unwrap();
    let frame = cache
        .update_with(Some(1), &ctx, |_, _| panic!("warm hit must not launch"))
        .unwrap();
    for revision in 2..1002 {
        assert!(
            cache
                .update_with(Some(revision), &ctx, |_, _| panic!(
                    "retirement slot must block additional captures"
                ))
                .is_none()
        );
        assert!(cache.pending.as_ref().unwrap().key.is_none());
    }
    assert!(
        drop_rx.try_recv().is_err(),
        "live frame must retain its rows"
    );
    drop(frame);
    drop_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    wake.recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    settle(&ctx, &wake);
    let (tx, rx) = mpsc::channel();
    assert!(
        cache
            .update_with(Some(1001), &ctx, |key, _| {
                assert_eq!(key, 1001);
                rx
            })
            .is_none()
    );
    tx.send(Some(DropProbe {
        ui,
        dropped: drop_tx,
    }))
    .unwrap();
    assert!(
        cache
            .update_with(None, &ctx, |_, _| panic!("inactive cache must not capture"))
            .is_none()
    );
    drop_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    println!(
        "PA09 retirement: 1000 superseding requests, one disposal slot, zero overlapping source captures; current/stale row destruction off UI"
    );
}
#[test]
fn dropping_cache_cancels_worker_and_disposes_queued_payload_off_ui() {
    let ctx = egui::Context::default();
    let mut cache: PreparedCache<u64, DropProbe> = PreparedCache::default();
    let (tx, rx) = mpsc::channel();
    let (drop_tx, drop_rx) = mpsc::channel();
    let mut token = None;
    cache.update_with(Some(1), &ctx, |_, cancel| {
        token = Some(cancel);
        rx
    });
    tx.send(Some(DropProbe {
        ui: std::thread::current().id(),
        dropped: drop_tx,
    }))
    .unwrap();
    drop(cache);
    assert!(token.unwrap().is_canceled());
    drop_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
}
#[test]
fn large_local_import_work_and_completed_rows_match_without_capping_inputs() {
    assert_eq!(
        std::mem::size_of::<IncidentRow>(),
        std::mem::size_of::<ExpectedRow>(),
        "retain the original stable-sort record layout class for nonfinite distances"
    );
    let mut mesh = MeshNetwork::new();
    for id in 0..2048u32 {
        mesh.add_node(NodeProfile {
            id,
            name: format!("Site {}", 2048 - id),
            lat: 30.0 + f64::from(id % 100) * 0.01,
            lon: -100.0 + f64::from(id / 100) * 0.01,
            shared_risk_groups: vec!["authored data".repeat(32)],
            ..Default::default()
        });
    }
    for i in 0..8192u32 {
        mesh.add_link(DirectedLink {
            source_id: i % 2048,
            target_id: (i * 31 + 1) % 2048,
            snr_db: f64::from(i % 17),
            path_loss_db: 0.0,
            rsl_dbm: 0.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
    }
    take_work();
    COPIES.set(0);
    let order =
        prepare_node_order(&mesh, NodeSortMode::Alphabetical, 0.0, |_, _| 0.0, || false).unwrap();
    assert_eq!(
        order,
        original_order(&mesh, NodeSortMode::Alphabetical, 0.0, |_, _| 0.0)
    );
    let node_work = take_work();
    assert_eq!(node_work.nodes, 2048);
    assert_eq!(node_work.names, 2048);
    assert_eq!(COPIES.get(), 0);
    let rows = prepare_incident_rows(&mesh, LinkSortMode::Distance, 0.0, || false).unwrap();
    let work = take_work();
    assert_eq!(work.links, 8192);
    assert_eq!(rows.len(), 2048);
    assert_eq!(work.distances, 16384);
    ORIGINAL_VISITS.set(0);
    let mut old_rows = 0;
    for node in mesh.nodes().take(128) {
        let expected = original_rows(&mesh, node, LinkSortMode::Distance, 0.0);
        old_rows += expected.len();
        assert_eq!(
            rows[&node.id]
                .iter()
                .map(|r| actual_bits(&mesh, r))
                .collect::<Vec<_>>(),
            expected.iter().map(row_bits).collect::<Vec<_>>()
        );
    }
    assert_eq!(ORIGINAL_VISITS.get(), 128 * 8192);
    println!(
        "PA09 large local mesh: 2048 borrowed nodes/keys, zero profile copies; 8192 edges indexed once, 16384 cold all-owner distances/rows. Original 128 selected captions scan {} edges and prepare {old_rows} rows; all-owner cold preparation intentionally retains extra rows to make later selection changes warm.",
        ORIGINAL_VISITS.get()
    );
}

#[test]
fn incident_keys_track_equal_count_payload_sort_and_threshold_changes_and_odd_terrain_waits() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_dir, terrain) = terrain();
    let mut mesh = mesh_fixture();
    let document = NetworkDocumentState::default();
    let key = IncidentKey::new(&mesh, &document, LinkSortMode::Snr, 0.0);
    assert_ne!(
        key,
        IncidentKey::new(&mesh, &document, LinkSortMode::Distance, 0.0)
    );
    assert_ne!(
        key,
        IncidentKey::new(&mesh, &document, LinkSortMode::Snr, 5.0)
    );
    assert_ne!(
        key,
        IncidentKey::new(&mesh_fixture(), &document, LinkSortMode::Snr, 0.0)
    );
    let mut links: Vec<_> = mesh.links().cloned().collect();
    let count = links.len();
    links[0].snr_db = 123.0;
    mesh.clear_links();
    for link in links {
        mesh.add_link(link);
    }
    assert_eq!(mesh.links().count(), count);
    assert_ne!(
        key,
        IncidentKey::new(&mesh, &document, LinkSortMode::Snr, 0.0)
    );
    compare_rows(&mesh);
    let mut odd = NodeOrderKey::new(&mesh, &document, NodeSortMode::Elevation, 0.0, &terrain);
    odd.terrain.as_mut().unwrap().configuration |= 1;
    let ctx = egui::Context::default();
    let mut cache: PreparedCache<NodeOrderKey, Vec<NodeId>> = PreparedCache::default();
    assert!(cache.frame(Some(odd), &mesh, &terrain, &ctx).is_none());
    assert!(
        cache.pending.is_none(),
        "unstable terrain configuration must not launch or display a result"
    );
}

#[test]
fn harmonic_sort_releases_the_network_capture_before_running_bfs() {
    let mesh = mesh_fixture();
    let original = mesh.node_list_storage_probe();
    let snapshot = mesh.node_list_source().into_mesh();
    let input = node_inputs(&snapshot, NodeSortMode::HarmonicConnectivity, 0.0, &|| {
        false
    })
    .unwrap();
    drop(snapshot);
    assert_eq!(mesh.node_list_storage_probe(), original);
    assert!(
        input
            .finish(|_, _| panic!("no terrain"), &|| false)
            .is_some()
    );
}

#[test]
fn group_filter_scopes_node_order_on_worker() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_dir, terrain) = terrain();
    let mut mesh = MeshNetwork::new();
    mesh.add_node(NodeProfile {
        id: 1,
        name: "Alpha".into(),
        groups: vec!["backbone".into()],
        ..Default::default()
    });
    mesh.add_node(NodeProfile {
        id: 2,
        name: "Bravo".into(),
        groups: vec!["north".into(), "backbone".into()],
        ..Default::default()
    });
    mesh.add_node(NodeProfile {
        id: 3,
        name: "Charlie".into(),
        ..Default::default()
    });

    let run_filter = |filter: crate::app::NodeGroupFilter| -> Vec<NodeId> {
        let key = NodeOrderKey::new(
            &mesh,
            &Default::default(),
            NodeSortMode::Alphabetical,
            0.0,
            &terrain,
        )
        .with_group_filter(filter);
        spawn_order(
            mesh.node_list_source(),
            key,
            CancellationToken::new(),
            egui::Context::default(),
            |_, _| 0.0,
        )
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap()
        .unwrap()
    };

    assert_eq!(run_filter(crate::app::NodeGroupFilter::All), vec![1, 2, 3]);
    assert_eq!(run_filter(crate::app::NodeGroupFilter::Ungrouped), vec![3]);
    assert_eq!(
        run_filter(crate::app::NodeGroupFilter::Group("backbone".into())),
        vec![1, 2]
    );
    assert_eq!(
        run_filter(crate::app::NodeGroupFilter::Group("north".into())),
        vec![2]
    );
}

#[test]
fn link_recompute_keeps_previous_order_on_screen_until_rebuilt() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let (_dir, terrain) = terrain();
    let mut mesh = mesh_fixture();
    let document = NetworkDocumentState::default();
    let (ctx, wake) = settled_context();
    let mut cache = NodeRows::default();
    let key = |mesh: &MeshNetwork, mode| NodeOrderKey::new(mesh, &document, mode, 0.0, &terrain);

    assert!(
        cache
            .order
            .frame(
                Some(key(&mesh, NodeSortMode::Alphabetical)),
                &mesh,
                &terrain,
                &ctx
            )
            .is_none()
    );
    wake.recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    let first = cache
        .order
        .frame(
            Some(key(&mesh, NodeSortMode::Alphabetical)),
            &mesh,
            &terrain,
            &ctx,
        )
        .unwrap();

    // A link recompute bumps the topology revision, so the key changes. The
    // list must keep its rows (and scroll offset) while the worker rebuilds.
    let before = mesh.topology_revision();
    mesh.clear_links();
    mesh.add_link(DirectedLink {
        source_id: 1,
        target_id: 2,
        snr_db: 20.0,
        path_loss_db: 100.0,
        rsl_dbm: -80.0,
        receiver_noise: None,
        provenance: Default::default(),
    });
    assert_ne!(mesh.topology_revision(), before);
    let during = cache
        .order
        .frame(
            Some(key(&mesh, NodeSortMode::Alphabetical)),
            &mesh,
            &terrain,
            &ctx,
        )
        .expect("previous order stays visible while the new one is built");
    assert!(Arc::ptr_eq(&first, &during));

    // A different sort mode is not a stand-in for the old order.
    assert!(
        cache
            .order
            .frame(
                Some(key(&mesh, NodeSortMode::Elevation)),
                &mesh,
                &terrain,
                &ctx
            )
            .is_none()
    );

    // Once the rebuild lands, the fresh order replaces the stale one.
    let mut fresh = None;
    for _ in 0..200 {
        let _ = wake.recv_timeout(std::time::Duration::from_millis(50));
        fresh = cache.order.frame(
            Some(key(&mesh, NodeSortMode::Elevation)),
            &mesh,
            &terrain,
            &ctx,
        );
        if fresh.is_some() {
            break;
        }
    }
    assert!(fresh.is_some_and(|fresh| !Arc::ptr_eq(&first, &fresh)));
    assert!(cache.order.stale.is_none());
}
