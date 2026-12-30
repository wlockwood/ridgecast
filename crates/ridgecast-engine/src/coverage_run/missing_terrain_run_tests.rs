use super::*;
use crate::coverage_terrain::TerrainDataset;
use crate::engine::terrain::TerrainManagerConfig;
use crate::graph::models::NodeProfile;
use std::path::Path;
use std::sync::mpsc;
use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
use tiff::tags::Tag;

fn write_tile(path: &Path, pixels: &[f32; 4], nodata: Option<&str>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
    let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
    if let Some(nodata) = nodata {
        image.encoder().write_tag(Tag::GdalNodata, nodata).unwrap();
    }
    image.write_data(pixels).unwrap();
}

/// Runs one offline coverage for `algorithm` and `model` over sloped terrain with forest land
/// cover, and folds every cell's position and fade margin into one digest.
/// Coordinates are kept to 1e-9 degrees (about 0.1 mm) and SNR to 1e-6 dB, then SNR is
/// hashed at 0.01 dB. Exact float bits differ between platforms: ITM on macOS arm64
/// differs from Windows and Linux by about 3e-4 dB in a couple of cells. That says
/// nothing about the solver changing, while any real change moves a result by far more.
const DEGREE_QUANTUM: f64 = 1e9;
const DB_QUANTUM: f64 = 1e6;
/// 0.01 dB in `DB_QUANTUM` units.
const DB_HASH_STEP: i64 = 10_000;

fn round_to_hash_step(snr: i64) -> i64 {
    (snr + DB_HASH_STEP / 2).div_euclid(DB_HASH_STEP)
}

fn quantize(value: f64, scale: f64) -> i64 {
    (value * scale).round() as i64
}

