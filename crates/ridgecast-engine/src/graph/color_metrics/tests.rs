use super::*;
use crate::graph::models::{DirectedLink, NodeProfile};
use std::cell::Cell;

thread_local! {
    static LINK_VISITS: Cell<usize> = const { Cell::new(0) };
    static RELIABILITY_CALLS: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn record_link_visit() {
    LINK_VISITS.with(|n| n.set(n.get() + 1));
}
pub(super) fn record_reliability_call() {
    RELIABILITY_CALLS.with(|n| n.set(n.get() + 1));
}

fn link(source_id: u32, target_id: u32, snr_db: f64) -> DirectedLink {
    DirectedLink {
        source_id,
        target_id,
        snr_db,
        path_loss_db: 100.0,
        rsl_dbm: -90.0,
        receiver_noise: None,
        provenance: Default::default(),
    }
}

fn fixture(count: u32, mixed: bool, links: &[(u32, u32, f64)]) -> MeshNetwork {
    let mut mesh = MeshNetwork::new();
    for id in 0..count {
        mesh.add_node(NodeProfile {
            id,
            enabled: !mixed || id % 3 != 1,
            hidden: mixed && id % 5 == 2,
            ..Default::default()
        });
    }
    for &(from, to, margin) in links {
        mesh.add_link(link(from, to, margin));
    }
    mesh
}

// Frozen frame degree loop; it also counts all original link predicates.
fn legacy_degrees(mesh: &MeshNetwork, threshold: f64) -> (DegreeMetrics, usize) {
    let mut counts = HashMap::new();
    let mut min = usize::MAX;
    let mut max = 0;
    let mut visits = 0;
    for node in mesh.nodes() {
        if node.hidden || !node.enabled {
            continue;
        }
        let mut degree = 0;
        for link in mesh.links() {
            visits += 1;
            if (link.source_id == node.id || link.target_id == node.id) && link.snr_db >= threshold
            {
                degree += 1;
            }
        }
        counts.insert(node.id, degree);
        min = min.min(degree);
        max = max.max(degree);
    }
    (DegreeMetrics { counts, min, max }, visits)
}

#[test]
fn degree_maps_ranges_and_color_inputs_match_directed_or_predicate() {
    let mesh = fixture(
        8,
        true,
        &[
            (0, 0, 3.0),
            (0, 1, 1.0),
            (0, 1, 1.0),
            (1, 0, 1.0),
            (2, 0, 2.0),
            (7, 6, f64::NAN),
            (6, 7, f64::INFINITY),
            (5, 3, f64::NEG_INFINITY),
            (3, 5, -0.0),
            (5, 3, 0.0),
        ],
    );
    for threshold in [
        f64::NEG_INFINITY,
        -0.0,
        0.0,
        1.0,
        3.0,
        f64::INFINITY,
        f64::NAN,
    ] {
        let expected = legacy_degrees(&mesh, threshold).0;
        let actual = compute(&mesh, threshold, None, &|| false).unwrap();
        assert_eq!(actual.degrees, expected);
        for node in mesh.nodes().filter(|n| n.enabled && !n.hidden) {
            let (min, max) = if expected.min == usize::MAX {
                (0, 1)
            } else if expected.max <= expected.min {
                (expected.min, expected.min + 1)
            } else {
                (expected.min, expected.max)
            };
            let t = (expected.counts[&node.id] as f64 - min as f64) / (max as f64 - min as f64);
            assert_eq!(actual.degrees.normalized(node.id).to_bits(), t.to_bits());
        }
    }
    let metrics = compute(&mesh, 0.0, None, &|| false).unwrap();
    assert_eq!(metrics.degrees.counts[&0], 5);
    let counts = metrics.link_counts[&0];
    assert_eq!(
        (counts.incoming, counts.outgoing, counts.self_links),
        (2, 2, 1)
    );
}

#[test]
fn empty_and_equal_degree_ranges_keep_legacy_normalization() {
    for mesh in [
        fixture(0, false, &[]),
        fixture(4, false, &[]),
        fixture(1, false, &[(0, 0, 10.0)]),
    ] {
        let actual = compute(&mesh, 0.0, None, &|| false).unwrap();
        assert_eq!(actual.degrees, legacy_degrees(&mesh, 0.0).0);
        for id in actual.degrees.counts.keys() {
            assert_eq!(actual.degrees.normalized(*id).to_bits(), 0.0_f64.to_bits());
        }
    }
}

#[test]
fn randomized_degrees_match_full_link_scan_with_node_visibility_changes() {
    let mut seed = 33_u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        seed
    };
    for _ in 0..200 {
        let nodes = (next() % 30 + 1) as u32;
        let links = (0..next() % 300)
            .map(|_| {
                (
                    (next() % u64::from(nodes)) as u32,
                    (next() % u64::from(nodes)) as u32,
                    (next() % 40) as f64 - 20.0,
                )
            })
            .collect::<Vec<_>>();
        let mesh = fixture(nodes, true, &links);
        let threshold = (next() % 40) as f64 - 20.0;
        assert_eq!(
            compute(&mesh, threshold, None, &|| false).unwrap().degrees,
            legacy_degrees(&mesh, threshold).0
        );
    }
}

