use super::*;
use crate::engine::local_raster::{LocalRaster, LocalRasterSource, RasterRole};
use crate::engine::terrain::{RasterBounds, TerrainManagerConfig, TerrainTile};
use crate::graph::link_results::{NetworkLinkCache, PairOutcome, PairRecord, PruneReason};
use std::path::Path;
use std::sync::atomic::Ordering;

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

fn solve_with_settings(
    root: &Path,
    terrain: Arc<TerrainManager>,
    nodes: Vec<ResolvedNodeProfile>,
    propagation: crate::engine::propagation::PropagationSettings,
) -> Vec<CalcMessage> {
    solve_with_cutoff(root, terrain, nodes, propagation, 0.0)
}

fn solve_with_cutoff(
    root: &Path,
    terrain: Arc<TerrainManager>,
    nodes: Vec<ResolvedNodeProfile>,
    propagation: crate::engine::propagation::PropagationSettings,
    snr_marginal_db: f64,
) -> Vec<CalcMessage> {
    let (tx, rx) = std::sync::mpsc::channel();
    LinkSolve {
        cache: None,
        nodes,
        target: None,
        frequency_mhz: 915.0,
        snr_marginal_db,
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
    let messages = solve_with_cutoff(
        root.path(),
        terrain,
        radios(-122.8, -121.7, 60.96),
        Default::default(),
        -1000.0,
    );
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
    let messages = solve_with_cutoff(
        root.path(),
        terrain,
        radios(-122.8, -120.2, 12.192),
        Default::default(),
        -1000.0,
    );
    assert_eq!(link_count(&messages), 2);
}

#[test]
fn horizon_screen_retains_pairs_without_endpoint_terrain() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let terrain = terrain_fixture(root.path(), &[], false);
    let messages = solve_with_cutoff(
        root.path(),
        terrain,
        radios(-122.8, -120.2, 12.192),
        Default::default(),
        -1000.0,
    );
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
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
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
    for node in &mut nodes {
        node.tx_power_dbm = 36.0;
    }
    nodes[0].antenna_height_reference = crate::graph::models::HeightReference::Surface;
    let mut settings = crate::engine::propagation::PropagationSettings::default();
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
    // With unknown categorical land cover (max 25 m), a 55 km link reachable at 37.2 m AGL is kept,
    // while an unreachable 300 km link is pruned.
    assert!(
        gate.keeps_pair(&nodes[0], &nodes[1], 55_000.0),
        "unknown canopy height must retain pairs reachable from max categorical height"
    );
    assert!(!gate.keeps_pair(&nodes[0], &nodes[1], 300_000.0));

    // With LiDAR corridors enabled, surface mount uses the 150 m obstruction ceiling.
    settings.itm_dsm.link_corridors = true;
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
    assert!(
        gate.keeps_pair(&nodes[0], &nodes[1], 75_000.0),
        "unprepared measured-surface height must retain pairs reachable from 150 m ceiling"
    );
    assert!(!gate.keeps_pair(&nodes[0], &nodes[1], 300_000.0));

    // Coarse global obstruction also activates the 150 m ceiling even without LiDAR corridors/blobs.
    settings.itm_dsm.link_corridors = false;
    settings.itm_dsm.coarse_global_obstruction = true;
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
    assert!(
        gate.keeps_pair(&nodes[0], &nodes[1], 75_000.0),
        "coarse global obstruction must retain pairs reachable from 150 m ceiling"
    );
    assert!(!gate.keeps_pair(&nodes[0], &nodes[1], 300_000.0));

    // ItuRP1812 IS supported and prunes unreachable pairs while keeping reachable ones.
    nodes[0].antenna_height_reference = crate::graph::models::HeightReference::Ground;
    settings.itm_dsm.coarse_global_obstruction = false;
    settings.model = crate::engine::propagation::PropagationModel::ItuRP1812;
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
    assert!(gate.enabled());
    assert!(gate.keeps_pair(&nodes[0], &nodes[1], 10_000.0));
    assert!(!gate.keeps_pair(&nodes[0], &nodes[1], 180_000.0));

    // ItuRP1812Complete, out-of-range frequency, <50% ITM reliability, and MaritimeTemperateSea
    // bypass the gate without touching endpoints.
    settings.model = crate::engine::propagation::PropagationModel::ItuRP1812Complete;
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
    assert!(gate.keeps_pair(&nodes[0], &nodes[1], 165_000.0));
    assert_eq!(gate.endpoints_checked(), 0);

    settings.model = crate::engine::propagation::PropagationModel::ItmLongleyRice;
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 14.0, 0.0, &cancel);
    assert!(gate.keeps_pair(&nodes[0], &nodes[1], 165_000.0));
    assert_eq!(gate.endpoints_checked(), 0);

    settings.itm.reliability_percent = 99.0;
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
    assert!(gate.enabled());
    assert!(!gate.keeps_pair(&nodes[0], &nodes[1], 165_000.0));
    assert_eq!(gate.endpoints_checked(), 2);

    settings.itm.reliability_percent = 25.0;
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
    assert!(gate.keeps_pair(&nodes[0], &nodes[1], 165_000.0));
    assert_eq!(gate.endpoints_checked(), 0);

    settings.itm.reliability_percent = 50.0;
    settings.itm.climate = crate::engine::propagation::ItmClimate::MaritimeTemperateSea;
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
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
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
    assert!(
        gate.keeps_pair(&nodes[0], &nodes[1], 74_000.0),
        "surface mount includes the known forest canopy"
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
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
    assert!(
        gate.keeps_pair(&nodes[0], &nodes[1], 74_000.0),
        "disk NLCD forest raises both mounts above the loaded WorldCover grass"
    );
    assert!(
        !gate.keeps_pair(&nodes[0], &nodes[1], 1_000_000.0),
        "warming cached NLCD must not invalidate the source configuration"
    );
}

