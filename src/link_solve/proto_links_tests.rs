use super::*;
use crate::engine::local_raster::{LocalRaster, LocalRasterSource, RasterRole};
use crate::engine::terrain::{RasterBounds, TerrainManagerConfig, TerrainTile};
use std::path::Path;

fn terrain_fixture(
    root: &Path,
    patches: &[(RasterBounds, f32)],
    mirror: bool,
) -> Arc<TerrainManager> {
    let rasters: Vec<_> = patches
        .iter()
        .enumerate()
        .map(|(index, (bounds, height))| {
            let path = root.join(format!("ground-{index}.tif"));
            let source = LocalRasterSource {
                sha256: format!("{:064x}", index + 1),
                name: "Endpoint fixture".into(),
                original_path: path.clone(),
                cached_path: path,
                role: RasterRole::BareEarthDem,
                bounds: *bounds,
                width: 2,
                height: 2,
                vertical_units: "m".into(),
                vertical_datum: "fixture".into(),
                vertical_offset_m: 0.0,
                enabled: true,
            };
            LocalRaster {
                source,
                tile: Arc::new(TerrainTile {
                    bounds: *bounds,
                    width: 2,
                    height: 2,
                    storage: crate::engine::terrain::TerrainStorage::Dense(vec![*height; 4]),
                }),
            }
        })
        .collect();
    let terrain = Arc::new(TerrainManager::with_config_prepared(
        Some(root.join("terrain")),
        TerrainManagerConfig {
            local_dem_sources: rasters.iter().map(|r| r.source.clone()).collect(),
            enable_3dep: false,
            enable_3dep_s3_mirror: mirror,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        },
    ));
    for raster in rasters {
        terrain.local_source_store().insert(raster).unwrap();
    }
    terrain
}

fn radios(a_lon: f64, b_lon: f64, agl: f64) -> Vec<ResolvedNodeProfile> {
    let mut a = crate::graph::models::NodeProfile::default().resolve(None);
    a.id = 1;
    a.lat = 47.5;
    a.lon = a_lon;
    a.node_type = crate::graph::models::NodeType::Repeater;
    a.antenna_height_agl = agl;
    a.antenna_height_reference = crate::graph::models::HeightReference::Ground;
    let mut b = a.clone();
    b.id = 2;
    b.lon = b_lon;
    vec![a, b]
}

fn solve(
    root: &Path,
    terrain: Arc<TerrainManager>,
    nodes: Vec<ResolvedNodeProfile>,
) -> Vec<CalcMessage> {
    solve_with_settings(root, terrain, nodes, Default::default())
}

fn solve_with_settings(
    root: &Path,
    terrain: Arc<TerrainManager>,
    nodes: Vec<ResolvedNodeProfile>,
    propagation: crate::engine::propagation::PropagationSettings,
) -> Vec<CalcMessage> {
    let (tx, rx) = std::sync::mpsc::channel();
    LinkSolve {
        cache: None,
        nodes,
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
        land_cover: Arc::new(LandCoverManager::new(Some(root.join("cover")))),
        population: Arc::new(PopulationManager::with_sources(
            Some(root.join("population")),
            Vec::new(),
        )),
        lidar_storage: Default::default(),
        population_data_revision: 0,
        propagation_status: "proto-link fixture".into(),
        cancel: None,
        saved_links: None,
    }
    .run(tx, Wake::noop());
    rx.try_iter().collect()
}

fn link_count(messages: &[CalcMessage]) -> usize {
    messages
        .iter()
        .map(|message| match message {
            CalcMessage::PartialResult(links) => links.len(),
            _ => 0,
        })
        .sum()
}