fn coverage_digest(
    algorithm: CoverageAlgorithm,
    model: crate::engine::propagation::PropagationModel,
) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    // Uneven corners so the bilinear surface slopes and the model sees real terrain.
    write_tile(
        &dir.path().join("3dep13/USGS_13_n44w079.tif"),
        &[100.0, 340.0, 180.0, 260.0],
        None,
    );
    let terrain = Arc::new(TerrainManager::with_config_prepared(
        Some(dir.path().to_path_buf()),
        TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: true,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        },
    ));
    let land_cover = Arc::new(LandCoverManager::new(Some(dir.path().join("land-cover"))));
    let mut classes = TiffEncoder::new(
        std::fs::File::create(land_cover.cache_dir().join("nlcd_n43_w079.tif")).unwrap(),
    )
    .unwrap();
    classes
        .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
        .unwrap()
        .write_data(&[41, 21, 41, 82])
        .unwrap();
    drop(classes);
    land_cover.load_cached_tile_for_point(43.5, -78.5);
    let nodes = vec![
        NodeProfile {
            id: 1,
            lat: 43.5,
            lon: -78.5,
            coverage_resolution_m: 250.0,
            ..Default::default()
        }
        .resolve(None),
    ];
    let (tx, rx) = mpsc::sync_channel(4);
    let run = CoverageRun {
        shared_surface_context: Default::default(),
        nodes,
        is_preview: false,
        target_nodes: None,
        policy: CoverageRunPolicy::Recompute,
        test_node: NodeProfile::default().resolve(None),
        mode: CoverageMode::TxCoverage,
        merge_mode: CoverageMergeMode::MaxFadeMargin,
        algorithm,
        frequency_mhz: 146.0,
        snr_threshold: -1000.0,
        best_unit_threshold: -1000.0,
        snr_good: 20.0,
        snr_fair: 10.0,
        snr_marginal: -1000.0,
        smooth_coverage_colors: false,
        hex_resolution_m: 250.0,
        range_m: 3000.0,
        angular_resolution_deg: 10.0,
        visible_bounds: None,
        best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
        land_cover_config: LandCoverConfig {
            enabled: true,
            ..Default::default()
        },
        propagation: PropagationSettings {
            model,
            p1812_complete: Some(crate::engine::p1812_complete::P1812Settings {
                delta_n_n_per_km: Some(40.0),
                sea_level_refractivity_n: Some(301.0),
                radio_climatic_zone: Some(crate::engine::p1812_complete::RadioClimaticZone::Inland),
                ..Default::default()
            }),
            ..Default::default()
        },
        ambient_noise: AmbientNoiseConfig::default(),
        terrain,
        land_cover,
        cache: Arc::new(Mutex::new(CoverageCache::new(dir.path()))),
        gpu: None,
        use_gpu_acceleration: false,
        lidar_storage: Default::default(),
        cancel_flag: Arc::new(AtomicU64::new(1)),
        version: 1,
        is_height_study: false,
        study_budget: None,
        on_budget_exceeded: None,
        on_missing_terrain: None,
    };
    let worker = std::thread::spawn(move || run.run(tx, Wake::noop()));
    let mut cells = Vec::new();
    while let Ok(update) = rx.recv_timeout(std::time::Duration::from_secs(60)) {
        cells.extend(update.hexes.into_iter().map(|cell| {
            let (lat, lon) = cell.center();
            (
                quantize(lat, DEGREE_QUANTUM),
                quantize(lon, DEGREE_QUANTUM),
                quantize(cell.snr_db, DB_QUANTUM),
            )
        }));
    }
    worker.join().unwrap();
    assert!(!cells.is_empty());
    cells.sort_unstable();
    // FNV-1a over the sorted cells, so the pinned values do not depend on the Rust version.
    cells
        .iter()
        .flat_map(|&(lat, lon, snr)| [lat, lon, round_to_hash_step(snr)])
        .flat_map(i64::to_le_bytes)
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// Pins the CPU solvers' output for every model, including ITM's legacy clutter penalty, so
/// a refactor of the shared path-loss code cannot change a result unnoticed.
#[test]
fn cpu_solver_output_is_pinned() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    use crate::engine::propagation::PropagationModel::*;
    // The ITM digests include reciprocal foliage traversal clipped to the
    // space between bare ground and canopy.
    let expected = [
        (
            CoverageAlgorithm::VertexGrid,
            ItmLongleyRice,
            352794984075896141,
        ),
        (
            CoverageAlgorithm::VertexGrid,
            ItuRP1812,
            16655958332444039606,
        ),
        (
            CoverageAlgorithm::VertexGrid,
            ItuRP1812Complete,
            9216029754237527696,
        ),
        (
            CoverageAlgorithm::RadialSweep,
            ItmLongleyRice,
            2448233222036132704,
        ),
        (
            CoverageAlgorithm::RadialSweep,
            ItuRP1812,
            14329581129926338510,
        ),
        (
            CoverageAlgorithm::RadialSweep,
            ItuRP1812Complete,
            8494338902432624193,
        ),
    ];
    assert_eq!(
        expected.len(),
        2 * crate::engine::propagation::PropagationModel::ALL.len(),
        "a new model needs a pinned digest"
    );
    let actual =
        expected.map(|(algorithm, model, _)| (algorithm, model, coverage_digest(algorithm, model)));
    assert_eq!(
        actual, expected,
        "If intended, re-record only the changed digests"
    );
}