#[test]
fn plateau_floor_prunes_tighter_while_mountain_to_valley_is_kept() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let plateau_terrain = terrain_fixture(
        root.path(),
        &[(
            RasterBounds {
                south: 39.0,
                north: 41.0,
                west: -106.0,
                east: -103.0,
            },
            1600.0,
        )],
        false,
    );
    let cover = LandCoverManager::new(Some(root.path().join("cover")));
    let clutter = LandCoverConfig::default();
    let settings = crate::engine::propagation::PropagationSettings::default();
    let cancel = AtomicBool::new(false);
    let mut nodes = radios(-105.5, -104.1, 10.0);
    nodes[0].lat = 39.7;
    nodes[1].lat = 39.7;
    let dist_m = crate::engine::terrain::haversine_distance_m(
        nodes[0].lat,
        nodes[0].lon,
        nodes[1].lat,
        nodes[1].lon,
    );
    let mut plateau_gate = ProtoLinkGate::new(
        &plateau_terrain,
        &cover,
        &clutter,
        &settings,
        915.0,
        0.0,
        &cancel,
    );
    assert!(
        !plateau_gate.keeps_pair(&nodes[0], &nodes[1], dist_m),
        "flat 1600 m plateau at ~120 km with 10 m towers must be pruned"
    );

    // Mountain (1600 m) to valley (0 m) at the same ~120 km separation has true ~155 km LoS: kept!
    let mv_root = tempfile::tempdir().unwrap();
    let mv_terrain = terrain_fixture(
        mv_root.path(),
        &[
            (
                RasterBounds {
                    south: 39.0,
                    north: 41.0,
                    west: -106.0,
                    east: -105.49,
                },
                1600.0,
            ),
            (
                RasterBounds {
                    south: 39.0,
                    north: 41.0,
                    west: -105.49,
                    east: -103.0,
                },
                0.0,
            ),
        ],
        false,
    );
    let mut mv_gate = ProtoLinkGate::new(
        &mv_terrain,
        &cover,
        &clutter,
        &settings,
        915.0,
        0.0,
        &cancel,
    );
    assert!(
        mv_gate.keeps_pair(&nodes[0], &nodes[1], dist_m),
        "mountain-to-valley link must not be pruned"
    );
}