#[test]
fn horizon_screen_rejects_before_decoding_a_corridor_tile() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    for measured_corridors in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let endpoint = |west, east| RasterBounds {
            south: 47.4,
            north: 47.6,
            west,
            east,
        };
        let terrain = terrain_fixture(
            root.path(),
            &[
                (endpoint(-123.11, -123.09), 0.0),
                (endpoint(-120.91, -120.89), 0.0),
            ],
            true,
        );
        let tile_path = root.path().join("terrain/3dep13/USGS_13_n48w123.tif");
        std::fs::create_dir_all(tile_path.parent().unwrap()).unwrap();
        let mut encoder =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(tile_path).unwrap()).unwrap();
        encoder
            .write_image::<tiff::encoder::colortype::Gray32Float>(2, 2, &[0.0; 4])
            .unwrap();
        drop(encoder);
        let before = terrain.tile_cache_bytes();
        let mut settings = crate::engine::propagation::PropagationSettings::default();
        settings.itm_dsm.link_corridors = measured_corridors;
        let messages = solve_with_settings(
            root.path(),
            terrain.clone(),
            radios(-123.1, -120.9, 12.192),
            settings,
        );
        assert!(messages.iter().any(|m| matches!(m, CalcMessage::Finished)));
        assert_eq!(
            terrain.tile_cache_bytes(),
            before,
            "endpoint screening must skip corridor raster I/O"
        );
        assert_eq!(link_count(&messages), 0);
        assert!(messages.iter().any(|message| matches!(message, CalcMessage::Progress(done,total,_) if done==total && *total==2)),
        "a fully pruned run must still finish its progress denominator");
    }
}

#[test]
fn horizon_screen_adds_fifty_metres_above_a_two_hundred_foot_tower() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let terrain = terrain_fixture(
        root.path(),
        &[(
            RasterBounds {
                south: 47.0,
                north: 48.0,
                west: -123.0,
                east: -120.0,
            },
            0.0,
        )],
        false,
    );
    // About 83 km: within the 61 + 50 m paired horizon, beyond a 50 m floor
    // and beyond max(50 m, 1.5 x the tower height).
    let messages = solve(root.path(), terrain, radios(-122.8, -121.7, 60.96));
    assert_eq!(
        link_count(&messages),
        2,
        "the boost must preserve the actual tower height"
    );
}

#[test]
fn horizon_screen_uses_both_mountain_elevations() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let terrain = terrain_fixture(
        root.path(),
        &[(
            RasterBounds {
                south: 47.0,
                north: 48.0,
                west: -123.0,
                east: -120.0,
            },
            1000.0,
        )],
        false,
    );
    // About 195 km: farther than either endpoint's individual horizon.
    let messages = solve(root.path(), terrain, radios(-122.8, -120.2, 12.192));
    assert_eq!(link_count(&messages), 2);
}

#[test]
fn horizon_screen_retains_pairs_without_endpoint_terrain() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let terrain = terrain_fixture(root.path(), &[], false);
    let messages = solve(root.path(), terrain, radios(-122.8, -120.2, 12.192));
    assert_eq!(
        link_count(&messages),
        2,
        "missing elevations must not act like sea-level endpoints"
    );
}

