use super::*;

#[test]
fn population_prefetch_bounds_scan_waits_for_worker_and_preserves_cell_center_bounds() {
    let coverage = Arc::new(vec![HexCell {
        polygon: vec![(10.0, 20.0), (14.0, 24.0)],
        color_rgba: (0, 0, 0, 0),
        snr_db: 0.0,
        unavailable_offline: false,
        best_unit: None,
    }]);
    let mesh = MeshNetwork::new();
    let task = defer_population_prefetch_bounds(coverage.clone(), mesh.node_list_source());
    assert_eq!(
        Arc::strong_count(&coverage),
        2,
        "capture must retain the original cell array until the worker scans it"
    );
    let bounds = std::thread::spawn(task).join().unwrap().unwrap();
    assert_eq!(
        (bounds.west, bounds.east, bounds.south, bounds.north),
        (22.0, 22.0, 12.0, 12.0)
    );
    assert_eq!(Arc::strong_count(&coverage), 1);
}

#[test]
fn population_prefetch_empty_cells_use_all_snapshot_nodes_even_hidden_or_disabled() {
    let mut mesh = MeshNetwork::new();
    mesh.add_node(NodeProfile {
        id: 1,
        lat: 30.0,
        lon: -120.0,
        enabled: false,
        ..Default::default()
    });
    mesh.add_node(NodeProfile {
        id: 2,
        lat: 40.0,
        lon: -100.0,
        hidden: true,
        ..Default::default()
    });
    let task = defer_population_prefetch_bounds(Arc::new(Vec::new()), mesh.node_list_source());
    mesh.remove_node(2);
    let bounds = std::thread::spawn(task).join().unwrap().unwrap();
    assert_eq!(
        (bounds.west, bounds.east, bounds.south, bounds.north),
        (-120.0, -100.0, 30.0, 40.0)
    );
    assert!(population_prefetch_bounds(&[], &MeshNetwork::new()).is_none());
}
use crate::engine::link_budget::{free_space_budget_db, free_space_snr_db};

fn reference_node(tx_power_dbm: f64, rx_sensitivity_dbm: f64) -> ResolvedNodeProfile {
    crate::graph::models::NodeProfile {
        tx_power_dbm: Some(tx_power_dbm),
        rx_sensitivity_dbm: Some(rx_sensitivity_dbm),
        antenna_gain_dbi: Some(0.0),
        antenna_height_agl: Some(10.0),
        system_loss_db: Some(0.0),
        ..crate::graph::models::NodeProfile::default()
    }
    .resolve(None)
}

#[test]
fn free_space_snr_matches_the_textbook_link_budget() {
    let src = reference_node(30.0, -100.0);
    let dst = reference_node(30.0, -100.0);
    let freq_mhz = 900.0;
    let dist_m = 5_000.0;

    let budget = free_space_budget_db(&src, &dst, freq_mhz);
    let got = free_space_snr_db(budget, dist_m, 0.0);

    // Spelled out the long way, the way the coverage calculation does it
    // when a path is too short to have a terrain profile.
    let fspl = 20.0 * (dist_m / 1000.0).log10() + 20.0 * freq_mhz.log10() + 32.44;
    let expected =
        src.eirp() - fspl + dst.antenna_gain_dbi - dst.system_loss_db - dst.rx_sensitivity_dbm;

    assert!(
        (got - expected).abs() < 1e-9,
        "free-space SNR {got} should equal the link budget {expected}"
    );
}

#[test]
fn free_space_snr_falls_off_and_follows_the_antenna_pattern() {
    let node = reference_node(30.0, -100.0);
    let budget = free_space_budget_db(&node, &node, 900.0);

    // Doubling the distance costs exactly 6 dB under free-space loss.
    let near = free_space_snr_db(budget, 1_000.0, 0.0);
    let far = free_space_snr_db(budget, 2_000.0, 0.0);
    assert!((near - far - 6.020_599_913).abs() < 1e-6, "{near} vs {far}");

    // A pattern null subtracts straight off the margin.
    assert!(
        (free_space_snr_db(budget, 1_000.0, -12.0) - (near - 12.0)).abs() < 1e-9,
        "pattern offset must apply directly to the margin"
    );

    // Cells sitting on the node itself clamp instead of going infinite.
    assert!(free_space_snr_db(budget, 0.0, 0.0).is_finite());
    assert_eq!(
        free_space_snr_db(budget, 0.0, 0.0),
        free_space_snr_db(budget, 1.0, 0.0)
    );
}

#[test]
fn band_share_needs_a_non_empty_free_space_footprint() {
    let pop = crate::app::CoveragePopulation {
        good: 66_000.0,
        fair: 12_000.0,
        marginal: 2_000.0,
        poor: 0.0,
        total: 80_000.0,
        free_space: 100_000.0,
        ..Default::default()
    };
    assert_eq!(pop.share_of_free_space(pop.good), Some(66.0));
    assert_eq!(pop.share_of_free_space(pop.marginal), Some(2.0));

    // No population data loaded yet: report nothing rather than dividing by
    // zero and rendering a NaN or a fake 0%.
    let empty = crate::app::CoveragePopulation::default();
    assert_eq!(empty.share_of_free_space(0.0), None);
}

#[test]
fn partially_sampled_footprints_have_no_population_share() {
    let mut population = crate::app::CoveragePopulation {
        good: 50.0,
        free_space: 100.0,
        free_space_missing: 1,
        ..Default::default()
    };
    assert_eq!(population.share_of_free_space(population.good), None);
    population.free_space_missing = 0;
    population.band_missing[1] = 1;
    assert_eq!(population.share_of_free_space(population.good), None);
    population.band_missing[1] = 0;
    assert_eq!(population.share_of_free_space(population.good), Some(50.0));
}