#[test]
fn below_sea_level_basin_and_asymmetric_budget_work_end_to_end() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let terrain = terrain_fixture(
        root.path(),
        &[(
            RasterBounds {
                south: 36.0,
                north: 37.0,
                west: -118.0,
                east: -115.0,
            },
            -80.0,
        )],
        false,
    );
    let cover = LandCoverManager::new(Some(root.path().join("cover")));
    let clutter = LandCoverConfig::default();
    let settings = crate::engine::propagation::PropagationSettings::default();
    let cancel = AtomicBool::new(false);
    let mut nodes = radios(-117.0, -116.8, 10.0);
    nodes[0].lat = 36.5;
    nodes[1].lat = 36.5;
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
    assert!(gate.keeps_pair(&nodes[0], &nodes[1], 20_000.0));
    assert!(!gate.keeps_pair(&nodes[0], &nodes[1], 180_000.0));

    // Asymmetric budget: weak A -> deaf B fails, but loud B -> sensitive A closes past horizon.
    nodes[0].tx_power_dbm = -10.0;
    nodes[0].rx_sensitivity_dbm = -125.0;
    nodes[1].tx_power_dbm = 46.0;
    nodes[1].rx_sensitivity_dbm = -60.0;
    assert!(gate.keeps_pair(&nodes[0], &nodes[1], 80_000.0));
    assert!(gate.keeps_pair(&nodes[1], &nodes[0], 80_000.0));
}

#[test]
fn coarse_global_obstruction_surface_mount_is_not_falsely_trimmed() {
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
    let mut settings = crate::engine::propagation::PropagationSettings::default();
    settings.itm_dsm.coarse_global_obstruction = true;
    let mut nodes = radios(-122.8, -121.65, 10.0); // ~87 km apart
    nodes[0].antenna_height_reference = crate::graph::models::HeightReference::Surface;
    nodes[1].antenna_height_reference = crate::graph::models::HeightReference::Surface;
    let cover = LandCoverManager::new(Some(root.path().join("cover")));
    let clutter = LandCoverConfig {
        enabled: false,
        ..Default::default()
    };
    let cancel = AtomicBool::new(false);
    let mut gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
    let dist_m = crate::engine::terrain::haversine_distance_m(
        nodes[0].lat,
        nodes[0].lon,
        nodes[1].lat,
        nodes[1].lon,
    );
    // 10 m + 150 m surface obstruction gives ~52 km + 52 km > 87 km, whereas without the
    // 150 m coarse allowance two 10 m nodes at ~87 km with 0 dB cutoff would be pruned.
    assert!(gate.keeps_pair(&nodes[0], &nodes[1], dist_m));
    assert!(!gate.keeps_pair(&nodes[0], &nodes[1], 350_000.0));
}

