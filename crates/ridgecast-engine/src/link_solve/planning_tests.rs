use super::*;
use crate::calc_phases::CalcPhase;
use crate::engine::terrain::TerrainManagerConfig;
use std::sync::atomic::Ordering;

#[test]
#[ignore = "manual local-data qualification; requires RIDGECAST_LINK_PROBE_NETWORK and RIDGECAST_LINK_PROBE_CACHE"]
fn bounded_real_network_subset_finishes_with_cached_terrain() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let network =
        std::env::var_os("RIDGECAST_LINK_PROBE_NETWORK").expect("set a saved network path");
    let cache = std::path::PathBuf::from(
        std::env::var_os("RIDGECAST_LINK_PROBE_CACHE").expect("set a populated cache root"),
    );
    let state: crate::graph::routing::MeshState =
        serde_yaml::from_slice(&std::fs::read(network).unwrap()).unwrap();
    let mesh = crate::graph::routing::MeshNetwork::from_state(state);
    let nodes: Vec<_> = mesh
        .nodes()
        .filter(|node| node.enabled)
        .filter_map(|node| mesh.resolve_node(node.id))
        .take(6)
        .collect();
    assert_eq!(
        nodes.len(),
        6,
        "use a network with at least six enabled radios"
    );
    let mut config: TerrainManagerConfig =
        serde_json::from_slice(&std::fs::read("terrain_config.json").unwrap()).unwrap();
    config.downloads_offline = true;
    config.tile_cache_auto = Some(false);
    config.tile_cache_budget_mb = 8192;
    let terrain = Arc::new(TerrainManager::with_config_prepared(
        Some(cache.clone()),
        config,
    ));
    let root = tempfile::tempdir().unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let (stop_timer, timer) = std::sync::mpsc::channel();
    let timer_cancel = cancel.clone();
    let deadline = std::thread::spawn(move || {
        if timer
            .recv_timeout(std::time::Duration::from_secs(180))
            .is_err()
        {
            timer_cancel.store(true, Ordering::Release);
        }
    });
    let (sender, receiver) = std::sync::mpsc::channel();
    let start = std::time::Instant::now();
    let before = crate::engine::terrain::fetcher_disk_decode_totals();
    LinkSolve {
        cache: Some(Arc::new(crate::engine::link_cache::LinkCache::new(
            root.path(),
        ))),
        nodes,
        target: None,
        frequency_mhz: mesh.frequency_mhz,
        snr_marginal_db: mesh.config.snr_color_marginal,
        ambient_noise: mesh.config.ambient_noise.clone(),
        propagation: Default::default(),
        land_cover_config: LandCoverConfig::default(),
        terrain: terrain.clone(),
        land_cover: Arc::new(LandCoverManager::new(Some(cache.join("landcover")))),
        // Bound this qualification to existing terrain/land cover; population
        // qualification is separate and no source is acquired by this probe.
        population: Arc::new(PopulationManager::with_sources(
            Some(root.path().join("population")),
            Vec::new(),
        )),
        lidar_storage: Default::default(),
        population_data_revision: 0,
        propagation_status: "bounded cached-data network probe".into(),
        cancel: Some(cancel.clone()),
        saved_links: None,
    }
    .run(sender, Wake::noop());
    let _ = stop_timer.send(());
    deadline.join().unwrap();
    let after = crate::engine::terrain::fetcher_disk_decode_totals();
    let messages: Vec<_> = receiver.try_iter().collect();
    let finished = messages
        .iter()
        .any(|message| matches!(message, CalcMessage::Finished));
    let links: usize = messages
        .iter()
        .map(|message| match message {
            CalcMessage::PartialResult(links) => links.len(),
            _ => 0,
        })
        .sum();
    println!(
        "{}",
        serde_json::json!({
            "probe": "six_enabled_nodes_offline", "seconds": start.elapsed().as_secs_f64(),
            "finished": finished, "links": links,
            "terrain_decodes": after.0.saturating_sub(before.0),
            "terrain_decode_ms": after.1.saturating_sub(before.1),
            "retained_terrain_bytes": terrain.tile_cache_bytes(),
        })
    );
    assert!(
        finished && !cancel.load(Ordering::Relaxed),
        "bounded real-data solve did not finish in 180 seconds"
    );
}

