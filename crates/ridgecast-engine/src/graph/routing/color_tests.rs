//! Frozen pre-PA04 route/metric oracle: preserve A* tie and float semantics.
use super::*;

fn fixture(links: &[(u32, u32, f64)]) -> MeshNetwork {
    let mut mesh = MeshNetwork::new();
    for id in 0..8 {
        mesh.add_node(NodeProfile {
            id,
            hidden: id == 2,
            enabled: id != 3,
            ..Default::default()
        });
    }
    for &(source_id, target_id, snr_db) in links {
        mesh.add_link(DirectedLink {
            source_id,
            target_id,
            snr_db,
            path_loss_db: 100.0,
            rsl_dbm: -90.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
    }
    mesh
}

fn assert_oracle(mesh: &MeshNetwork) {
    for source in 0..=8 {
        for target in 0..=8 {
            for k in [0, 1, 3] {
                let expected = legacy_disjoint_paths(mesh, source, target, k);
                let actual = mesh
                    .disjoint_paths_cancellable(source, target, k, &|| false)
                    .unwrap();
                let rows = |paths: Vec<(f64, f64, Vec<u32>)>| {
                    paths
                        .into_iter()
                        .map(|(cost, overlap, path)| (cost.to_bits(), overlap.to_bits(), path))
                        .collect::<Vec<_>>()
                };
                assert_eq!(rows(actual), rows(expected));
                assert_eq!(
                    rows(mesh.disjoint_paths(source, target, k)),
                    rows(legacy_disjoint_paths(mesh, source, target, k))
                );
            }
            let expected = legacy_reliability(mesh, source, target).to_bits();
            assert_eq!(
                mesh.multi_hop_reliability(source, target).to_bits(),
                expected
            );
            assert_eq!(
                mesh.multi_hop_reliability_cancellable(source, target, &|| false)
                    .unwrap()
                    .to_bits(),
                expected
            );
        }
    }
}

#[test]
fn complete_paths_costs_ties_and_reliability_bits_match_frozen_legacy() {
    let mut links = Vec::new();
    for relay in [1, 2, 3] {
        for (from, to) in [(0, relay), (relay, 0), (relay, 4), (4, relay)] {
            links.push((from, to, 10.0));
        }
    }
    links.extend([
        (0, 1, 10.0),
        (0, 0, 10.0),
        (4, 5, 0.0),
        (5, 4, -0.0),
        (5, 6, f64::INFINITY),
        (6, 5, f64::INFINITY),
        (6, 7, f64::NEG_INFINITY),
        (7, 6, f64::NAN),
    ]);
    let mesh = fixture(&links);
    assert_oracle(&mesh);
    // Three independent 0.25 paths matter: one shortest-path tree is not equivalent.
    assert_eq!(mesh.disjoint_paths(0, 4, 3).len(), 3);
    assert_eq!(
        mesh.multi_hop_reliability(0, 4).to_bits(),
        (1.0 - 0.75_f64.powi(3)).to_bits()
    );
    let nan = fixture(&[(0, 1, f64::NAN), (1, 0, 10.0)]);
    assert!(legacy_reliability(&nan, 0, 1).is_nan());
    assert_oracle(&nan);
}

#[test]
fn randomized_destination_specific_routes_match_without_cancellation() {
    let mut seed = 5_u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        seed
    };
    for _ in 0..24 {
        let links = (0..next() % 70)
            .map(|_| {
                (
                    (next() % 8) as u32,
                    (next() % 8) as u32,
                    (next() % 45) as f64 - 5.0,
                )
            })
            .collect::<Vec<_>>();
        assert_oracle(&fixture(&links));
    }
}

#[test]
fn cancellation_during_astar_never_returns_a_partial_metric() {
    let mesh = fixture(&[
        (0, 1, 10.0),
        (1, 0, 10.0),
        (1, 2, 10.0),
        (2, 1, 10.0),
        (2, 4, 10.0),
        (4, 2, 10.0),
    ]);
    let checks = std::cell::Cell::new(0);
    let expected = mesh
        .multi_hop_reliability_cancellable(0, 4, &|| {
            checks.set(checks.get() + 1);
            false
        })
        .unwrap();
    assert_eq!(
        expected.to_bits(),
        legacy_reliability(&mesh, 0, 4).to_bits()
    );
    let total = checks.get();
    assert!(total > 10);
    for stop in 1..=total {
        checks.set(0);
        assert!(
            mesh.multi_hop_reliability_cancellable(0, 4, &|| {
                checks.set(checks.get() + 1);
                checks.get() >= stop
            })
            .is_none(),
            "cancel at {stop}/{total}"
        );
    }
}

#[test]
fn graph_color_capture_shares_only_graph_inputs_and_survives_replacement() {
    let mut mesh = fixture(&[(0, 1, 10.0), (1, 0, 10.0)]);
    let capture = mesh.graph_color_source();
    assert!(Arc::ptr_eq(&mesh.graph, &capture.graph));
    assert!(Arc::ptr_eq(&mesh.node_indices, &capture.node_indices));
    let expected = legacy_reliability(&mesh, 0, 1);
    mesh.clear_links();
    mesh.config.snr_color_good = f64::NAN;
    mesh.frequency_mhz = 12.0;
    let metrics = capture.compute(0.0, Some(0), &|| false).unwrap();
    assert_eq!(
        metrics.reliability.unwrap().values[&1]
            .probability
            .to_bits(),
        expected.to_bits()
    );
    assert_eq!(metrics.degrees.counts[&0], 2);
    assert_eq!(
        mesh.multi_hop_reliability(0, 1).to_bits(),
        0.0_f64.to_bits()
    );
}

#[test]
fn every_reliability_value_and_range_preserves_legacy_float_bits() {
    for mesh in [
        fixture(&[]),
        fixture(&[(0, 1, f64::NAN), (1, 0, 10.0)]),
        fixture(&[
            (0, 1, 10.0),
            (1, 0, 10.0),
            (1, 2, 6.0),
            (2, 1, 6.0),
            (2, 3, f64::INFINITY),
            (3, 2, f64::INFINITY),
        ]),
    ] {
        for source in 0..=8 {
            for threshold in [
                f64::NEG_INFINITY,
                -0.0,
                0.0,
                6.0,
                100.0,
                f64::INFINITY,
                f64::NAN,
            ] {
                let actual =
                    super::super::color_metrics::compute(&mesh, threshold, Some(source), &|| false)
                        .unwrap()
                        .reliability
                        .unwrap();
                let mut values = HashMap::new();
                let mut min = f64::MAX;
                let mut max = f64::MIN;
                for node in mesh
                    .nodes()
                    .filter(|node| node.enabled && !node.hidden && node.id != source)
                {
                    let p = legacy_reliability(&mesh, source, node.id);
                    min = min.min(p);
                    max = max.max(p);
                    values.insert(node.id, p.to_bits());
                }
                if max <= min {
                    max = min + 0.01;
                }
                assert_eq!(
                    actual
                        .values
                        .iter()
                        .map(|(id, details)| (*id, details.probability.to_bits()))
                        .collect::<HashMap<_, _>>(),
                    values
                );
                assert_eq!(actual.min.to_bits(), min.to_bits());
                assert_eq!(actual.max.to_bits(), max.to_bits());
            }
        }
    }
}

fn legacy_disjoint_paths(
    mesh: &MeshNetwork,
    source_id: NodeId,
    target_id: NodeId,
    k: usize,
) -> Vec<(f64, f64, Vec<NodeId>)> {
    let start = match mesh.node_indices.get(&source_id) {
        Some(idx) => *idx,
        None => return Vec::new(),
    };
    let end = match mesh.node_indices.get(&target_id) {
        Some(idx) => *idx,
        None => return Vec::new(),
    };

    let mut paths = Vec::new();
    let mut removed_nodes = HashSet::new();
    let mut removed_edges = HashSet::new(); // Support Edge-Disjoint as well

    let mut actual_primary_set = HashSet::new();

    for i in 0..k {
        let res = astar(
            mesh.graph.as_ref(),
            start,
            |finish| finish == end,
            |e| {
                if removed_nodes.contains(&e.source()) && e.source() != start && e.source() != end {
                    return f64::INFINITY;
                }
                if removed_nodes.contains(&e.target()) && e.target() != start && e.target() != end {
                    return f64::INFINITY;
                }
                if removed_edges.contains(&(e.source(), e.target())) {
                    return f64::INFINITY;
                }

                let fwd_snr = e.weight().snr_db;
                let rev_edge = mesh.graph.find_edge(e.target(), e.source());
                let rev_snr = rev_edge
                    .map(|idx| mesh.graph.edge_weight(idx).unwrap().snr_db)
                    .unwrap_or(0.0);
                let combined_snr = fwd_snr.min(rev_snr);

                if combined_snr <= 0.0 {
                    f64::INFINITY
                } else {
                    10.0 + (30.0_f64 - combined_snr).max(1.0)
                }
            },
            |_| 0.0,
        );

        if let Some((cost, path)) = res {
            let mut valid_path = true;
            for &node in &path {
                if removed_nodes.contains(&node) && node != start && node != end {
                    valid_path = false;
                    break;
                }
            }

            if valid_path && cost < f64::INFINITY {
                let path_ids: Vec<NodeId> = path
                    .iter()
                    .filter_map(|&n| mesh.graph.node_weight(n))
                    .map(|n| n.id)
                    .collect();

                // Node Overlap Index calculation
                let mut overlap_index = 0.0;
                if i == 0 {
                    for &node in &path {
                        actual_primary_set.insert(node);
                    }
                } else {
                    let mut shared = 0;
                    for &node in &path {
                        if node != start && node != end && actual_primary_set.contains(&node) {
                            shared += 1;
                        }
                    }
                    let internal_nodes = path.len().saturating_sub(2);
                    overlap_index = if internal_nodes > 0 {
                        shared as f64 / internal_nodes as f64
                    } else {
                        0.0
                    };
                }

                paths.push((cost, overlap_index, path_ids));

                // Add intermediate nodes and edges to removed set for next iteration (Vertex/Edge-Disjoint)
                for window in path.windows(2) {
                    removed_edges.insert((window[0], window[1]));
                }
                for &node in &path {
                    if node != start && node != end {
                        removed_nodes.insert(node);
                    }
                }
            } else {
                break;
            }
        } else {
            break;
        }
    }

    paths
}

fn legacy_reliability(mesh: &MeshNetwork, source_id: NodeId, target_id: NodeId) -> f64 {
    let paths = legacy_disjoint_paths(mesh, source_id, target_id, 3);
    if paths.is_empty() {
        return 0.0;
    }

    let mut path_probs = Vec::new();

    for (_, _, path_nodes) in paths {
        let mut p_path = 1.0;
        for window in path_nodes.windows(2) {
            if let (Some(&u), Some(&v)) = (
                mesh.node_indices.get(&window[0]),
                mesh.node_indices.get(&window[1]),
            ) && let Some(edge_idx) = mesh.graph.find_edge(u, v)
            {
                let link = mesh.graph.edge_weight(edge_idx).unwrap();
                let p_link = (link.snr_db / 20.0).clamp(0.0, 1.0);
                p_path *= p_link;
            }
        }
        path_probs.push(p_path);
    }

    let mut p_fail_total = 1.0;
    for p in path_probs {
        p_fail_total *= 1.0 - p;
    }

    1.0 - p_fail_total
}
