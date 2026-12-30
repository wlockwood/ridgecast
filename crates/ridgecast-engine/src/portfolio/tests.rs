use super::*;
use crate::graph::routing::MeshNetwork;
fn fixture(n: usize, m: usize) -> Prepared {
    let demand = (0..m)
        .map(|i| Demand {
            position: (47., -122. + i as f64 * 0.0001),
            weight: 1.,
            area_km2: 1.,
            people: 1.,
            baseline_db: None,
        })
        .collect();
    let sites = (0..n)
        .map(|i| Candidate {
            id: format!("site{i}"),
            config: 0,
            cost: 1.,
            node: NodeProfile {
                id: i as u32,
                lat: 47.,
                lon: -122. + i as f64 * 0.01,
                ..Default::default()
            },
        })
        .collect();
    Prepared {
        demand,
        sites,
        roots: 1,
        links: vec![],
        adj: vec![vec![]; n],
        rows: vec![Row::empty(m); n],
        baseline: vec![0; m.div_ceil(64)],
        resolution_m: 100.,
        preparation_ms: 0.,
    }
}
fn edge(p: &mut Prepared, a: usize, b: usize) {
    p.links.push(Link {
        a,
        b,
        forward_db: 15.,
        reverse_db: 10.,
    });
    p.adj[a].push(b);
    p.adj[b].push(a);
    p.adj[a].sort_unstable();
    p.adj[b].sort_unstable();
}
#[test]
fn steiner_bridge_and_constraints_survive_bans_and_failures() {
    let mut p = fixture(4, 66);
    edge(&mut p, 0, 1);
    edge(&mut p, 1, 2);
    edge(&mut p, 0, 3);
    for j in 0..66 {
        p.rows[2].record(j, 10., 0.);
    }
    p.rows[3].record(65, 10., 0.);
    let mut c = Constraints {
        max_sites: 2,
        ..Default::default()
    };
    let solve = |c: &Constraints| p.solve(c, &Default::default());
    let report = solve(&c).unwrap();
    let best = &report.portfolios[0];
    assert_eq!(best.added_weight, 66.);
    assert_eq!(best.after.worst_loss, 66.);
    assert!(best.sites.iter().any(|s| s.index == 1 && s.bridge));
    c.ban.push("site1".into());
    assert_eq!(solve(&c).unwrap().portfolios[0].added_weight, 1.);
    c.pin.push("site2".into());
    assert!(solve(&c).is_err());
    c.ban.clear();
    c.spacing_m = 5000.;
    assert!(solve(&c).is_err());
    c.spacing_m = 0.;
    c.max_hops = 1;
    assert!(solve(&c).is_err());
    c.max_hops = 2;
    c.budget = 1.;
    assert!(solve(&c).is_err());
    let token = CancellationToken::new();
    token.cancel();
    assert!(p.solve(&c, &token).is_err());
}
#[test]
fn backup_reduces_loss_and_cannot_use_two_heights_at_one_site() {
    let mut p = fixture(4, 20);
    for i in 1..4 {
        edge(&mut p, 0, i);
        for j in 0..20 {
            p.rows[i].record(j, 3., 0.);
        }
    }
    p.sites[2].id = p.sites[1].id.clone();
    let c = Constraints {
        max_sites: 2,
        ..Default::default()
    };
    let result = p.solve(&c, &Default::default()).unwrap();
    let resilient = result
        .portfolios
        .iter()
        .find(|v| v.after.backup == 20.)
        .unwrap();
    assert_eq!(resilient.after.worst_loss, 0.);
    assert!(resilient.sites.iter().any(|s| s.index == 3));
    assert_eq!(p.score(&[1], true).worst_loss, 20.);
}

#[test]
fn timed_matrix_search_and_constraint_reuse() {
    let mut p = fixture(101, 2000);
    for i in 1..101 {
        edge(&mut p, 0, i);
        for j in 0..460 {
            p.rows[i].record((j + i * 179) % 2000, 11., 0.);
        }
    }
    for pin in [vec![], vec!["site9".into()]] {
        let c = Constraints {
            pin,
            ban: vec!["site10".into()],
            ..Default::default()
        };
        let result = p.solve(&c, &Default::default()).unwrap();
        eprintln!(
            "100 x 2000 pin {:?}, solver {:.2} ms, verification {:.2} ms",
            c.pin, result.solver_ms, result.verification_ms
        );
        for portfolio in result.portfolios {
            assert!(portfolio.sites.iter().all(|s| s.index != 10));
            if !c.pin.is_empty() {
                assert!(portfolio.sites.iter().any(|s| s.index == 9));
            }
        }
    }
}

