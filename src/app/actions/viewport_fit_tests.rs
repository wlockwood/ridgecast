use super::*;

#[test]
fn active_mesh_bounds_filters_disabled_and_hidden_nodes() {
    let mut mesh = MeshNetwork::new();
    // Node 1: active
    mesh.add_node(NodeProfile {
        id: 1,
        name: "Active 1".to_string(),
        lat: 46.0,
        lon: -122.0,
        enabled: true,
        hidden: false,
        ..NodeProfile::default()
    });
    // Node 2: disabled
    mesh.add_node(NodeProfile {
        id: 2,
        name: "Disabled".to_string(),
        lat: 48.0,
        lon: -120.0,
        enabled: false,
        hidden: false,
        ..NodeProfile::default()
    });
    // Node 3: hidden
    mesh.add_node(NodeProfile {
        id: 3,
        name: "Hidden".to_string(),
        lat: 44.0,
        lon: -124.0,
        enabled: true,
        hidden: true,
        ..NodeProfile::default()
    });
    // Node 4: active
    mesh.add_node(NodeProfile {
        id: 4,
        name: "Active 2".to_string(),
        lat: 47.0,
        lon: -123.0,
        enabled: true,
        hidden: false,
        ..NodeProfile::default()
    });

    let bounds = RidgeCastApp::active_mesh_bounds(&mesh);
    assert_eq!(bounds, Some((-123.0, -122.0, 46.0, 47.0)));
}

#[test]
fn active_mesh_bounds_falls_back_to_all_nodes_if_none_active() {
    let mut mesh = MeshNetwork::new();
    mesh.add_node(NodeProfile {
        id: 1,
        name: "Disabled 1".to_string(),
        lat: 45.0,
        lon: -123.0,
        enabled: false,
        hidden: false,
        ..NodeProfile::default()
    });
    mesh.add_node(NodeProfile {
        id: 2,
        name: "Hidden 1".to_string(),
        lat: 47.0,
        lon: -121.0,
        enabled: true,
        hidden: true,
        ..NodeProfile::default()
    });

    let bounds = RidgeCastApp::active_mesh_bounds(&mesh);
    assert_eq!(bounds, Some((-123.0, -121.0, 45.0, 47.0)));
}

#[test]
fn active_mesh_bounds_returns_none_for_empty_network() {
    let mesh = MeshNetwork::new();
    assert_eq!(RidgeCastApp::active_mesh_bounds(&mesh), None);
}

#[test]
fn calculate_fit_viewport_produces_valid_center_and_zoom() {
    let (center_lon, center_lat, zoom) =
        RidgeCastApp::calculate_fit_viewport(-123.446, -122.347, 45.779, 46.710, 1468.0, 1273.0);

    assert!((center_lon - -122.8965).abs() < 1e-4);
    assert!((center_lat - 46.2445).abs() < 0.1);
    assert!((2.0..=15.0).contains(&zoom));
    assert!(zoom > 8.0 && zoom < 12.0);
}

#[test]
fn format_ruler_distance_displays_metric_and_customary() {
    use crate::app::format_ruler_distance;

    // Sub-kilometer
    assert_eq!(
        format_ruler_distance(500.0, crate::app::units::UnitSystem::Metric),
        "500 m (1640 ft)"
    );
    // Over a kilometer, sub-mile
    assert_eq!(
        format_ruler_distance(1200.0, crate::app::units::UnitSystem::Metric),
        "1.20 km (3937 ft)"
    );
    // Multi-kilometer and multi-mile
    assert_eq!(
        format_ruler_distance(10_000.0, crate::app::units::UnitSystem::UsCustomary),
        "6.21 mi (10.00 km)"
    );
}

#[test]
fn sample_ruler_profile_calculates_haversine_accurately() {
    let points = vec![(45.0, -122.0), (45.0, -121.0)];
    let tm = crate::engine::terrain::TerrainManager::with_config_prepared(
        None,
        crate::engine::terrain::TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            ..Default::default()
        },
    );
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let profile = sample_ruler_profile(&points, &tm, &cancel).unwrap();

    // 1 degree longitude at 45° latitude is roughly 78.7 km
    assert!((profile.total_distance_m - 78715.0).abs() < 200.0);
    assert!(!profile.samples.is_empty());
    assert_eq!(profile.samples.first().unwrap().0, 0.0);
    assert!((profile.samples.last().unwrap().0 - profile.total_distance_m).abs() < 1e-6);
    assert!(
        profile
            .samples
            .iter()
            .all(|(_, elevation)| elevation.is_none())
    );
    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(sample_ruler_profile(&points, &tm, &cancel).is_none());
}

