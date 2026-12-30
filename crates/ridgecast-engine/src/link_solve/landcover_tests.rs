use super::*;
use crate::engine::local_raster::{LocalRaster, LocalRasterSource, RasterRole};
use crate::engine::terrain::{RasterBounds, TerrainManagerConfig, TerrainTile};

#[test]
fn disk_only_corridor_landcover_keeps_network_solve_cacheable() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let source = LocalRasterSource {
        sha256: "a".repeat(64),
        name: "Flat corridor fixture".into(),
        original_path: root.path().join("flat.tif"),
        cached_path: root.path().join("flat.tif"),
        role: RasterRole::BareEarthDem,
        bounds: RasterBounds {
            south: 47.0,
            north: 48.0,
            west: -123.0,
            east: -120.0,
        },
        width: 2,
        height: 2,
        vertical_units: "m".into(),
        vertical_datum: "fixture".into(),
        vertical_offset_m: 0.0,
        enabled: true,
    };
    let terrain = Arc::new(TerrainManager::with_config_prepared(
        Some(root.path().join("terrain")),
        TerrainManagerConfig {
            local_dem_sources: vec![source.clone()],
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            ..Default::default()
        },
    ));
    terrain
        .local_source_store()
        .insert(LocalRaster {
            tile: Arc::new(TerrainTile {
                bounds: source.bounds,
                width: 2,
                height: 2,
                // Keep this long land-cover fixture inside the mountain-to-mountain horizon.
                storage: crate::engine::terrain::TerrainStorage::Dense(vec![2000.0; 4]),
            }),
            source,
        })
        .unwrap();
    let land_cover = Arc::new(LandCoverManager::new(Some(root.path().join("landcover"))));
    for west in 121..=123 {
        let path = land_cover
            .cache_dir()
            .join(format!("nlcd_n47_w{west:03}.tif"));
        let file = std::fs::File::create(path).unwrap();
        let mut encoder = tiff::encoder::TiffEncoder::new(file).unwrap();
        encoder
            .write_image::<tiff::encoder::colortype::Gray8>(2, 2, &[42; 4])
            .unwrap();
    }
    let population = Arc::new(PopulationManager::with_sources(
        Some(root.path().join("population")),
        Vec::new(),
    ));
    let mut a = crate::graph::models::NodeProfile::default().resolve(None);
    a.id = 1;
    a.lat = 47.5;
    a.lon = -122.8;
    a.node_type = crate::graph::models::NodeType::Repeater;
    let mut b = a.clone();
    b.id = 2;
    b.lon = -120.2;
    // Noise-floor sampling warms only the endpoint degree tiles. The middle
    // tile is on disk, outside both endpoint neighbourhoods, and absent in RAM.
    assert!(land_cover.loaded_tile_for_point(47.5, -121.5).is_none());
    let solve = || {
        let (sender, receiver) = std::sync::mpsc::channel();
        LinkSolve {
            cache: Some(Arc::new(crate::engine::link_cache::LinkCache::new(
                root.path(),
            ))),
            nodes: vec![a.clone(), b.clone()],
            target: None,
            frequency_mhz: 915.0,
            snr_marginal_db: -1000.0,
            ambient_noise: Default::default(),
            propagation: Default::default(),
            land_cover_config: LandCoverConfig::default(),
            terrain: terrain.clone(),
            land_cover: land_cover.clone(),
            population: population.clone(),
            lidar_storage: Default::default(),
            population_data_revision: 0,
            propagation_status: "landcover fixture solve".into(),
            cancel: None,
            saved_links: None,
        }
        .run(sender, Wake::noop());
        receiver.try_iter().collect::<Vec<_>>()
    };
    let links = |messages: &[CalcMessage]| {
        messages
            .iter()
            .flat_map(|message| match message {
                CalcMessage::PartialResult(links) => links
                    .iter()
                    .map(|link| (link.source_id, link.target_id, link.path_loss_db.to_bits()))
                    .collect(),
                _ => Vec::new(),
            })
            .collect::<Vec<_>>()
    };
    let cache_hit = |messages: &[CalcMessage]| {
        messages.iter().any(|message| {
            matches!(message,
            CalcMessage::Progress(_, _, status) if status.contains("cached network links"))
        })
    };
    let first = solve();
    let second = solve();
    assert_eq!(links(&first).len(), 2);
    assert_eq!(links(&first), links(&second));
    assert!(
        cache_hit(&second),
        "disk-cached corridor landcover must count as complete data"
    );

    // A genuinely missing interior tile must still prevent cache publication.
    std::fs::remove_file(land_cover.cache_dir().join("nlcd_n47_w122.tif")).unwrap();
    assert!(!cache_hit(&solve()));
    assert!(!cache_hit(&solve()));
}