#[test]
fn offline_cpu_portfolio_uses_directional_budgets_and_radial_cells() {
    use crate::engine::{
        coverage_cache::CoverageCache,
        landcover::LandCoverManager,
        terrain::{TerrainManager, TerrainManagerConfig},
    };
    use std::sync::{Arc, Mutex};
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

    let res = Resources {
        terrain,
        land_cover,
        cache,
        population: Arc::new(crate::engine::population::PopulationManager::new(Some(
            dir.path().join("pop"),
        ))),
        clutter: Default::default(),
        propagation: Default::default(),
    };
    let mut mesh = MeshNetwork::new();
    mesh.add_node(NodeProfile {
        id: 1,
        lat: 43.5,
        lon: -78.5,
        antenna_height_agl: Some(20.),
        ..Default::default()
    });
    let request = Request {
        inventory: vec![
            Inventory {
                id: "ridge".into(),
                lat: 43.5,
                lon: -78.49,
                configurations: vec![],
            },
            Inventory {
                id: "water".into(),
                lat: 43.5,
                lon: -78.52,
                configurations: vec![],
            },
        ],
        exclusions: vec![RepeaterExclusionPolygon {
            id: "park".into(),
            vertices: vec![
                (43.49, -78.53),
                (43.51, -78.53),
                (43.51, -78.51),
                (43.49, -78.51),
            ],
        }],
        range_m: 1200.,
        subtract_existing: false,
        ..Default::default()
    };
    let p = prepare(&mesh, &res, &request, &Default::default()).unwrap();
    assert_eq!(p.sites.len(), 2);
    assert_eq!(p.links.len(), 1);
    // Independently evaluate the selected endpoints, bypassing the
    // adjacency builder and using the ordinary reverse budget too.
    let source = mesh.resolve_node(1).unwrap();
    let target = p.sites[1].node.resolve(None);
    let eval = crate::link_eval::evaluate_link_profile_with_settings_cancellable(
        &source,
        &target,
        mesh.frequency_mhz,
        &res.terrain,
        &res.land_cover,
        &res.clutter,
        &res.propagation,
        &|| false,
    )
    .unwrap();
    use crate::engine::path_budget::{BudgetContext, ReferenceLevel, build_directional_budgets};
    let [f, r] = build_directional_budgets(
        &eval,
        &[source, target],
        BudgetContext {
            land_cover: &res.land_cover,
            population: Some(&res.population),
            ambient_noise: &mesh.config.ambient_noise,
            reference: ReferenceLevel::NoiseFloor,
            canceled: &|| false,
        },
    );
    assert_eq!(p.links[0].forward_db, f.unwrap().budget.fade_margin_db);
    assert_eq!(p.links[0].reverse_db, r.unwrap().budget.fade_margin_db);
    assert!(p.rows[1].sparse.len() > 100);
    let report = p.solve(&request.constraints, &Default::default()).unwrap();
    assert_eq!(report.portfolios[0].gained.len(), p.rows[1].sparse.len());
    assert_eq!(
        report.portfolios[0].links[0].forward_db,
        p.links[0].forward_db
    );
    let mut applied = mesh.analysis_source_snapshot();
    let nodes = p.apply(&mut applied, &report.portfolios[0]).unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(applied.nodes().count(), 2);
    if std::env::var_os("RIDGECAST_BENCH").is_some() {
        let mut full = request.clone();
        full.inventory.clear();
        full.max_link_m = 900.;
        full.range_m = 650.;
        full.constraints.spacing_m = 80.;
        let p = prepare(&mesh, &res, &full, &Default::default()).unwrap();
        let first = p.solve(&full.constraints, &Default::default()).unwrap();
        let pin = first.portfolios[0].sites[0].index;
        full.constraints.pin = vec![p.sites[pin].id.clone()];
        if let Some(other) = p.candidates().iter().find(|c| {
            !first.portfolios[0]
                .sites
                .iter()
                .any(|s| p.sites[s.index].id == c.id)
        }) {
            full.constraints.ban.push(other.id.clone());
        }
        let edit = p.solve(&full.constraints, &Default::default()).unwrap();
        eprintln!(
            "Terrain {} x {}: prep {:.1} ms, search {:.1} ms, verify {:.1} ms, cached pin {:.1} ms",
            first.candidate_configurations,
            first.demand_count,
            first.preparation_ms,
            first.solver_ms,
            first.verification_ms,
            edit.solver_ms + edit.verification_ms
        );
    }
    eprintln!(
        "Offline portfolio preparation {:.1} ms",
        report.preparation_ms
    );
}

#[test]
fn inventory_input_rejects_wrong_headers_and_parses_the_documented_csv() {
    assert_eq!(
        inventory_csv(b"id,lat,lon\nSouth,43.23,-78.21\n").unwrap()[0].id,
        "South"
    );
    assert!(inventory_csv(b"id,x,y\nNorth,1,2\n").is_err());
}

#[test]
fn large_weighted_search_and_reuse() {
    if std::env::var_os("RIDGECAST_BENCH").is_none() {
        return;
    }
    let mut p = fixture(501, 15000);
    for (i, d) in p.demand.iter_mut().enumerate() {
        d.weight = (i % 17 + 1) as f64;
    }
    for i in 1..501 {
        edge(&mut p, 0, i);
        for j in 0..3500 {
            p.rows[i].record((j + i * 137) % 15000, 11., 0.);
        }
    }
    let mut c = Constraints::default();
    for iteration in 0..2 {
        let result = p.solve(&c, &Default::default()).unwrap();
        eprintln!(
            "Weighted 500 x 15000 run {iteration}, search {:.2} ms, verification {:.2} ms",
            result.solver_ms, result.verification_ms
        );
        c.pin = vec!["site8".into()];
        c.ban = vec!["site9".into()];
    }
}

#[test]
fn shorter_route_remains_available_when_a_cheaper_path_exhausts_the_hop_budget() {
    let mut p = fixture(6, 64);
    // The cheap 0-1-2-4 path exhausts the budget at the junction.
    // Only the higher-cost 0-3-4 path has room for the pinned terminal.
    for (a, b) in [(0, 1), (1, 2), (2, 4), (0, 3), (3, 4), (4, 5)] {
        edge(&mut p, a, b);
    }
    p.sites[3].cost = 4.;
    p.rows[5].record(3, 5., 0.);
    let c = Constraints {
        max_hops: 3,
        pin: vec!["site5".into()],
        ..Default::default()
    };
    let result = p.solve(&c, &CancellationToken::new()).unwrap();
    assert_eq!(result.portfolios[0].after.cost, 6.);
    assert_eq!(result.portfolios[0].after.hops, 3);
    assert_eq!(result.portfolios[0].after.covered, 1.);
}