#[test]
fn calculate_coverage_evaluation_range_bounds_empty() {
    assert_eq!(
        RidgeCastApp::calculate_coverage_evaluation_range_bounds(&[], 5000.0),
        None
    );
}

#[test]
fn calculate_coverage_evaluation_range_bounds_single_and_multi_node() {
    let single = vec![(45.0, -122.0, None)];
    let bounds = RidgeCastApp::calculate_coverage_evaluation_range_bounds(&single, 11132.0);
    assert!(bounds.is_some());
    let (min_lon, max_lon, min_lat, max_lat) = bounds.unwrap();
    // 11132 m is roughly 0.1 degree latitude
    assert!((min_lat - 44.9).abs() < 0.01);
    assert!((max_lat - 45.1).abs() < 0.01);
    assert!(min_lon < -122.0);
    assert!(max_lon > -122.0);

    // Custom per-node range override expands bounds
    let with_override = vec![(45.0, -122.0, Some(22264.0))];
    let (o_min_lon, o_max_lon, o_min_lat, o_max_lat) =
        RidgeCastApp::calculate_coverage_evaluation_range_bounds(&with_override, 11132.0).unwrap();
    assert!(o_min_lat < min_lat);
    assert!(o_max_lat > max_lat);
    assert!(o_min_lon < min_lon);
    assert!(o_max_lon > max_lon);

    // Multiple nodes produce combined enclosing union
    let multi = vec![(45.0, -122.0, None), (46.0, -121.0, None)];
    let (m_min_lon, m_max_lon, m_min_lat, m_max_lat) =
        RidgeCastApp::calculate_coverage_evaluation_range_bounds(&multi, 11132.0).unwrap();
    assert!(m_min_lat < 45.0);
    assert!(m_max_lat > 46.0);
    assert!(m_min_lon < -122.0);
    assert!(m_max_lon > -121.0);
}

#[test]
fn calculate_visible_coverage_bounds_filters_by_fade_margin_and_alpha() {
    assert_eq!(
        RidgeCastApp::calculate_visible_coverage_bounds(
            &[],
            0.0,
            5.0,
            CoverageMergeMode::MaxFadeMargin
        ),
        None
    );

    let cell_good = HexCell {
        polygon: vec![(45.0, -122.0), (45.01, -122.0), (45.01, -121.99)],
        color_rgba: (0, 200, 0, 150),
        snr_db: 15.0,
        unavailable_offline: false,
        best_unit: None,
    };
    let cell_below_margin = HexCell {
        polygon: vec![(45.1, -121.8), (45.11, -121.8), (45.11, -121.79)],
        color_rgba: (200, 0, 0, 150),
        snr_db: -5.0,
        unavailable_offline: false,
        best_unit: None,
    };
    let cell_transparent = HexCell {
        polygon: vec![(45.2, -121.5), (45.21, -121.5), (45.21, -121.49)],
        color_rgba: (0, 0, 0, 0),
        snr_db: 25.0,
        unavailable_offline: false,
        best_unit: None,
    };

    // When marginal threshold is 0.0 dB, cell_below_margin (-5.0 dB) is excluded
    let cells = vec![cell_good.clone(), cell_below_margin, cell_transparent];
    let bounds = RidgeCastApp::calculate_visible_coverage_bounds(
        &cells,
        0.0,
        5.0,
        CoverageMergeMode::MaxFadeMargin,
    );
    assert!(bounds.is_some());
    let (min_lon, max_lon, min_lat, max_lat) = bounds.unwrap();
    // Bounds should strictly match cell_good only
    assert!((min_lat - 45.0).abs() < 1e-6);
    assert!((max_lat - 45.01).abs() < 1e-6);
    assert!((min_lon - -122.0).abs() < 1e-6);
    assert!((max_lon - -121.99).abs() < 1e-6);

    // In BestUnit mode, if snr is below best_unit_threshold, it is excluded
    let cell_moderate = HexCell {
        polygon: vec![(45.05, -121.95), (45.06, -121.95), (45.06, -121.94)],
        color_rgba: (0, 200, 0, 150),
        snr_db: 8.0,
        unavailable_offline: false,
        best_unit: None,
    };
    let bu_bounds = RidgeCastApp::calculate_visible_coverage_bounds(
        &[cell_moderate],
        0.0,
        10.0, // best_unit_threshold is 10.0, higher than 8.0
        CoverageMergeMode::BestUnit,
    );
    assert_eq!(bu_bounds, None);
}