#[test]
fn horizon_screen_caches_endpoints_and_fails_open_on_cancel_or_source_change() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let terrain = terrain_fixture(
        root.path(),
        &[(
            RasterBounds {
                south: 47.0,
                north: 48.0,
                west: -124.0,
                east: -120.0,
            },
            0.0,
        )],
        false,
    );
    let cover = LandCoverManager::new(Some(root.path().join("cover")));
    let clutter = LandCoverConfig {
        enabled: false,
        ..Default::default()
    };
    let settings = crate::engine::propagation::PropagationSettings::default();
    let cancel = AtomicBool::new(false);
    let nodes = radios(-123.1, -120.9, 12.192);
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, &cancel);
    assert!(!gate.keeps_pair(&nodes[0], &nodes[1], 165_000.0));
    assert!(!gate.keeps_pair(&nodes[1], &nodes[0], 165_000.0));
    assert_eq!(gate.endpoints_checked(), 2);
    cancel.store(true, Ordering::Release);
    assert!(gate.keeps_pair(&nodes[0], &nodes[1], 165_000.0));
    assert_eq!(gate.endpoints_checked(), 2);
    cancel.store(false, Ordering::Release);
    // A newly registered local DEM invalidates the endpoint generation.
    let extra = LocalRasterSource {
        sha256: "b".repeat(64),
        name: "New DEM".into(),
        original_path: root.path().join("new.tif"),
        cached_path: root.path().join("new.tif"),
        role: RasterRole::BareEarthDem,
        bounds: RasterBounds {
            south: 47.0,
            north: 48.0,
            west: -124.0,
            east: -120.0,
        },
        width: 2,
        height: 2,
        vertical_units: "m".into(),
        vertical_datum: "fixture".into(),
        vertical_offset_m: 0.0,
        enabled: true,
    };
    terrain
        .local_source_store()
        .insert(LocalRaster {
            tile: Arc::new(TerrainTile {
                bounds: extra.bounds,
                width: 2,
                height: 2,
                storage: crate::engine::terrain::TerrainStorage::Dense(vec![1000.0; 4]),
            }),
            source: extra,
        })
        .unwrap();
    assert!(gate.keeps_pair(&nodes[0], &nodes[1], 165_000.0));
}

#[test]
fn horizon_screen_retains_unknown_surface_mounts_and_unsupported_models() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let terrain = terrain_fixture(
        root.path(),
        &[(
            RasterBounds {
                south: 47.0,
                north: 48.0,
                west: -124.0,
                east: -120.0,
            },
            0.0,
        )],
        false,
    );
    let cover = LandCoverManager::new(Some(root.path().join("cover")));
    let clutter = LandCoverConfig::default();
    let cancel = AtomicBool::new(false);
    let mut nodes = radios(-123.1, -120.9, 12.192);
    nodes[0].antenna_height_reference = crate::graph::models::HeightReference::Surface;
    let mut settings = crate::engine::propagation::PropagationSettings::default();
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, &cancel);
    assert!(
        gate.keeps_pair(&nodes[0], &nodes[1], 165_000.0),
        "unknown canopy height must retain the pair"
    );
    settings.itm_dsm.link_corridors = true;
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, &cancel);
    assert!(
        gate.keeps_pair(&nodes[0], &nodes[1], 165_000.0),
        "unprepared measured-surface height must retain the pair"
    );
    nodes[0].antenna_height_reference = crate::graph::models::HeightReference::Ground;
    settings.model = crate::engine::propagation::PropagationModel::ItuRP1812;
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, &cancel);
    assert!(gate.keeps_pair(&nodes[0], &nodes[1], 165_000.0));
    assert_eq!(
        gate.endpoints_checked(),
        0,
        "unsupported models must not trigger endpoint I/O"
    );
    settings.model = crate::engine::propagation::PropagationModel::ItmLongleyRice;
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 14.0, &cancel);
    assert!(gate.keeps_pair(&nodes[0], &nodes[1], 165_000.0));
    assert_eq!(gate.endpoints_checked(), 0);
    settings.itm.reliability_percent = 99.0;
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, &cancel);
    assert!(gate.keeps_pair(&nodes[0], &nodes[1], 165_000.0));
    assert_eq!(gate.endpoints_checked(), 0);
}