#[test]
fn reliability_uses_eligible_destinations_and_retains_its_own_threshold() {
    let mesh = fixture(
        6,
        true,
        &[(0, 3, 10.0), (3, 0, 10.0), (3, 5, 10.0), (5, 3, 10.0)],
    );
    let mut last = None;
    for threshold in [f64::NEG_INFINITY, 0.0, 10.0, 100.0, f64::NAN] {
        RELIABILITY_CALLS.with(|n| n.set(0));
        let result = compute(&mesh, threshold, Some(0), &|| false).unwrap();
        let reliability = result.reliability.unwrap();
        let route = reliability.values[&5].routes[0].unwrap();
        assert_eq!(route.hops, 2);
        assert_eq!(route.probability.to_bits(), 0.25_f64.to_bits());
        assert!(
            reliability.values[&5].routes[1..]
                .iter()
                .all(Option::is_none)
        );
        let actual: HashMap<_, _> = reliability
            .values
            .iter()
            .map(|(id, details)| (*id, details.probability.to_bits()))
            .collect();
        assert_eq!(
            actual
                .keys()
                .copied()
                .collect::<std::collections::HashSet<_>>(),
            [3, 5].into_iter().collect()
        );
        assert_eq!(RELIABILITY_CALLS.with(Cell::get), 2);
        assert_eq!(actual[&3], 0.5_f64.to_bits());
        assert_eq!(actual[&5], 0.25_f64.to_bits());
        assert_eq!(reliability.min.to_bits(), 0.25_f64.to_bits());
        assert_eq!(reliability.max.to_bits(), 0.5_f64.to_bits());
        if let Some(previous) = last {
            assert_eq!(actual, previous);
        }
        last = Some(actual);
    }
}

#[test]
fn degree_construction_visits_each_link_once_and_no_unrequested_reliability() {
    let mesh = fixture(
        200,
        false,
        &(0..200)
            .flat_map(|id| (1..=10).map(move |offset| (id, (id + offset) % 200, 10.0)))
            .collect::<Vec<_>>(),
    );
    let (expected, old_visits) = legacy_degrees(&mesh, 0.0);
    LINK_VISITS.with(|n| n.set(0));
    RELIABILITY_CALLS.with(|n| n.set(0));
    let actual = compute(&mesh, 0.0, None, &|| false).unwrap();
    let visits = LINK_VISITS.with(Cell::get);
    assert_eq!(actual.degrees, expected);
    eprintln!(
        "degree work: legacy={old_visits} link predicates, current={visits} link visits; nodes=200, links=2000; synthetic operations, not timing"
    );
    assert_eq!(old_visits, 400_000);
    assert_eq!(visits, 2000);
    assert_eq!(RELIABILITY_CALLS.with(Cell::get), 0);
}