#[test]
fn disabled_surface_planning_reaches_the_solver_without_decoding_terrain() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let terrain_root = root.path().join("terrain");
    std::fs::create_dir_all(terrain_root.join("3dep13")).unwrap();
    let file = std::fs::File::create(terrain_root.join("3dep13/USGS_13_n48w123.tif")).unwrap();
    let mut encoder = tiff::encoder::TiffEncoder::new(file).unwrap();
    let mut image = encoder
        .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
        .unwrap();
    image
        .encoder()
        .write_tag(tiff::tags::Tag::ModelPixelScaleTag, &[0.5, 0.5, 0.0][..])
        .unwrap();
    image
        .encoder()
        .write_tag(
            tiff::tags::Tag::ModelTiepointTag,
            &[0.0, 0.0, 0.0, -123.0, 48.0, 0.0][..],
        )
        .unwrap();
    image.write_data(&[100.0; 4]).unwrap();
    drop(encoder);
    let terrain = Arc::new(TerrainManager::with_config_prepared(
        Some(terrain_root),
        TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: true,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            ..Default::default()
        },
    ));
    let mut a = crate::graph::models::NodeProfile::default().resolve(None);
    a.id = 1;
    a.lat = 47.5;
    a.lon = -122.5;
    a.node_type = crate::graph::models::NodeType::Repeater;
    let mut b = a.clone();
    b.id = 2;
    b.lon += 0.001;
    let cancel = Arc::new(AtomicBool::new(false));
    let observed_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
    let (tx, rx) = std::sync::mpsc::channel();
    let rx = Mutex::new(rx);
    let messages = Arc::new(Mutex::new(Vec::new()));
    let wake = {
        let terrain = terrain.clone();
        let cancel = cancel.clone();
        let observed_bytes = observed_bytes.clone();
        let messages = messages.clone();
        Wake::new(move || {
            for message in rx.lock().unwrap().try_iter() {
                if matches!(&message, CalcMessage::Progress(_, _, status) if status == "Preparing link terrain profiles...")
                {
                    observed_bytes.store(terrain.tile_cache_bytes(), Ordering::Relaxed);
                    cancel.store(true, Ordering::Release);
                }
                messages.lock().unwrap().push(message);
            }
        })
    };
    let propagation = crate::engine::propagation::PropagationSettings::default();
    assert!(!propagation.itm_dsm.enabled());
    LinkSolve {
        cache: None,
        nodes: vec![a, b],
        target: None,
        frequency_mhz: 915.0,
        snr_marginal_db: -1000.0,
        ambient_noise: Default::default(),
        propagation,
        land_cover_config: LandCoverConfig {
            enabled: false,
            ..Default::default()
        },
        terrain,
        land_cover: Arc::new(LandCoverManager::new(Some(root.path().join("cover")))),
        population: Arc::new(PopulationManager::with_sources(
            Some(root.path().join("population")),
            Vec::new(),
        )),
        lidar_storage: Default::default(),
        population_data_revision: 0,
        propagation_status: "fixture solve".into(),
        cancel: Some(cancel),
        saved_links: None,
    }
    .run(tx, wake);
    assert_eq!(
        observed_bytes.load(Ordering::Relaxed),
        0,
        "disabled measured-surface planning must not decode terrain before the real solver"
    );
    let mut phases = crate::calc_phases::PhaseTracker::links();
    for message in messages.lock().unwrap().iter() {
        if let CalcMessage::Phases(updates) = message {
            for update in updates {
                phases.apply(*update);
            }
        }
    }
    assert_eq!(
        phases
            .steps()
            .into_iter()
            .find(|step| step.phase == CalcPhase::PlanningLinks)
            .unwrap()
            .state,
        crate::calc_phases::PhaseState::Skipped
    );
}
