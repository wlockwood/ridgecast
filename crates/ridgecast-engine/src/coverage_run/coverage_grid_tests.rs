use super::*;

#[test]
fn exact_headless_node_grid_can_exceed_the_desktop_cell_budget() {
    let (lat, lon, range, radius) = (47.0, -122.0, 50_000.0, 100.0);
    assert!(NodeHexGrid::build_full(lat, lon, range, radius, || true).is_none());
    let grid = NodeHexGrid::build(lat, lon, range, radius, Some(400_000), || true).unwrap();
    assert!(grid.cells.len() > FULL_COVERAGE_CELL_BUDGET);
    assert!(grid.cells.len() <= 400_000);
}

#[test]
fn joint_handoff_preserves_ready_order_and_exits_on_producer_stop_or_cancel() {
    let current = AtomicU64::new(1);
    let generation = CoverageGeneration {
        current: &current,
        version: 1,
    };
    let results = Arc::new(JointCoverageResults::default());
    let producer = JointCoverageEndpoint(JointCoveragePass {
        results: results.clone(),
        produce: true,
    });
    results.publish(2, vec![3.0], &generation);
    results.publish(0, vec![1.0, 2.0], &generation);
    assert_eq!(results.next(&generation), Some((2, vec![3.0])));
    assert_eq!(results.next(&generation), Some((0, vec![1.0, 2.0])));
    drop(producer);
    assert_eq!(results.next(&generation), None);
    assert_eq!(results.state.lock().unwrap().bytes, 0);

    let stopped = Arc::new(JointCoverageResults::default());
    drop(JointCoverageEndpoint(JointCoveragePass {
        results: stopped.clone(),
        produce: false,
    }));
    stopped.publish(0, vec![1.0], &generation);
    assert!(stopped.state.lock().unwrap().pending.is_empty());
    current.store(2, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(JointCoverageResults::default().next(&generation), None);
}

#[test]
fn receiver_noise_memo_shares_parallel_and_fold_requests_but_tracks_radio_and_data() {
    use crate::engine::ambient_noise::ReceiverNoiseLocation;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let radio = crate::graph::models::NodeProfile::default().resolve(None);
    let other_radio = radio.clone();
    let location = ReceiverNoiseLocation {
        radio: &radio,
        coordinate: (47.0, -122.0),
    };
    let memo = CoverageReceiverNoise::default();
    let evaluations = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                assert_eq!(
                    memo.get_or_evaluate(location, 1, || {
                        evaluations.fetch_add(1, Ordering::Relaxed);
                        Some(-112.5)
                    }),
                    Some(-112.5)
                );
            });
        }
    });
    // Folding asks for the same receiver again; its histogram is retained.
    assert_eq!(
        memo.get_or_evaluate(location, 1, || unreachable!()),
        Some(-112.5)
    );
    assert_eq!(evaluations.load(Ordering::Relaxed), 1);
    assert_eq!(memo.get_or_evaluate(location, 2, || None), None);
    assert_eq!(memo.get_or_evaluate(location, 2, || unreachable!()), None);
    assert_eq!(
        memo.get_or_evaluate(
            ReceiverNoiseLocation {
                radio: &other_radio,
                ..location
            },
            1,
            || Some(-90.0)
        ),
        Some(-90.0)
    );
    assert_eq!(
        memo.get_or_evaluate(
            ReceiverNoiseLocation {
                coordinate: (47.001, -122.0),
                ..location
            },
            1,
            || Some(-95.0)
        ),
        Some(-95.0)
    );
}

#[test]
fn receiver_noise_memo_bounds_disjoint_grids_and_reserves_current_node() {
    use crate::engine::ambient_noise::ReceiverNoiseLocation;
    let radio = crate::graph::models::NodeProfile::default().resolve(None);
    let memo = CoverageReceiverNoise {
        max_entries: 2,
        ..Default::default()
    };
    for latitude in [47.0, 47.001, 47.002] {
        assert_eq!(
            memo.get_or_evaluate(
                ReceiverNoiseLocation {
                    radio: &radio,
                    coordinate: (latitude, -122.0)
                },
                1,
                || Some(latitude)
            ),
            Some(latitude)
        );
    }
    assert_eq!(
        memo.values.lock().unwrap().len(),
        2,
        "overflow is evaluated without retention"
    );
    memo.prepare_for_node(2);
    assert!(memo.values.lock().unwrap().is_empty());
    let point = ReceiverNoiseLocation {
        radio: &radio,
        coordinate: (48.0, -122.0),
    };
    assert_eq!(
        memo.get_or_evaluate(point, 1, || Some(-112.0)),
        Some(-112.0)
    );
    memo.prepare_for_node(1);
    assert_eq!(
        memo.get_or_evaluate(point, 1, || unreachable!()),
        Some(-112.0),
        "overlapping grids retain reuse when the next node fits"
    );
}

#[test]
fn preparation_includes_tiles_at_receiver_noise_rectangle_corners() {
    let noise = AmbientNoiseConfig {
        context_radius_m: 600.0,
        local_radius_m: 0.0,
        atmospheric: Some(crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(1, 0)),
        ..Default::default()
    };
    let jobs = LandCoverManager::coverage_preparation_keys(
        &[(
            47.0052,
            -121.9925,
            100.0 + coverage_land_cover_padding(&noise, noise.atmospheric.is_some()),
        )],
        &AtomicU64::new(1),
        1,
    );
    assert!(
        jobs[0].contains(&(-123, 46)),
        "southwest histogram corner needs this tile"
    );
}

#[test]
fn radial_samples_stay_inside_each_nodes_prepared_radius() {
    for latitude in [65.0, 47.0, -33.0] {
        let origin = (latitude, -122.0);
        for angle in [0.0, 45.0, 90.0, 180.0, 270.0] {
            let endpoint = coverage_radial_point(origin, angle, 10_000.0);
            let distance = crate::engine::terrain::haversine_distance_m(
                origin.0, origin.1, endpoint.0, endpoint.1,
            );
            assert!((distance - 10_000.0).abs() < 0.001);
        }
    }
}

#[test]
fn prepared_radial_profiles_cross_the_dateline_by_the_short_path() {
    let origin = (47.0, 179.99);
    let endpoint = coverage_radial_point(origin, 0.0, 10_000.0);
    assert!(endpoint.1 > 180.0);
    for index in 0..=10 {
        let point = coverage_profile_point([origin, endpoint], index as f64 / 10.0);
        assert!(point.1.abs() > 179.0);
        assert!(
            crate::engine::terrain::haversine_distance_m(origin.0, origin.1, point.0, point.1,)
                <= 10_000.001
        );
    }
}

