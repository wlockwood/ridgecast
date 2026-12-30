use super::*;

fn node(id: i64, lon: f32) -> Node {
    Node {
        id,
        osm_id: id,
        lat: 0.0,
        lon,
    }
}

#[test]
fn resolve_reports_consecutive_snaps_distance_and_cancellation() {
    let graph = Graph::from_iter([node(1, 0.0), node(2, 0.01)], [(1, 2, 1200.0)]);
    let cancel = CancellationToken::new();
    assert!(
        resolve(&graph, &[(0.0, 0.0), (0.0, 0.0001)], &cancel)
            .unwrap_err()
            .contains("same road node")
    );
    assert!(
        resolve(&graph, &[(0.0, 0.0), (0.0, 0.025)], &cancel)
            .unwrap_err()
            .contains("Destination")
    );
    assert!(
        resolve(&graph, &[(0.0, 0.01), (0.0, 0.0)], &cancel)
            .unwrap_err()
            .contains("No drive")
    );
    assert_eq!(
        search(&graph, &[node(1, 0.0), node(2, 0.01)], &cancel, 1).unwrap_err(),
        SEARCH_LIMIT
    );
    cancel.cancel();
    assert!(
        search(
            &graph,
            &[node(1, 0.0), node(2, 0.01)],
            &cancel,
            MAX_SEARCH_STATES
        )
        .is_err()
    );
}

#[test]
fn zero_length_cycle_does_not_prevent_completion() {
    let graph = Graph::from_iter(
        [node(1, 0.0), node(2, 0.0), node(3, 0.0), node(4, 0.01)],
        [(1, 2, 0.0), (2, 3, 0.0), (3, 1, 0.0), (1, 4, 1200.0)],
    );
    let points = search(
        &graph,
        &[node(1, 0.0), node(4, 0.01)],
        &CancellationToken::new(),
        10,
    )
    .unwrap();
    assert_eq!(points, [(0.0, 0.0), (0.0, f64::from(0.01_f32))]);
}

#[test]
fn route_geometry_respects_the_shared_point_limit() {
    let points = std::iter::repeat_n((0.0, 0.0), MAX_POINTS + 1);
    assert!(
        build_route(points, "test", "Test", &CancellationToken::new())
            .unwrap_err()
            .contains("too many points")
    );
}

#[test]
#[ignore = "requires a regional OpenStreetMap extract"]
fn regional_offline_route_timing() {
    let path = std::env::var_os("RIDGECAST_ROUTE_PBF").expect("set RIDGECAST_ROUTE_PBF");
    let root = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let prep = std::time::Instant::now();
    import(root.path(), Path::new(&path), &cancel, |phase| {
        eprintln!("{phase}")
    })
    .unwrap();
    eprintln!("Regional graph preparation: {:?}", prep.elapsed());
    // Seattle, Enumclaw, and Yakima exercise urban roads and a mountain pass.
    let points = if std::env::var_os("RIDGECAST_ROUTE_WASHINGTON").is_some() {
        [
            (47.6066, -122.3321),
            (47.2047, -121.9913),
            (46.6020, -120.5057),
        ]
    } else {
        [(43.7328, 7.4246), (43.7384, 7.4246), (43.7478, 7.4323)]
    };
    for label in ["First", "Repeat"] {
        let started = std::time::Instant::now();
        let route = route(root.path(), &points, &cancel).unwrap();
        eprintln!(
            "{label} offline route: {:?}, {} points",
            started.elapsed(),
            route.routes_v1.as_ref().unwrap()[0].segments[0]
                .samples
                .len()
        );
    }
}