#[test]
fn coverage_workers_keep_captured_models_when_globals_change() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    assert_eq!(
        crate::engine::download_tracker::control_state(),
        crate::engine::download_tracker::DownloadControlState::Offline
    );
    use crate::engine::propagation::{self, PropagationModel};
    struct Restore(PropagationSettings);
    impl Drop for Restore {
        fn drop(&mut self) {
            propagation::configure(self.0.clone());
        }
    }
    let _restore = Restore(propagation::settings());
    for algorithm in [
        CoverageAlgorithm::VertexGrid,
        CoverageAlgorithm::RadialSweep,
    ] {
        let mut outputs_by_model = Vec::new();
        for model in PropagationModel::ALL {
            let mut outputs_by_global = Vec::new();
            for global_model in PropagationModel::ALL {
                let dir = tempfile::tempdir().unwrap();
                write_tile(
                    &dir.path().join("3dep13/USGS_13_n44w079.tif"),
                    &[120.0; 4],
                    None,
                );
                let terrain = Arc::new(TerrainManager::with_config_prepared(
                    Some(dir.path().to_path_buf()),
                    TerrainManagerConfig {
                        enable_3dep: false,
                        enable_3dep_s3_mirror: true,
                        enable_glo30: false,
                        enable_legacy_skadi_fallback: false,
                        downloads_offline: true,
                        ..Default::default()
                    },
                ));
                let land_cover =
                    Arc::new(LandCoverManager::new(Some(dir.path().join("land-cover"))));
                let mut classes = TiffEncoder::new(
                    std::fs::File::create(land_cover.cache_dir().join("nlcd_n43_w079.tif"))
                        .unwrap(),
                )
                .unwrap();
                classes
                    .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
                    .unwrap()
                    .write_data(&[41; 4])
                    .unwrap();
                drop(classes);
                land_cover.load_cached_tile_for_point(43.5, -78.5);
                assert_eq!(
                    land_cover
                        .loaded_tile_for_point(43.5, -78.5)
                        .unwrap()
                        .get_pixel(43.5, -78.5),
                    41
                );
                let nodes = vec![
                    NodeProfile {
                        id: 1,
                        lat: 43.5,
                        lon: -78.5,
                        coverage_resolution_m: 250.0,
                        ..Default::default()
                    }
                    .resolve(None),
                ];
                let captured = PropagationSettings {
                    model,
                    p1812_complete: Some(crate::engine::p1812_complete::P1812Settings {
                        delta_n_n_per_km: Some(40.0),
                        sea_level_refractivity_n: Some(301.0),
                        radio_climatic_zone: Some(
                            crate::engine::p1812_complete::RadioClimaticZone::Inland,
                        ),
                        ..Default::default()
                    }),
                    itm: crate::engine::propagation::ItmSettings {
                        confidence_percent: 90.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let (tx, rx) = mpsc::sync_channel(4);
                let run = CoverageRun {
                    shared_surface_context: Default::default(),
                    nodes: nodes.clone(),
                    is_preview: false,
                    target_nodes: None,
                    policy: CoverageRunPolicy::Recompute,
                    test_node: NodeProfile::default().resolve(None),
                    mode: CoverageMode::TxCoverage,
                    merge_mode: CoverageMergeMode::MaxFadeMargin,
                    algorithm,
                    frequency_mhz: 146.0,
                    snr_threshold: -1000.0,
                    best_unit_threshold: -1000.0,
                    snr_good: 20.0,
                    snr_fair: 10.0,
                    snr_marginal: -1000.0,
                    smooth_coverage_colors: false,
                    hex_resolution_m: 250.0,
                    range_m: 1000.0,
                    angular_resolution_deg: 10.0,
                    visible_bounds: None,
                    best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
                    land_cover_config: LandCoverConfig {
                        enabled: false,
                        ..Default::default()
                    },
                    propagation: captured.clone(),
                    ambient_noise: AmbientNoiseConfig::default(),
                    terrain: terrain.clone(),
                    land_cover: land_cover.clone(),
                    cache: Arc::new(Mutex::new(CoverageCache::new(dir.path()))),
                    gpu: None,
                    use_gpu_acceleration: false,
                    lidar_storage: Default::default(),
                    cancel_flag: Arc::new(AtomicU64::new(1)),
                    version: 1,
                    is_height_study: false,
                    study_budget: None,
                    on_budget_exceeded: None,
                    on_missing_terrain: None,
                };
                // The run already owns its settings before the application changes.
                propagation::configure(PropagationSettings {
                    model: global_model,
                    ..Default::default()
                });
                let worker = std::thread::spawn(move || run.run(tx, Wake::noop()));
                let mut cells = Vec::new();
                let mut finished = false;
                while let Ok(update) = rx.recv_timeout(std::time::Duration::from_secs(30)) {
                    finished |= update.is_finished;
                    cells.extend(update.hexes.into_iter().map(|cell| {
                        assert!(!cell.unavailable_offline);
                        let (lat, lon) = cell.center();
                        (lat.to_bits(), lon.to_bits(), cell.snr_db)
                    }));
                }
                worker.join().unwrap();
                assert!(finished);
                assert!(!cells.is_empty());
                assert_eq!(
                    land_cover
                        .download_attempts
                        .load(std::sync::atomic::Ordering::Relaxed),
                    0
                );
                cells.sort_by_key(|cell| (cell.0, cell.1));
                outputs_by_global.push(cells);
            }
            assert_eq!(
                outputs_by_global[0], outputs_by_global[1],
                "{algorithm:?} changed with the global model"
            );
            assert!(
                outputs_by_global
                    .iter()
                    .all(|output| output == &outputs_by_global[0]),
                "{algorithm:?} changed with a later global model variant"
            );
            outputs_by_model.push(outputs_by_global.remove(0));
        }
        assert_ne!(
            outputs_by_model[0], outputs_by_model[1],
            "fixture must distinguish the two kernels"
        );
    }
}

#[test]
fn completed_partial_coverage_offers_a_dataset_and_retry_fills_the_holes() {
    for (algorithm, overlapping_nodes) in [
        (CoverageAlgorithm::VertexGrid, false),
        (CoverageAlgorithm::RadialSweep, false),
        (CoverageAlgorithm::VertexGrid, true),
        (CoverageAlgorithm::RadialSweep, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        write_tile(
            &dir.path().join("3dep13/USGS_13_n44w079.tif"),
            &[120.0, -999_999.0, -999_999.0, -999_999.0],
            Some("-999999"),
        );
        if overlapping_nodes {
            // A blank stripe between two surveyed sites. One node can
            // reach an endpoint whose path from the other crosses a gap.
            let mut encoder = TiffEncoder::new(
                std::fs::File::create(dir.path().join("3dep13/USGS_13_n44w079.tif")).unwrap(),
            )
            .unwrap();
            let mut image = encoder.new_image::<Gray32Float>(32, 32).unwrap();
            image
                .encoder()
                .write_tag(Tag::GdalNodata, "-999999")
                .unwrap();
            let pixels: Vec<f32> = (0..1024)
                .map(|i| {
                    if (14..=17).contains(&(i % 32)) {
                        -999_999.0
                    } else {
                        120.0
                    }
                })
                .collect();
            image.write_data(&pixels).unwrap();
        }
        // Already cached, but disabled until the user accepts the suggestion.
        write_tile(
            &dir.path()
                .join("glo30/Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif"),
            &[135.0; 4],
            None,
        );
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(dir.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        ));
        let land_cover = Arc::new(LandCoverManager::new(Some(dir.path().join("landcover"))));
        let cache = Arc::new(Mutex::new(CoverageCache::new(dir.path())));
        let (q, r) = crate::engine::site_finder::latlon_to_hex_global(43.254, -78.75, 250.0);
        let (lat, lon) = crate::engine::site_finder::hex_to_latlon_global(q, r, 250.0);
        let node = NodeProfile {
            id: 1,
            lat,
            lon,
            coverage_resolution_m: 250.0,
            ..Default::default()
        }
        .resolve(None);
        let mut nodes = vec![node.clone()];
        let (resolution, range) = if overlapping_nodes {
            nodes[0].lat = 43.5;
            nodes[0].lon = -78.62;
            nodes[0].coverage_resolution_m = 2500.0;
            let mut other = nodes[0].clone();
            other.id = 2;
            other.lon = -78.38;
            nodes.push(other);
            (2500.0, 20_000.0)
        } else {
            (250.0, 1000.0)
        };
        // Cold retry, warm recompute, then cache reuse: only the warm
        // computation should teach the ETA a solve rate.
        for (pass, retry) in [false, true, true, true].into_iter().enumerate() {
            if pass == 1 {
                let mut config = terrain.config();
                TerrainDataset::CopernicusGlo30.enable(&mut config);
                terrain.update_config(config);
            }
            let (tx, rx) = mpsc::sync_channel(4);
            let (notice_tx, notice_rx) = mpsc::channel();
            let mut propagation = PropagationSettings::default();
            propagation.itm_dsm.land_cover_blobs = false;
            let run = CoverageRun {
                shared_surface_context: Default::default(),
                nodes: nodes.clone(),
                is_preview: false,
                target_nodes: None,
                policy: if pass == 3 {
                    CoverageRunPolicy::Normal
                } else {
                    CoverageRunPolicy::Recompute
                },
                test_node: NodeProfile::default().resolve(None),
                mode: CoverageMode::TxCoverage,
                merge_mode: CoverageMergeMode::MaxFadeMargin,
                algorithm,
                frequency_mhz: 146.0,
                snr_threshold: -1000.0,
                best_unit_threshold: -1000.0,
                snr_good: 20.0,
                snr_fair: 10.0,
                snr_marginal: -1000.0,
                smooth_coverage_colors: false,
                hex_resolution_m: resolution,
                range_m: range,
                angular_resolution_deg: 10.0,
                visible_bounds: None,
                best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
                land_cover_config: LandCoverConfig {
                    enabled: false,
                    ..Default::default()
                },
                propagation,
                ambient_noise: AmbientNoiseConfig::default(),
                terrain: terrain.clone(),
                land_cover: land_cover.clone(),
                cache: cache.clone(),
                gpu: None,
                use_gpu_acceleration: false,
                lidar_storage: Default::default(),
                cancel_flag: Arc::new(AtomicU64::new(1)),
                version: 1,
                is_height_study: false,
                study_budget: None,
                on_budget_exceeded: None,
                on_missing_terrain: Some(Box::new(move |notice, nodes| {
                    assert_eq!(nodes.len(), if overlapping_nodes { 2 } else { 1 });
                    notice_tx.send(notice).unwrap();
                })),
            };
            let worker = std::thread::spawn(move || {
                // Each fixture gets its own sampling threads and tile caches.
                rayon::ThreadPoolBuilder::new()
                    .num_threads(2)
                    .build()
                    .unwrap()
                    .install(|| run.run(tx, Wake::noop()));
            });
            let mut cells = Vec::new();
            let mut finished = false;
            let mut prepared_before_solve = false;
            let mut saw_solve = false;
            while let Ok(update) = rx.recv_timeout(std::time::Duration::from_secs(30)) {
                if pass == 0
                    && let Some((_, stage, _)) = update.node_progress
                {
                    if stage == crate::node_work::NodeWorkStage::Fetching
                        || stage == crate::node_work::NodeWorkStage::PreparingProfiles
                    {
                        prepared_before_solve |= !saw_solve;
                    }
                    saw_solve |= stage == crate::node_work::NodeWorkStage::Solving;
                }
                if pass == 2 && update.is_finished {
                    let timing = update
                        .timing
                        .expect("a completed uncached solve trains the ETA");
                    assert!(timing.units > 0.0);
                    assert!(!timing.elapsed.is_zero());
                    assert_eq!(timing.key.algorithm, algorithm);
                    assert!(!timing.key.clutter);
                }
                if pass == 3 && update.is_finished {
                    assert!(
                        update.timing.is_none(),
                        "cache reuse must not train the solve rate"
                    );
                }
                cells.extend(update.hexes);
                finished |= update.is_finished;
            }
            worker.join().unwrap();
            assert!(finished, "{algorithm:?} did not finish");
            if pass == 0 {
                assert!(
                    prepared_before_solve,
                    "{algorithm:?} reported calculating while it was still acquiring profiles"
                );
            }
            assert!(
                cells.iter().any(|cell| !cell.unavailable_offline),
                "valid coverage must still render"
            );
            let missing = cells.iter().filter(|cell| cell.unavailable_offline).count();
            if retry {
                assert_eq!(missing, 0, "enabled GLO-30 must fill every gap");
                assert!(notice_rx.try_recv().is_err());
            } else {
                assert!(missing > 0, "disabled cached GLO-30 must not be used");
                // The blank area starts about 445 m south of the node.
                // A gap at the far end of a radial ray cannot invalidate
                // its fully surveyed inner paths.
                assert!(
                    overlapping_nodes
                        || cells
                            .iter()
                            .filter(|cell| {
                                let (lat, lon) = cell.center();
                                let dy = (lat - node.lat) * 111_000.0;
                                let dx = (lon - node.lon) * 111_000.0 * node.lat.to_radians().cos();
                                dx.hypot(dy) < 400.0
                            })
                            .all(|cell| !cell.unavailable_offline),
                    "{algorithm:?} lost valid inner coverage"
                );
                let notice = notice_rx.try_recv().unwrap();
                assert_eq!(notice.dataset, TerrainDataset::CopernicusGlo30);
                if overlapping_nodes {
                    assert!(
                        notice.unavailable_cells > missing,
                        "missing paths must be reported even where another node supplies coverage"
                    );
                } else {
                    assert_eq!(notice.unavailable_cells, missing);
                }
            }
            let cached_nodes = std::fs::read_dir(dir.path().join("coverage"))
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "rcov"))
                .count();
            assert_eq!(
                cached_nodes,
                if retry { nodes.len() } else { 0 },
                "incomplete per-node results must not be cached"
            );
        }
    }
}