#[test]
fn equal_margin_ownership_does_not_depend_on_download_completion_order() {
    let positions = std::collections::HashMap::from([(9, 0), (2, 1)]);
    assert_eq!(
        preferred_coverage_owner((12.0, 2), (12.0, 9), &positions),
        (12.0, 9)
    );
    assert_eq!(
        preferred_coverage_owner((12.0, 9), (12.0, 2), &positions),
        (12.0, 9)
    );
    assert_eq!(
        preferred_coverage_owner((12.0, 9), (13.0, 2), &positions),
        (13.0, 2)
    );
}

#[test]
fn atmospheric_reference_changes_both_directional_margins_at_actual_receivers() {
    use crate::engine::ambient_noise::{
        LandCoverAreaHistogram, NoiseFloorInput, calculate_noise_floor,
    };
    let mut node = crate::graph::models::NodeProfile::default().resolve(None);
    node.lat = -20.0;
    node.lon = -60.0;
    node.receiver_noise_figure_db = 4.0;
    let mut test_node = node.clone();
    test_node.lat = 80.0;
    test_node.lon = 0.0;
    test_node.receiver_noise_figure_db = 2.0;
    let point = (40.0, 165.0);
    let empty = LandCoverAreaHistogram::default();
    let noise = AmbientNoiseConfig {
        atmospheric: Some(crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(1, 0)),
        ..Default::default()
    };
    let floor = |location: crate::engine::ambient_noise::ReceiverNoiseLocation<'_>| {
        let radio = location.radio;
        calculate_noise_floor(
            NoiseFloorInput {
                receiver_coordinate: Some(location.coordinate),
                frequency_mhz: 25.0,
                receiver_noise_figure_db: radio.receiver_noise_figure_db,
                noise_equivalent_bandwidth_hz: radio.noise_equivalent_bandwidth_hz,
                equipment_configuration_id: &radio.equipment_configuration_id,
                mode: radio.noise_floor_mode,
                measurements: &radio.measured_noise_floors,
                local: &empty,
                context: None,
                population_density_per_km2: None,
                now_unix_seconds: 0,
            },
            &noise,
        )
        .complete_noise_floor_dbm()
        .unwrap_or(f64::NAN)
    };
    let tx = coverage_receiver_location(CoverageMode::TxCoverage, &node, &test_node, point);
    let rx = coverage_receiver_location(CoverageMode::RxCoverage, &node, &test_node, point);
    assert_eq!(tx.coordinate, point);
    assert_eq!(rx.coordinate, (node.lat, node.lon));
    assert!(std::ptr::eq(tx.radio, &test_node));
    assert!(std::ptr::eq(rx.radio, &node));
    let legacy = AmbientNoiseConfig::default();
    for location in [tx, rx] {
        assert_eq!(
            coverage_receiver_reference(location, legacy.atmospheric.is_some(), |_| panic!(
                "absent option must perform no receiver sampling"
            ))
            .to_bits(),
            location.radio.rx_sensitivity_dbm.to_bits()
        );
    }
    let tx_reference = coverage_receiver_reference(tx, noise.atmospheric.is_some(), floor);
    let rx_reference = coverage_receiver_reference(rx, noise.atmospheric.is_some(), floor);
    let received = -100.0;
    let (_, raw) = crate::two_way_coverage::same_site_margins(
        &[CoverageNodeMargin {
            node_index: 0,
            fade_margin_db: (received - tx_reference) as f32,
        }],
        &[CoverageNodeMargin {
            node_index: 0,
            fade_margin_db: (received - rx_reference) as f32,
        }],
    );
    assert_ne!(
        raw[0].tx_margin_db,
        Some((received - test_node.rx_sensitivity_dbm) as f32)
    );
    assert_ne!(
        raw[0].rx_margin_db,
        Some((received - node.rx_sensitivity_dbm) as f32)
    );
    assert_eq!(raw[0].tx_margin_db, Some((received - floor(tx)) as f32));
    assert_eq!(raw[0].rx_margin_db, Some((received - floor(rx)) as f32));
    let wrong = crate::engine::ambient_noise::ReceiverNoiseLocation {
        radio: &test_node,
        coordinate: (test_node.lat, test_node.lon),
    };
    assert!(
        (tx_reference - floor(wrong)).abs() > 0.01,
        "template geography must not stand in for the receiver point"
    );
}

/// One node's coverage-cache key must not move when the rest of the
/// selection does. This is the whole point of splitting the node grid from
/// the merged grid, and it is what keeps a node that already has coverage
/// from being recalculated the moment a neighbour is selected — or, worse,
/// deselected, which used to invalidate everything left behind.
///
/// The type system carries most of the guarantee: `res_m` on
/// `CoverageCacheInputs` is a `NodeGridResolution`, and the only thing that
/// mints one is [`node_grid_resolution_m`], whose arguments do not include
/// anything about the run. This pins the rest: that the function really is
/// constant across selections, and that the merged grid — which does move
/// with the selection — never leaks into it.
#[test]
fn a_nodes_grid_ignores_the_rest_of_the_selection() {
    let range_m = 30_000.0;
    let requested = 50.0;
    let node_res = node_grid_resolution_m(range_m, requested);

    // Every one of these stands for a different selection around the same
    // node: alone, with a neighbour, with a distant node, in a large run.
    for (bb_area, node_count) in [
        (4.0 * range_m * range_m, 1usize),
        (9.0 * range_m * range_m, 2),
        (400.0 * range_m * range_m, 3),
        (2500.0 * range_m * range_m, 24),
    ] {
        let max_hexes = (FULL_COVERAGE_CELL_BUDGET as f64)
            .min(MAX_RETAINED_COVERAGE_MARGINS / node_count as f64);
        let merged = merged_grid_resolution_m(bb_area, requested, node_res.meters(), max_hexes);
        assert_eq!(
            node_grid_resolution_m(range_m, requested),
            node_res,
            "the node grid moved for a selection of {node_count} over {bb_area} m²",
        );
        assert!(
            merged >= node_res.meters(),
            "merged grid {merged} is finer than the node grid {} it samples",
            node_res.meters(),
        );
    }
}

/// The merged grid is where a bound that depends on the whole run belongs,
/// and it still has to hold: the run draws one polygon per merged cell, so
/// an unbounded cell count is an unbounded allocation.
#[test]
fn the_merged_grid_still_bounds_the_cells_a_run_draws() {
    let requested = 50.0;
    for (bb_area, node_count) in [(3.6e9, 1usize), (4.0e10, 12), (2.5e11, 60)] {
        let max_hexes = (FULL_COVERAGE_CELL_BUDGET as f64)
            .min(MAX_RETAINED_COVERAGE_MARGINS / node_count as f64);
        let node_res = node_grid_resolution_m(30_000.0, requested);
        let merged = merged_grid_resolution_m(bb_area, requested, node_res.meters(), max_hexes);
        let cells = bb_area / (HEX_AREA_PER_RADIUS_SQUARED * merged * merged);
        assert!(
            cells <= max_hexes * 1.001,
            "{cells} cells over a {bb_area} m² run exceeds the {max_hexes} bound",
        );
    }
}