#[test]
fn lidar_pass1_bare_earth_rejection_reused_in_pass2_and_single_direction_resume() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    // Razor-thin 1-pixel 2000 m ridge in the middle (x=64, ~lon -122.0) blocks a 915 MHz
    // ~22.5 km link on bare earth, while coarse 64-col MinElevationGrid min-pooling sees
    // adjacent 0 m pixels so ProtoLinkGate passes it to Pass 1 BareEarthTerrain.
    let dem_bounds = RasterBounds {
        south: 47.0,
        north: 48.0,
        west: -123.2,
        east: -120.8,
    };
    let dem_w = 128usize;
    let dem_h = 4usize;
    let mut dem_pixels = vec![0.0_f32; dem_w * dem_h];
    for y in 0..dem_h {
        dem_pixels[y * dem_w + 64] = 2000.0;
    }
    let dem_path = root.path().join("thin-ridge.tif");
    let dem_source = LocalRasterSource {
        sha256: "d".repeat(64),
        name: "Thin ridge fixture".into(),
        original_path: dem_path.clone(),
        cached_path: dem_path,
        role: RasterRole::BareEarthDem,
        bounds: dem_bounds,
        width: dem_w,
        height: dem_h,
        vertical_units: "m".into(),
        vertical_datum: "fixture".into(),
        vertical_offset_m: 0.0,
        enabled: true,
    };
    let terrain = Arc::new(TerrainManager::with_config_prepared(
        Some(root.path().join("terrain")),
        TerrainManagerConfig {
            local_dem_sources: vec![dem_source.clone()],
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        },
    ));
    terrain
        .local_source_store()
        .insert(LocalRaster {
            source: dem_source,
            tile: Arc::new(TerrainTile {
                bounds: dem_bounds,
                width: dem_w,
                height: dem_h,
                storage: crate::engine::terrain::TerrainStorage::Dense(dem_pixels),
            }),
        })
        .unwrap();
    let mut settings = crate::engine::propagation::PropagationSettings::default();
    settings.itm_dsm.link_corridors = true;
    let nodes = radios(-122.15, -121.85, 10.0);
    let messages = solve_with_cutoff(
        root.path(),
        terrain.clone(),
        nodes.clone(),
        settings.clone(),
        0.0,
    );
    assert_eq!(link_count(&messages), 0);
    let records: Vec<_> = messages
        .iter()
        .flat_map(|m| match m {
            CalcMessage::LinkCacheRecords(r) => r.clone(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|r| matches!(
        r.outcome,
        PairOutcome::Pruned {
            reason: PruneReason::BareEarthTerrain
        }
    )));

    // Single-direction resume on an unreachable horizon pair records only the missing direction.
    let distant = radios(-123.1, -120.9, 12.192);
    let (tx0, rx0) = std::sync::mpsc::channel();
    LinkSolve {
        cache: None,
        nodes: distant.clone(),
        target: None,
        frequency_mhz: 915.0,
        snr_marginal_db: 0.0,
        ambient_noise: Default::default(),
        propagation: Default::default(),
        land_cover_config: LandCoverConfig {
            enabled: false,
            ..Default::default()
        },
        terrain: terrain.clone(),
        land_cover: Arc::new(LandCoverManager::new(Some(root.path().join("cover")))),
        population: Arc::new(PopulationManager::with_sources(
            Some(root.path().join("population")),
            Vec::new(),
        )),
        lidar_storage: Default::default(),
        population_data_revision: 0,
        propagation_status: "resume-pruned".into(),
        cancel: None,
        saved_links: None,
    }
    .run(tx0, Wake::noop());
    let inputs = rx0
        .try_iter()
        .find_map(|m| match m {
            CalcMessage::LinkInputs(inputs) => Some(inputs),
            _ => None,
        })
        .unwrap();
    let mut partial = NetworkLinkCache::new(inputs.clone(), 0.0);
    partial.append(vec![PairRecord {
        source: 1,
        target: 2,
        outcome: PairOutcome::Pruned {
            reason: PruneReason::RadioHorizon,
        },
    }]);
    let (tx1, rx1) = std::sync::mpsc::channel();
    LinkSolve {
        cache: None,
        nodes: distant,
        target: None,
        frequency_mhz: 915.0,
        snr_marginal_db: 0.0,
        ambient_noise: Default::default(),
        propagation: Default::default(),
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
        propagation_status: "resume-pruned".into(),
        cancel: None,
        saved_links: Some(SavedLinks {
            inputs,
            links: Vec::new(),
            cache: Some(partial),
        }),
    }
    .run(tx1, Wake::noop());
    let resumed: Vec<_> = rx1.try_iter().collect();
    let resumed_records: Vec<_> = resumed
        .iter()
        .flat_map(|m| match m {
            CalcMessage::LinkCacheRecords(r) => r.clone(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(resumed_records.len(), 1);
    assert_eq!(resumed_records[0].source, 2);
    assert_eq!(resumed_records[0].target, 1);
}

#[test]
fn mountain_wall_inside_horizon_is_pruned_while_low_saddle_is_preserved() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let bounds = RasterBounds {
        south: 47.0,
        north: 48.0,
        west: -123.0,
        east: -122.0,
    };
    let width = 64usize;
    let height = 64usize;
    let build_dem_terrain = |root: &Path, pixels: Vec<f32>| {
        let path = root.join("wall.tif");
        let source = LocalRasterSource {
            sha256: "c".repeat(64),
            name: "Wall fixture".into(),
            original_path: path.clone(),
            cached_path: path,
            role: RasterRole::BareEarthDem,
            bounds,
            width,
            height,
            vertical_units: "m".into(),
            vertical_datum: "fixture".into(),
            vertical_offset_m: 0.0,
            enabled: true,
        };
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(root.join("terrain")),
            TerrainManagerConfig {
                local_dem_sources: vec![source.clone()],
                local_dem_first: true,
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        ));
        terrain
            .local_source_store()
            .insert(LocalRaster {
                source,
                tile: Arc::new(TerrainTile {
                    bounds,
                    width,
                    height,
                    storage: crate::engine::terrain::TerrainStorage::Dense(pixels),
                }),
            })
            .unwrap();
        terrain
    };

    // 1. Solid 2500 m ridge in the middle (cols 28..=36) between two 0 m nodes ~22.5 km apart.
    //    Inside smooth-Earth horizon (~23.3 km at 8 m AGL) and FSPL, yet blocked by the ridge.
    let mut wall_pixels = vec![0.0_f32; width * height];
    for y in 0..height {
        for x in 28..=36 {
            wall_pixels[y * width + x] = 2500.0;
        }
    }
    let wall_root = tempfile::tempdir().unwrap();
    let wall_terrain = build_dem_terrain(wall_root.path(), wall_pixels.clone());
    let mut nodes = radios(-122.65, -122.35, 8.0);
    for node in &mut nodes {
        node.tx_power_dbm = 45.0;
    }
    let dist_m = crate::engine::terrain::haversine_distance_m(
        nodes[0].lat,
        nodes[0].lon,
        nodes[1].lat,
        nodes[1].lon,
    );
    let cover = LandCoverManager::new(Some(wall_root.path().join("cover")));
    let clutter = LandCoverConfig {
        enabled: false,
        ..Default::default()
    };
    let settings = crate::engine::propagation::PropagationSettings::default();
    let cancel = AtomicBool::new(false);
    let mut wall_gate = ProtoLinkGate::new(
        &wall_terrain,
        &cover,
        &clutter,
        &settings,
        915.0,
        0.0,
        &cancel,
    );
    assert!(
        !wall_gate.keeps_pair(&nodes[0], &nodes[1], dist_m),
        "solid 2500 m ridge inside smooth-Earth horizon must be pruned by ProtoLinkGate"
    );
    let wall_messages = solve_with_settings(
        wall_root.path(),
        wall_terrain,
        nodes.clone(),
        settings.clone(),
    );
    assert_eq!(link_count(&wall_messages), 0);
    let wall_records: Vec<_> = wall_messages
        .iter()
        .flat_map(|m| match m {
            CalcMessage::LinkCacheRecords(r) => r.clone(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(wall_records.len(), 2);
    assert!(wall_records.iter().all(|r| matches!(
        r.outcome,
        PairOutcome::Pruned {
            reason: PruneReason::RadioHorizon
        }
    )));

    // 2. Carve a narrow 0 m pass at lat=47.5 (y=30..=33) through the ridge: MinElevationGrid
    //    records 0 m for the cell covering that pass, so ProtoLinkGate keeps it and both links close.
    for y in 30..=33 {
        for x in 28..=36 {
            wall_pixels[y * width + x] = 0.0;
        }
    }
    let pass_root = tempfile::tempdir().unwrap();
    let pass_terrain = build_dem_terrain(pass_root.path(), wall_pixels);
    let pass_cover = LandCoverManager::new(Some(pass_root.path().join("cover")));
    let mut pass_gate = ProtoLinkGate::new(
        &pass_terrain,
        &pass_cover,
        &clutter,
        &settings,
        915.0,
        0.0,
        &cancel,
    );
    assert!(
        pass_gate.keeps_pair(&nodes[0], &nodes[1], dist_m),
        "a low pass inside the ridge cell must be preserved by min-pooling"
    );
    let pass_messages = solve_with_settings(pass_root.path(), pass_terrain, nodes, settings);
    assert_eq!(link_count(&pass_messages), 2);
}