#[test]
fn horizon_screen_includes_known_canopy_height_for_surface_mounts() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let terrain = terrain_fixture(
        root.path(),
        &[(
            RasterBounds {
                south: 47.0,
                north: 48.0,
                west: -123.0,
                east: -120.0,
            },
            0.0,
        )],
        false,
    );
    let cover = LandCoverManager::new(Some(root.path().join("cover")));
    let mut nodes = radios(-122.8, -121.6, 60.96);
    for (node, west) in nodes.iter_mut().zip([123, 122]) {
        node.antenna_height_reference = crate::graph::models::HeightReference::Surface;
        let path = cover.cache_dir().join(format!("nlcd_n47_w{west}.tif"));
        let mut encoder =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        encoder
            .write_image::<tiff::encoder::colortype::Gray8>(2, 2, &[42; 4])
            .unwrap();
        drop(encoder);
        assert!(cover.fetch_tile_for_point(node.lat, node.lon).is_some());
    }
    let clutter = LandCoverConfig::default();
    let settings = crate::engine::propagation::PropagationSettings::default();
    let cancel = AtomicBool::new(false);
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, &cancel);
    assert!(
        gate.keeps_pair(&nodes[0], &nodes[1], 90_000.0),
        "surface mount includes the known forest canopy, then the extra 50 m"
    );
    assert!(!gate.keeps_pair(&nodes[0], &nodes[1], 1_000_000.0));
    cover
        .configure_worldcover(&[], &crate::export_job::ExportControl::default())
        .unwrap();
    assert!(
        gate.keeps_pair(&nodes[0], &nodes[1], 1_000_000.0),
        "changed categorical sources must not reuse old mounting elevations"
    );
}

#[test]
fn horizon_screen_reloads_preferred_nlcd_before_using_a_surface_mount() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let terrain = terrain_fixture(
        root.path(),
        &[(
            RasterBounds {
                south: 47.0,
                north: 48.0,
                west: -123.0,
                east: -120.0,
            },
            0.0,
        )],
        false,
    );
    let cover = LandCoverManager::new(Some(root.path().join("cover")));
    let worldcover_path = root.path().join("grass.tif");
    let mut encoder =
        tiff::encoder::TiffEncoder::new(std::fs::File::create(&worldcover_path).unwrap()).unwrap();
    let mut image = encoder
        .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
        .unwrap();
    image
        .encoder()
        .write_tag(tiff::tags::Tag::ModelPixelScaleTag, &[1.5f64, 0.5, 0.0][..])
        .unwrap();
    image
        .encoder()
        .write_tag(
            tiff::tags::Tag::ModelTiepointTag,
            &[0.0f64, 0.0, 0.0, -123.0, 48.0, 0.0][..],
        )
        .unwrap();
    image
        .encoder()
        .write_tag(
            tiff::tags::Tag::GeoKeyDirectoryTag,
            &[
                1u16, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326,
            ][..],
        )
        .unwrap();
    image.write_data(&[30; 4]).unwrap();
    drop(encoder);
    let control = crate::export_job::ExportControl::default();
    let crop = crate::engine::local_raster::import(
        &worldcover_path,
        root.path(),
        RasterRole::EsaWorldCover2021,
        "categorical",
        "ESA WorldCover 2021 v200",
        &control,
    )
    .unwrap();
    cover
        .configure_worldcover(&[crop.source], &control)
        .unwrap();
    let mut nodes = radios(-122.8, -121.6, 60.96);
    for (node, west) in nodes.iter_mut().zip([123, 122]) {
        node.antenna_height_reference = crate::graph::models::HeightReference::Surface;
        let path = cover.cache_dir().join(format!("nlcd_n47_w{west}.tif"));
        let mut encoder =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        encoder
            .write_image::<tiff::encoder::colortype::Gray8>(2, 2, &[42; 4])
            .unwrap();
        assert!(
            cover
                .loaded_tile_for_point(node.lat, node.lon)
                .unwrap()
                .id
                .starts_with("worldcover-")
        );
        assert_eq!(
            cover
                .categorical_sample(node.lat, node.lon)
                .unwrap()
                .provider,
            crate::engine::landcover::LandCoverProvider::EsaWorldCover2021V200
        );
    }
    let clutter = LandCoverConfig::default();
    let settings = crate::engine::propagation::PropagationSettings::default();
    let cancel = AtomicBool::new(false);
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, &cancel);
    assert!(
        gate.keeps_pair(&nodes[0], &nodes[1], 90_000.0),
        "disk NLCD forest raises both mounts above the loaded WorldCover grass"
    );
    assert!(
        !gate.keeps_pair(&nodes[0], &nodes[1], 1_000_000.0),
        "warming cached NLCD must not invalidate the source configuration"
    );
}