#[test]
fn coverage_map_minimum_accounts_for_range_overrides_and_comparison_budget() {
    let mut radio = crate::graph::models::NodeProfile {
        lat: 0.0,
        lon: 0.0,
        ..Default::default()
    }
    .resolve(None);
    let minimum =
        |nodes: &[ResolvedNodeProfile], mode| coverage_grid_limits(nodes, 250.0, mode, false, None);
    let small = minimum(
        std::slice::from_ref(&radio),
        CoverageMergeMode::MaxFadeMargin,
    );
    assert_eq!(small.min_map_radius_m, MIN_COVERAGE_HEX_RADIUS_M);

    radio.coverage_range_m = Some(30_000.0);
    let nodes = vec![radio; 40];
    let full = minimum(&nodes, CoverageMergeMode::MaxFadeMargin);
    let comparison = minimum(&nodes, CoverageMergeMode::Redundancy);

    let footprint_m2 = (2.0_f64 * 30_000.0).powi(2);
    let expected = (footprint_m2 / (250_000.0 * HEX_AREA_PER_RADIUS_SQUARED)).sqrt();
    assert!((full.min_map_radius_m - expected).abs() < 1e-10);
    assert_eq!(full.min_node_radius_m, comparison.min_node_radius_m);
    assert!(comparison.min_map_radius_m > full.min_map_radius_m);
}

/// A node small enough to fit its own cell budget is computed at exactly
/// the resolution the user asked for. Coarsening one of those would be a
/// silent quality loss.
#[test]
fn a_small_node_is_computed_at_the_requested_resolution() {
    assert_eq!(node_grid_resolution_m(5_000.0, 50.0).meters(), 50.0);
    assert_eq!(node_grid_resolution_m(30_000.0, 500.0).meters(), 500.0);
    assert_eq!(node_grid_resolution_m(250.0, 0.5).meters(), 1.0);
}

#[test]
fn slider_bounds_follow_the_single_radio_grid_as_range_changes() {
    let radio = crate::graph::models::NodeProfile {
        lat: 38.0,
        lon: -122.0,
        ..Default::default()
    }
    .resolve(None);
    let mut previous = 0.0..=0.0;
    for range_m in [100.0, 250.0, 30_000.0, 500_000.0] {
        let slider = single_radio_hex_radius_bounds_m(range_m);
        let limits = coverage_grid_limits(
            std::slice::from_ref(&radio),
            range_m,
            CoverageMergeMode::MaxFadeMargin,
            false,
            None,
        );
        assert!((*slider.start() - limits.min_map_radius_m).abs() < 1e-10);
        assert!(*slider.start() <= *slider.end() && *slider.end() <= range_m);
        assert!(slider.start() >= previous.start() && slider.end() > previous.end());
        previous = slider;
    }
}

#[test]
fn node_hex_grid_index_of_matches_hashmap() {
    let grid = NodeHexGrid::build_full(43.5, -78.5, 5_000.0, 250.0, || true).unwrap();
    let expected: std::collections::HashMap<(i32, i32), usize> = grid
        .cells
        .iter()
        .enumerate()
        .map(|(idx, &(q, r, _, _))| ((q, r), idx))
        .collect();
    for (&(q, r), &idx) in &expected {
        assert_eq!(grid.index_of(q, r), Some(idx));
    }
    assert_eq!(grid.index_of(i32::MAX, i32::MAX), None);
    assert_eq!(grid.index_of(i32::MIN, i32::MIN), None);
    let first = grid.cells[0];
    assert_eq!(grid.index_of(first.0, first.1 - 1), None);
}

#[test]
fn cached_coverage_matches_uncached_and_only_prepares_when_needed() {
    use crate::calc_phases::CalcPhase;
    use crate::engine::terrain::TerrainManagerConfig;
    use crate::graph::models::NodeProfile;
    use std::sync::mpsc;

    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let terrain_path = dir.path().join("3dep13/USGS_13_n44w079.tif");
    std::fs::create_dir_all(terrain_path.parent().unwrap()).unwrap();
    let mut encoder =
        tiff::encoder::TiffEncoder::new(std::fs::File::create(&terrain_path).unwrap()).unwrap();
    encoder
        .new_image::<tiff::encoder::colortype::Gray32Float>(4, 4)
        .unwrap()
        .write_data(&[120.0; 16])
        .unwrap();
    drop(encoder);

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
    let land_cover = Arc::new(LandCoverManager::new(Some(dir.path().join("landcover"))));
    tiff::encoder::TiffEncoder::new(
        std::fs::File::create(land_cover.cache_dir().join("nlcd_n43_w079.tif")).unwrap(),
    )
    .unwrap()
    .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
    .unwrap()
    .write_data(&[41; 4])
    .unwrap();
    let cache = Arc::new(Mutex::new(CoverageCache::new(dir.path())));

    let mut node_a = NodeProfile {
        id: 1,
        lat: 43.5,
        lon: -78.5,
        antenna_height_agl: Some(20.0),
        ..Default::default()
    }
    .resolve(None);
    node_a.coverage_resolution_m = 250.0;
    let mut node_b = node_a.clone();
    node_b.id = 2;
    node_b.lon = -78.49;

    for (coarse_run, measured, nodes, hex_res) in [
        (false, false, vec![node_a.clone()], 250.0),
        (true, false, vec![node_a.clone(), node_b], 500.0),
        (false, true, vec![node_a], 250.0),
    ] {
        let mut propagation = PropagationSettings::default();
        propagation.itm_dsm.land_cover_blobs = measured;
        // A missing catalog source exercises fallback without changing
        // the process-wide download policy or contacting a provider.
        propagation.itm_dsm.catalog_source_id =
            measured.then(|| "coverage-fallback-test-source".into());
        let make_run = |policy: CoverageRunPolicy| CoverageRun {
            shared_surface_context: Default::default(),
            nodes: nodes.clone(),
            is_preview: false,
            target_nodes: None,
            policy,
            test_node: NodeProfile::default().resolve(None),
            mode: CoverageMode::TxCoverage,
            merge_mode: CoverageMergeMode::MaxFadeMargin,
            algorithm: CoverageAlgorithm::VertexGrid,
            frequency_mhz: 146.0,
            snr_threshold: -1000.0,
            best_unit_threshold: -1000.0,
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marginal: -1000.0,
            smooth_coverage_colors: false,
            hex_resolution_m: hex_res,
            range_m: 1_500.0,
            angular_resolution_deg: 10.0,
            visible_bounds: None,
            best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
            land_cover_config: LandCoverConfig {
                enabled: false,
                ..Default::default()
            },
            propagation: propagation.clone(),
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
            on_missing_terrain: None,
        };

        // Warm cache via Recompute.
        let (tx1, rx1) = mpsc::sync_channel(64);
        let run1 = make_run(CoverageRunPolicy::Recompute);
        let worker1 = std::thread::spawn(move || run1.run(tx1, Wake::noop()));
        let mut uncached_cells: Vec<(i64, i64, f64)> = Vec::new();
        let mut uncached_finished = false;
        while let Ok(update) = rx1.recv_timeout(std::time::Duration::from_secs(30)) {
            for cell in update.hexes {
                let (lat, lon) = cell.center();
                uncached_cells.push((
                    (lat * 1e6).round() as i64,
                    (lon * 1e6).round() as i64,
                    cell.snr_db,
                ));
            }
            uncached_finished |= update.is_finished;
        }
        worker1.join().unwrap();
        assert!(uncached_finished);
        assert!(!uncached_cells.is_empty());

        if !coarse_run && !measured {
            let (packet_tx, packet_rx) = mpsc::sync_channel(64);
            let mut packet_run = make_run(CoverageRunPolicy::Normal);
            packet_run.merge_mode = CoverageMergeMode::BestUnit;
            packet_run.is_height_study = true;
            let worker = std::thread::spawn(move || {
                packet_run.run_packet_delivery(packet_tx);
            });
            let updates: Vec<_> = packet_rx.into_iter().collect();
            worker.join().unwrap();
            let finished = updates.iter().find(|update| update.is_finished).unwrap();
            assert!(
                !finished.solved_new_coverage,
                "packet delivery should reuse compatible ordinary coverage"
            );
            let mut packet_cells: Vec<_> = updates
                .iter()
                .flat_map(|update| &update.hexes)
                .map(|cell| {
                    let (lat, lon) = cell.center();
                    (
                        (lat * 1e6).round() as i64,
                        (lon * 1e6).round() as i64,
                        cell.snr_db,
                    )
                })
                .collect();
            packet_cells.sort_by_key(|cell| (cell.0, cell.1));
            uncached_cells.sort_by_key(|cell| (cell.0, cell.1));
            assert_eq!(packet_cells, uncached_cells);
        }

        if !coarse_run && !measured {
            // Same geometry and radio power but a new carrier must miss the
            // old cache and produce a different signal field.
            let (tx, rx) = mpsc::sync_channel(64);
            let mut retuned = make_run(CoverageRunPolicy::Normal);
            retuned.nodes[0].radio.frequency_hz = Some(145_000_000);
            retuned.nodes[0].radio.site = Some(42);
            let worker = std::thread::spawn(move || retuned.run(tx, Wake::noop()));
            let updates: Vec<_> = rx.into_iter().collect();
            worker.join().unwrap();
            assert!(
                updates
                    .iter()
                    .any(|u| u.is_finished && u.solved_new_coverage)
            );
            let mut changed: Vec<_> = updates
                .iter()
                .flat_map(|u| &u.hexes)
                .map(|cell| {
                    let (lat, lon) = cell.center();
                    (
                        (lat * 1e6).round() as i64,
                        (lon * 1e6).round() as i64,
                        cell.snr_db,
                    )
                })
                .collect();
            changed.sort_by_key(|c| (c.0, c.1));
            assert!(!changed.is_empty());
            assert_ne!(changed, uncached_cells);
        }

        // The normal run reuses the same cells. A missing measured surface
        // still needs another preparation attempt before fallback reuse.
        let (tx2, rx2) = mpsc::sync_channel(64);
        let run2 = make_run(CoverageRunPolicy::Normal);
        let worker2 = std::thread::spawn(move || run2.run(tx2, Wake::noop()));
        let mut cached_cells: Vec<(i64, i64, f64)> = Vec::new();
        let mut skipped_phases = Vec::new();
        let mut solve_stages = Vec::new();
        let mut planned_surfaces = false;
        let mut finished = false;
        let mut solved_new = true;
        while let Ok(update) = rx2.recv_timeout(std::time::Duration::from_secs(30)) {
            if let Some((_, stage, _)) = update.node_progress {
                solve_stages.push(stage);
            }
            for phase in update.phases {
                if phase.is_skipped() {
                    skipped_phases.push(phase.phase);
                } else if phase.phase == CalcPhase::PlanningSurfaces {
                    planned_surfaces = true;
                }
            }
            for cell in update.hexes {
                let (lat, lon) = cell.center();
                cached_cells.push((
                    (lat * 1e6).round() as i64,
                    (lon * 1e6).round() as i64,
                    cell.snr_db,
                ));
            }
            if update.is_finished {
                finished = true;
                solved_new = update.solved_new_coverage;
            }
        }
        worker2.join().unwrap();
        assert!(finished, "coarse_run={coarse_run}");
        assert!(!solved_new, "coarse_run={coarse_run}, measured={measured}");
        assert_eq!(planned_surfaces, measured);
        if measured {
            use crate::node_work::NodeWorkStage;
            assert!(!solve_stages.iter().any(|stage| matches!(
                stage,
                NodeWorkStage::PreparingProfiles | NodeWorkStage::Solving
            )));
        } else {
            assert!(solve_stages.is_empty(), "{solve_stages:?}");
            for phase in [
                CalcPhase::FetchingTerrain,
                CalcPhase::PlanningSurfaces,
                CalcPhase::FetchingLidar,
                CalcPhase::BuildingSurfaces,
                CalcPhase::SamplingTerrain,
                CalcPhase::SolvingCoverage,
            ] {
                assert!(
                    skipped_phases.contains(&phase),
                    "missing skipped phase {phase:?}"
                );
            }
        }
        uncached_cells.sort_by_key(|&(lat, lon, _)| (lat, lon));
        cached_cells.sort_by_key(|&(lat, lon, _)| (lat, lon));
        assert_eq!(uncached_cells, cached_cells);
    }
}

#[test]
fn corrupt_cache_payload_header_hit_falls_back_to_uncached_solve() {
    use crate::engine::terrain::TerrainManagerConfig;
    use crate::graph::models::NodeProfile;
    use std::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let terrain_path = dir.path().join("3dep13/USGS_13_n44w079.tif");
    std::fs::create_dir_all(terrain_path.parent().unwrap()).unwrap();
    let mut encoder =
        tiff::encoder::TiffEncoder::new(std::fs::File::create(&terrain_path).unwrap()).unwrap();
    encoder
        .new_image::<tiff::encoder::colortype::Gray32Float>(4, 4)
        .unwrap()
        .write_data(&[120.0; 16])
        .unwrap();
    drop(encoder);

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
    let land_cover = Arc::new(LandCoverManager::new(Some(dir.path().join("landcover"))));
    let cache = Arc::new(Mutex::new(CoverageCache::new(dir.path())));
    let node = NodeProfile {
        id: 7,
        lat: 43.5,
        lon: -78.5,
        antenna_height_agl: Some(20.0),
        ..Default::default()
    }
    .resolve(None);

    let mut propagation = PropagationSettings::default();
    propagation.itm_dsm.land_cover_blobs = false;
    let make_run = || CoverageRun {
        shared_surface_context: Default::default(),
        nodes: vec![node.clone()],
        is_preview: false,
        target_nodes: None,
        policy: CoverageRunPolicy::Normal,
        test_node: NodeProfile::default().resolve(None),
        mode: CoverageMode::TxCoverage,
        merge_mode: CoverageMergeMode::MaxFadeMargin,
        algorithm: CoverageAlgorithm::VertexGrid,
        frequency_mhz: 146.0,
        snr_threshold: -1000.0,
        best_unit_threshold: -1000.0,
        snr_good: 20.0,
        snr_fair: 10.0,
        snr_marginal: -1000.0,
        smooth_coverage_colors: false,
        hex_resolution_m: 250.0,
        range_m: 1_000.0,
        angular_resolution_deg: 10.0,
        visible_bounds: None,
        best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
        land_cover_config: LandCoverConfig {
            enabled: false,
            ..Default::default()
        },
        propagation: propagation.clone(),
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
        on_missing_terrain: None,
    };

    // Populate cache on disk.
    let (tx1, rx1) = mpsc::sync_channel(64);
    let run1 = make_run();
    let worker1 = std::thread::spawn(move || run1.run(tx1, Wake::noop()));
    while let Ok(update) = rx1.recv_timeout(std::time::Duration::from_secs(30)) {
        if update.is_finished {
            break;
        }
    }
    worker1.join().unwrap();

    // Corrupt the compressed payload past the header so probe_cache_header
    // succeeds in preflight, then read_cache fails during parallel batch fold.
    let rcov = std::fs::read_dir(dir.path().join("coverage"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().and_then(|s| s.to_str()) == Some("rcov"))
        .expect("cached .rcov file");
    let mut bytes = std::fs::read(&rcov).unwrap();
    assert!(bytes.len() > 82);
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    std::fs::write(&rcov, &bytes).unwrap();

    let (tx2, rx2) = mpsc::sync_channel(64);
    let run2 = make_run();
    let worker2 = std::thread::spawn(move || run2.run(tx2, Wake::noop()));
    let mut saw_queued = false;
    let mut saw_solving = false;
    let mut solved_new = false;
    let mut finished = false;
    let mut hex_count = 0usize;
    while let Ok(update) = rx2.recv_timeout(std::time::Duration::from_secs(30)) {
        if let Some((_, stage, _)) = update.node_progress {
            if stage == crate::node_work::NodeWorkStage::Queued {
                saw_queued = true;
            }
            if stage == crate::node_work::NodeWorkStage::Solving {
                saw_solving = true;
            }
        }
        hex_count += update.hexes.len();
        if update.is_finished {
            finished = true;
            solved_new = update.solved_new_coverage;
        }
    }
    worker2.join().unwrap();
    assert!(finished);
    assert!(solved_new, "corrupt payload fallback must solve cleanly");
    assert!(saw_queued);
    assert!(saw_solving);
    assert!(hex_count > 0);
}

fn write_test_f32_tiff(path: &std::path::Path, value: f32) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut encoder =
        tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
    encoder
        .new_image::<tiff::encoder::colortype::Gray32Float>(4, 4)
        .unwrap()
        .write_data(&[value; 16])
        .unwrap();
}

#[test]
fn terrain_and_coverage_profiles_wrap_antimeridian_consistently() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let dir = tempfile::tempdir().unwrap();
    write_test_f32_tiff(
        &dir.path()
            .join("glo30/Copernicus_DSM_COG_10_N00_00_E179_00_DEM.tif"),
        100.0,
    );
    write_test_f32_tiff(
        &dir.path()
            .join("glo30/Copernicus_DSM_COG_10_N00_00_W180_00_DEM.tif"),
        200.0,
    );
    let terrain = TerrainManager::with_config_prepared(
        Some(dir.path().to_owned()),
        crate::engine::terrain::TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_gedtm30: false,
            enable_glo30: true,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        },
    );
    let samples = terrain.generate_profile_samples(0.5, 179.9, 0.5, -179.9, 3, None, 0);
    assert_eq!(
        samples.iter().map(|s| s.elevation_m).collect::<Vec<_>>(),
        vec![100.0, 200.0, 200.0]
    );
    let midpoint = coverage_profile_point([(0.5, 179.9), (0.5, -179.9)], 0.5);
    assert_eq!(midpoint, (0.5, -180.0));
}

fn write_test_u8_tiff(path: &std::path::Path, value: u8) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut encoder =
        tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
    encoder
        .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
        .unwrap()
        .write_data(&[value; 4])
        .unwrap();
}

struct TestRunResult {
    cells: Vec<(i64, i64, f64)>,
    solved_new: bool,
    planned_surfaces: bool,
    skipped_phases: Vec<crate::calc_phases::CalcPhase>,
    stages: Vec<crate::node_work::NodeWorkStage>,
    outcome: Option<crate::jobs::CoverageOutcome>,
}

fn run_and_collect(run: CoverageRun) -> TestRunResult {
    let (tx, rx) = std::sync::mpsc::sync_channel(64);
    let worker = std::thread::spawn(move || run.run(tx, Wake::noop()));
    let mut cells = Vec::new();
    let mut skipped_phases = Vec::new();
    let mut stages = Vec::new();
    let mut planned_surfaces = false;
    let mut solved_new = false;
    let mut finished = false;
    let mut outcome = None;
    while let Ok(update) = rx.recv_timeout(std::time::Duration::from_secs(30)) {
        if let Some((_, stage, _)) = update.node_progress {
            stages.push(stage);
        }
        for phase in update.phases {
            if phase.is_skipped() {
                skipped_phases.push(phase.phase);
            } else if phase.phase == crate::calc_phases::CalcPhase::PlanningSurfaces {
                planned_surfaces = true;
            }
        }
        for cell in update.hexes {
            let (lat, lon) = cell.center();
            cells.push((
                (lat * 1e6).round() as i64,
                (lon * 1e6).round() as i64,
                cell.snr_db,
            ));
        }
        if update.is_finished {
            finished = true;
            solved_new = update.solved_new_coverage;
            outcome = update.outcome;
        }
    }
    worker.join().unwrap();
    assert!(finished);
    assert!(
        !planned_surfaces
            || !skipped_phases.contains(&crate::calc_phases::CalcPhase::PlanningSurfaces)
    );
    cells.sort_by_key(|&(lat, lon, _)| (lat, lon));
    TestRunResult {
        cells,
        solved_new,
        planned_surfaces,
        skipped_phases,
        stages,
        outcome,
    }
}

#[test]
#[ignore = "downloads public GEDTM30 and GLO-30 tiles for link and coverage"]
fn live_modeled_global_link_and_coverage_restore_offline() {
    use crate::engine::terrain::{ElevationSource, TerrainManagerConfig};
    use crate::graph::models::NodeProfile;
    use std::sync::atomic::AtomicBool;
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    crate::engine::download_tracker::set_offline(false);
    let dir = tempfile::tempdir().unwrap();
    let config = TerrainManagerConfig {
        enable_3dep: false,
        enable_3dep_s3_mirror: false,
        enable_gedtm30: true,
        enable_glo30: true,
        enable_legacy_skadi_fallback: false,
        ..Default::default()
    };
    let terrain = Arc::new(TerrainManager::with_config(
        Some(dir.path().to_path_buf()),
        config.clone(),
    ));
    let land_cover = Arc::new(LandCoverManager::new(Some(dir.path().join("landcover"))));
    let cover_config = LandCoverConfig {
        enabled: false,
        ..Default::default()
    };
    let mut propagation = PropagationSettings::default();
    propagation.itm_dsm.coarse_global_obstruction = true;
    let mut a = NodeProfile {
        id: 11,
        lat: 35.75,
        lon: 139.25,
        antenna_height_agl: Some(20.0),
        ..Default::default()
    }
    .resolve(None);
    a.coverage_resolution_m = 250.0;
    let mut b = a.clone();
    b.id = 12;
    b.lon += 0.001;
    a.node_type = crate::graph::models::NodeType::Repeater;
    b.node_type = crate::graph::models::NodeType::Repeater;
    let cancel = Arc::new(AtomicBool::new(false));
    let link = crate::link_eval::prepare_link_profile_with_settings(
        &a,
        &b,
        146.0,
        &terrain,
        &land_cover,
        &cover_config,
        &propagation,
        &cancel,
    )
    .expect("online link");
    assert_eq!(
        terrain.get_elevation_sample_blocking(a.lat, a.lon).source,
        ElevationSource::Gedtm30
    );
    assert!(
        link.provenance.modeled_global_obstruction_used,
        "online link must use the paired models"
    );
    crate::engine::download_tracker::set_offline(true);
    let restored = Arc::new(TerrainManager::with_config(
        Some(dir.path().to_path_buf()),
        TerrainManagerConfig {
            downloads_offline: true,
            ..config
        },
    ));
    let restored_link = crate::link_eval::prepare_link_profile_with_settings(
        &a,
        &b,
        146.0,
        &restored,
        &land_cover,
        &cover_config,
        &propagation,
        &cancel,
    )
    .expect("offline link");
    assert!(restored_link.provenance.modeled_global_obstruction_used);
    assert_eq!(link.clutter_profile, restored_link.clutter_profile);
    let (sender, receiver) = std::sync::mpsc::channel();
    crate::link_solve::LinkSolve {
        cache: None,
        nodes: vec![a.clone(), b.clone()],
        target: None,
        frequency_mhz: 146.0,
        snr_marginal_db: -1000.0,
        ambient_noise: Default::default(),
        propagation: propagation.clone(),
        land_cover_config: cover_config.clone(),
        terrain: restored.clone(),
        land_cover: land_cover.clone(),
        population: Arc::new(crate::engine::population::PopulationManager::with_sources(
            Some(dir.path().join("population")),
            Vec::new(),
        )),
        lidar_storage: Default::default(),
        population_data_revision: 0,
        propagation_status: "modeled witness".into(),
        cancel: None,
        saved_links: None,
    }
    .run(sender, Wake::noop());
    let links: Vec<_> = receiver
        .try_iter()
        .flat_map(|message| match message {
            crate::jobs::CalcMessage::PartialResult(links) => links,
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(
        links.len(),
        2,
        "network optimizer must solve both directions"
    );
    for (source, target) in [(a.id, b.id), (b.id, a.id)] {
        let result = links
            .iter()
            .find(|link| link.source_id == source && link.target_id == target)
            .expect("directed link");
        assert!(
            result.provenance.modeled_global_obstruction_used,
            "optimized direction must use the paired models"
        );
    }
    let make_run = |algorithm| CoverageRun {
        shared_surface_context: Default::default(),
        nodes: vec![a.clone()],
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
        range_m: 500.0,
        angular_resolution_deg: 10.0,
        visible_bounds: None,
        best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
        land_cover_config: cover_config.clone(),
        propagation: propagation.clone(),
        ambient_noise: AmbientNoiseConfig::default(),
        terrain: restored.clone(),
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
    for algorithm in [
        CoverageAlgorithm::VertexGrid,
        CoverageAlgorithm::RadialSweep,
    ] {
        let coverage = run_and_collect(make_run(algorithm));
        assert!(!coverage.cells.is_empty());
        assert!(
            coverage.outcome.unwrap().modeled_obstruction_paths > 0,
            "offline coverage must use paired models"
        );
    }
    let gpu = crate::engine::gpu::GpuEngine::new()
        .expect("GPU preview witness needs a working GPU adapter");
    eprintln!("GPU radial preview adapter: {}", gpu.identity());
    let mut cpu_preview = make_run(CoverageAlgorithm::RadialSweep);
    cpu_preview.is_preview = true;
    let cpu_coverage = run_and_collect(cpu_preview);
    let mut preview = make_run(CoverageAlgorithm::RadialSweep);
    preview.is_preview = true;
    preview.gpu = Some(Arc::new(gpu));
    preview.use_gpu_acceleration = true;
    let before = TEST_RADIAL_GPU_DISPATCHES.load(std::sync::atomic::Ordering::Relaxed);
    let gpu_coverage = run_and_collect(preview);
    assert!(!gpu_coverage.cells.is_empty());
    assert_eq!(
        cpu_coverage
            .cells
            .iter()
            .map(|&(lat, lon, _)| (lat, lon))
            .collect::<Vec<_>>(),
        gpu_coverage
            .cells
            .iter()
            .map(|&(lat, lon, _)| (lat, lon))
            .collect::<Vec<_>>(),
        "CPU and GPU must cover the same preview cells"
    );
    assert!(
        cpu_coverage
            .cells
            .iter()
            .chain(&gpu_coverage.cells)
            .all(|(_, _, snr)| snr.is_finite())
    );
    assert!(gpu_coverage.outcome.unwrap().modeled_obstruction_paths > 0);
    assert!(
        TEST_RADIAL_GPU_DISPATCHES.load(std::sync::atomic::Ordering::Relaxed) > before,
        "real GPU radial dispatch must execute"
    );
}

#[test]
fn missing_japan_land_cover_reports_surface_fallback() {
    use crate::engine::terrain::TerrainManagerConfig;
    use crate::graph::models::NodeProfile;

    // Surface and land-cover fetches also consult the global download control.
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let dir = tempfile::tempdir().unwrap();
    write_test_f32_tiff(
        &dir.path()
            .join("glo30/Copernicus_DSM_COG_10_N35_00_E139_00_DEM.tif"),
        120.0,
    );
    let terrain = Arc::new(TerrainManager::with_config_prepared(
        Some(dir.path().to_path_buf()),
        TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: true,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        },
    ));
    let land_cover = Arc::new(LandCoverManager::new(Some(dir.path().join("landcover"))));
    let cache = Arc::new(Mutex::new(CoverageCache::new(dir.path())));

    let mut node = NodeProfile {
        id: 11,
        lat: 35.5,
        lon: 139.5,
        antenna_height_agl: Some(20.0),
        ..Default::default()
    }
    .resolve(None);
    node.coverage_resolution_m = 250.0;

    let mut propagation = PropagationSettings::default();
    propagation.itm_dsm.land_cover_blobs = true;
    propagation.itm_dsm.catalog_source_id = Some("coverage-fallback-test-source".into());

    let make_run = |policy: CoverageRunPolicy| CoverageRun {
        shared_surface_context: Default::default(),
        nodes: vec![node.clone()],
        is_preview: false,
        target_nodes: None,
        policy,
        test_node: NodeProfile::default().resolve(None),
        mode: CoverageMode::TxCoverage,
        merge_mode: CoverageMergeMode::MaxFadeMargin,
        algorithm: CoverageAlgorithm::VertexGrid,
        frequency_mhz: 146.0,
        snr_threshold: -1000.0,
        best_unit_threshold: -1000.0,
        snr_good: 20.0,
        snr_fair: 10.0,
        snr_marginal: -1000.0,
        smooth_coverage_colors: false,
        hex_resolution_m: 250.0,
        range_m: 1_500.0,
        angular_resolution_deg: 10.0,
        visible_bounds: None,
        best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
        land_cover_config: LandCoverConfig {
            enabled: false,
            ..Default::default()
        },
        propagation: propagation.clone(),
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
        on_missing_terrain: None,
    };

    let first = run_and_collect(make_run(CoverageRunPolicy::Recompute));
    assert!(first.solved_new);
    assert!(!first.cells.is_empty());
    assert_eq!(first.outcome.unwrap().surface_fallback_radios, 1);

    let second = run_and_collect(make_run(CoverageRunPolicy::Normal));
    assert_eq!(second.outcome.unwrap().surface_fallback_radios, 1);
    assert_eq!(first.cells, second.cells);
}

#[test]
fn confirmed_uncovered_and_offline_fallback_nodes_hit_preflight_cache_and_recompute_retries() {
    use crate::calc_phases::CalcPhase;
    use crate::engine::lidar::sources::{SourceCatalog, TestCatalogRestore};
    use crate::engine::terrain::TerrainManagerConfig;
    use crate::graph::models::NodeProfile;

    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let _root = crate::engine::lidar::cache::TestRootRestore::replace(dir.path());
    crate::engine::itm_dsm::clear_uncovered_surfaces();

    // Install an automatic catalog whose sole regional source lies far away,
    // so RequestPlan::resolve returns NoAcquisitionCoverage deterministically
    // with no network calls.
    let mut catalog = SourceCatalog::parse(include_str!(concat!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
        "/resources/sources/lidar_sources.json"
    )))
    .unwrap();
    let mut distant = catalog.source("microsoft-3dep-copc").unwrap().clone();
    distant.id = "distant-test-region".into();
    distant.name = "distant-test-region".into();
    distant.coverage.bbox = Some([10.0, 10.0, 11.0, 11.0]);
    distant.coverage.regions.clear();
    catalog.default_source_id = distant.id.clone();
    catalog.sources = vec![distant];
    catalog.states.clear();
    let _catalog = TestCatalogRestore::replace(catalog);

    write_test_f32_tiff(&dir.path().join("3dep13/USGS_13_n44w079.tif"), 120.0);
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
    let land_cover = Arc::new(LandCoverManager::new(Some(dir.path().join("landcover"))));
    write_test_u8_tiff(&land_cover.cache_dir().join("nlcd_n43_w079.tif"), 41);
    let cache = Arc::new(Mutex::new(CoverageCache::new(dir.path())));

    let mut node = NodeProfile {
        id: 12,
        lat: 43.5,
        lon: -78.5,
        antenna_height_agl: Some(20.0),
        ..Default::default()
    }
    .resolve(None);
    node.coverage_resolution_m = 250.0;

    let mut propagation = PropagationSettings::default();
    propagation.itm_dsm.land_cover_blobs = true;

    let make_run = |policy: CoverageRunPolicy| CoverageRun {
        shared_surface_context: Default::default(),
        nodes: vec![node.clone()],
        is_preview: false,
        target_nodes: None,
        policy,
        test_node: NodeProfile::default().resolve(None),
        mode: CoverageMode::TxCoverage,
        merge_mode: CoverageMergeMode::MaxFadeMargin,
        algorithm: CoverageAlgorithm::VertexGrid,
        frequency_mhz: 146.0,
        snr_threshold: -1000.0,
        best_unit_threshold: -1000.0,
        snr_good: 20.0,
        snr_fair: 10.0,
        snr_marginal: -1000.0,
        smooth_coverage_colors: false,
        hex_resolution_m: 250.0,
        range_m: 1_500.0,
        angular_resolution_deg: 10.0,
        visible_bounds: None,
        best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
        land_cover_config: LandCoverConfig {
            enabled: false,
            ..Default::default()
        },
        propagation: propagation.clone(),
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
        on_missing_terrain: None,
    };

    // Run 1: solves and records ConfirmedUncovered for the node.
    let first = run_and_collect(make_run(CoverageRunPolicy::Normal));
    assert!(first.solved_new);
    assert!(first.planned_surfaces);
    assert_eq!(first.outcome.unwrap().surface_fallback_radios, 1);

    // Run 2: preflight hits immediately without PlanningSurfaces or preparation.
    let second = run_and_collect(make_run(CoverageRunPolicy::Normal));
    assert!(!second.solved_new);
    assert!(!second.planned_surfaces);
    assert!(second.stages.is_empty(), "{:?}", second.stages);
    assert_eq!(second.outcome.unwrap().surface_fallback_radios, 1);
    assert!(second.skipped_phases.contains(&CalcPhase::PlanningSurfaces));
    assert_eq!(first.cells, second.cells);

    // App restart simulation (clear in-memory negative cache only): persisted
    // uncovered confirmation still hits preflight immediately without planning.
    crate::engine::itm_dsm::clear_uncovered_surfaces_memory_only();
    let after_restart = run_and_collect(make_run(CoverageRunPolicy::Normal));
    assert!(!after_restart.solved_new);
    assert!(!after_restart.planned_surfaces);
    assert!(
        after_restart.stages.is_empty(),
        "{:?}",
        after_restart.stages
    );
    assert_eq!(after_restart.outcome.unwrap().surface_fallback_radios, 1);
    assert!(
        after_restart
            .skipped_phases
            .contains(&CalcPhase::PlanningSurfaces)
    );
    assert_eq!(first.cells, after_restart.cells);

    // Explicit Recalculate clears negative cache and retries LiDAR planning.
    let third = run_and_collect(make_run(CoverageRunPolicy::Recompute));
    assert!(third.solved_new);
    assert!(third.planned_surfaces);

    // Clearing the negative cache puts online mode back in NeedsPreparation,
    // while Work Offline still hits preflight immediately.
    crate::engine::itm_dsm::clear_uncovered_surfaces();
    struct RestoreDownloadState(crate::engine::download_tracker::DownloadControlState);
    impl Drop for RestoreDownloadState {
        fn drop(&mut self) {
            let offline = self.0 == crate::engine::download_tracker::DownloadControlState::Offline;
            crate::engine::download_tracker::set_offline(offline);
            if self.0 == crate::engine::download_tracker::DownloadControlState::Paused {
                crate::engine::download_tracker::pause_all();
            }
        }
    }
    let _restore_offline = RestoreDownloadState(crate::engine::download_tracker::control_state());
    crate::engine::download_tracker::set_offline(true);
    let fourth = run_and_collect(make_run(CoverageRunPolicy::Normal));
    drop(_restore_offline);
    assert!(!fourth.solved_new);
    assert!(!fourth.planned_surfaces);
    assert!(fourth.stages.is_empty(), "{:?}", fourth.stages);
    assert_eq!(fourth.outcome.unwrap().surface_fallback_radios, 1);
    assert!(fourth.skipped_phases.contains(&CalcPhase::PlanningSurfaces));
    assert_eq!(first.cells, fourth.cells);
    crate::engine::itm_dsm::clear_uncovered_surfaces();
}

#[test]
fn direct_and_coarsened_folds_sample_centers_and_stop_on_supersession() {
    let radio = crate::graph::models::NodeProfile {
        lat: 47.,
        lon: -122.,
        coverage_range_m: Some(1000.),
        ..Default::default()
    }
    .resolve(None);
    let grid = NodeHexGrid::build_full(radio.lat, radio.lon, 1000., 50., || true).unwrap();
    let snrs: Vec<_> = (0..grid.cells.len()).map(|i| i as f32).collect();
    for hex_res_m in [50., 120.] {
        let live = std::sync::atomic::AtomicBool::new(true);
        let params = FoldGridParams {
            test_node: &radio,
            mode: CoverageMode::TxCoverage,
            freq_mhz: 915.,
            global_range_m: 2000.,
            hex_res_m,
            snr_marginal: 0.,
            snr_threshold: 0.,
            is_study: false,
            retain_paths: false,
            atmospheric_noise: false,
            noise_at: &|_, _| None,
            is_current: &|| live.load(std::sync::atomic::Ordering::Relaxed),
        };
        let mut seen = HashSet::new();
        params
            .visit(
                &radio,
                50.,
                &grid.cells,
                Some(&grid),
                &snrs,
                |(q, r), _, snr| {
                    assert!(seen.insert((q, r)));
                    let (lat, lon) =
                        crate::engine::site_finder::hex_to_latlon_global(q, r, hex_res_m);
                    let (nq, nr) = crate::engine::site_finder::latlon_to_hex_global(lat, lon, 50.);
                    assert_eq!(snr, grid.index_of(nq, nr).map(|i| i as f32));
                },
            )
            .unwrap();
        assert!(seen.len() > 20);
        if hex_res_m == 50. {
            assert_eq!(seen.len(), snrs.len());
        }
        let mut calls = 0;
        assert!(
            params
                .visit(&radio, 50., &grid.cells, Some(&grid), &snrs, |_, _, _| {
                    calls += 1;
                    live.store(false, std::sync::atomic::Ordering::Relaxed);
                })
                .is_none()
        );
        assert_eq!(calls, 1);
    }
}

#[test]
fn grid_refuses_unbounded_dimensions_before_allocating() {
    for (range, step) in [
        (f64::MAX, 10.),
        (f64::NAN, 10.),
        (100., 0.),
        (100., f64::MIN_POSITIVE),
    ] {
        assert!(NodeHexGrid::build_full(0., 0., range, step, || true).is_none());
    }
}

#[test]
fn service_coverage_unstable_retry_and_late_changes_invalidate_folded_nodes() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = TerrainManager::with_config_prepared(
        Some(dir.path().to_owned()),
        crate::engine::terrain::TerrainManagerConfig {
            downloads_offline: true,
            ..Default::default()
        },
    );
    let land = LandCoverManager::new(Some(dir.path().join("land")));
    let mut settings = PropagationSettings::default();
    settings.itm_dsm.land_cover_blobs = false;
    let data = ServiceData {
        terrain: &terrain,
        land_cover: &land,
        settings: &settings,
        noise: &Default::default(),
        range_m: 500.,
    };
    let nodes = [1, 2].map(|id| {
        crate::graph::models::NodeProfile {
            id,
            lat: 43.25,
            lon: if id == 1 { -78.75 } else { -76.75 },
            ..Default::default()
        }
        .resolve(None)
    });
    let sample = |i: usize| {
        crate::engine::coverage_cache::data_fingerprint(
            &terrain,
            &land,
            &nodes[i],
            data.fingerprint_range(&nodes[i], false),
            || true,
        )
    };
    let tile = terrain.cache_dir().join("3dep13/USGS_13_n44w079.tif");
    std::fs::create_dir_all(tile.parent().unwrap()).unwrap();
    // These are inventory-only observations. No image is decoded.
    let initial = sample(0);
    std::fs::write(&tile, [1]).unwrap();
    let retry = sample(0);
    assert_ne!(initial, retry);
    std::fs::write(&tile, [1, 2]).unwrap();
    let after = sample(0);
    assert_ne!(retry, after);
    let solved = JointCoverageResults::default();
    solved.record_data(0, retry, after, 0);
    solved.record_data(1, sample(1), sample(1), 0);
    let check = || data.checked_digest(&nodes, || true, Some(&solved));
    assert!(
        check().is_none(),
        "an unstable second pass is only displayable"
    );
    solved.record_data(0, after, after, 0);
    let accepted = check().unwrap();
    assert_eq!(data.digest(&nodes, || true), Some(accepted));
    solved.record_data(1, sample(1), sample(1), 1);
    assert!(check().is_none(), "measured surface changed");
    solved.record_data(1, sample(1), sample(1), 0);
    let second = sample(1);
    std::fs::write(&tile, [1, 2, 3]).unwrap();
    assert_eq!(sample(1), second);
    assert!(
        check().is_none(),
        "an earlier cached or solved node changed after folding"
    );
    assert_ne!(data.digest(&nodes, || true), Some(accepted));
    assert!(data.digest(&nodes, || false).is_none());
}
