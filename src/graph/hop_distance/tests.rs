use super::*;
use crate::graph::routing::MeshNetwork;
use std::cell::Cell;

thread_local! {
    static LINK_VISITS: Cell<usize> = const { Cell::new(0) };
    static OUTGOING_VISITS: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn record_link_visit() {
    LINK_VISITS.with(|count| count.set(count.get() + 1));
}

pub(super) fn record_outgoing_visit() {
    OUTGOING_VISITS.with(|count| count.set(count.get() + 1));
}

pub(crate) fn link(source_id: NodeId, target_id: NodeId, snr_db: f64) -> DirectedLink {
    DirectedLink {
        source_id,
        target_id,
        snr_db,
        path_loss_db: 120.0,
        rsl_dbm: -90.0,
        receiver_noise: None,
        provenance: Default::default(),
    }
}

fn mesh(nodes: u32, links: &[(u32, u32, f64)]) -> MeshNetwork {
    let mut mesh = MeshNetwork::new();
    for id in 0..nodes {
        mesh.add_node(NodeProfile {
            id,
            enabled: id % 2 == 0,
            hidden: id % 3 == 0,
            ..Default::default()
        });
    }
    for &(from, to, margin) in links {
        mesh.add_link(link(from, to, margin));
    }
    mesh
}

// Independent copy of the original frame's full-link BFS, including its
// source entry when that ID does not belong to any node in the mesh.
fn legacy(mesh: &MeshNetwork, source: NodeId, threshold: f64) -> (HopDistances, usize) {
    let mut visits = 0;
    let mut hops = HashMap::from([(source, 0usize)]);
    let mut predecessors = HashMap::new();
    let mut frontier = VecDeque::from([source]);
    while let Some(current) = frontier.pop_front() {
        let next_hop = hops[&current] + 1;
        for link in mesh.links().filter(|link| {
            visits += 1;
            link.source_id == current && link.snr_db >= threshold
        }) {
            if let std::collections::hash_map::Entry::Vacant(entry) = hops.entry(link.target_id) {
                entry.insert(next_hop);
                predecessors.insert(link.target_id, current);
                frontier.push_back(link.target_id);
            }
        }
    }
    let max_hops = hops.values().copied().max().unwrap_or(1).max(1);
    (
        HopDistances {
            hops,
            predecessors,
            max_hops,
        },
        visits,
    )
}

#[test]
fn directed_cycles_duplicates_hidden_disabled_and_nonfinite_margins_match_legacy() {
    let mesh = mesh(
        8,
        &[
            (0, 1, 0.0),
            (1, 2, -0.0),
            (2, 0, 1.0),
            (2, 3, f64::INFINITY),
            (3, 3, 5.0),
            (0, 1, 20.0),
            (4, 3, 20.0),
            (3, 5, f64::NAN),
            (5, 6, f64::NEG_INFINITY),
        ],
    );
    let capture = mesh.hop_distance_snapshot();
    for source in 0..=8 {
        for threshold in [
            f64::NEG_INFINITY,
            -1.0,
            -0.0,
            0.0,
            1.0,
            20.0,
            f64::INFINITY,
            f64::NAN,
        ] {
            assert_eq!(
                capture.compute(source, threshold, || false).unwrap(),
                legacy(&mesh, source, threshold).0
            );
        }
    }
    let hops = capture.compute(0, 0.0, || false).unwrap();
    assert_eq!(hops.hops[&3], 3); // Paths include hidden and disabled relays.
    assert!(!hops.hops.contains_key(&4)); // Incoming-only link is not traversed backwards.
    assert_eq!(
        capture.compute(8, 0.0, || false).unwrap().hops,
        HashMap::from([(8, 0)])
    );
}

#[test]
fn randomized_complete_hop_maps_and_normalization_match_legacy() {
    let mut state = 7_u64;
    let mut next = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        state
    };
    for _ in 0..200 {
        let count = (next() % 30 + 1) as u32;
        let links: Vec<_> = (0..next() % 180)
            .map(|_| {
                (
                    (next() % u64::from(count)) as u32,
                    (next() % u64::from(count)) as u32,
                    (next() % 40) as f64 - 20.0,
                )
            })
            .collect();
        let mesh = mesh(count, &links);
        let source = (next() % u64::from(count + 1)) as u32;
        let threshold = (next() % 40) as f64 - 20.0;
        assert_eq!(
            mesh.hop_distance_snapshot()
                .compute(source, threshold, || false)
                .unwrap(),
            legacy(&mesh, source, threshold).0
        );
    }
}

#[test]
fn cancellation_discards_partial_construction_and_traversal() {
    let mesh = mesh(
        128,
        &(0..127).map(|id| (id, id + 1, 1.0)).collect::<Vec<_>>(),
    );
    let snapshot = mesh.hop_distance_snapshot();
    assert!(snapshot.compute(0, 0.0, || true).is_none());
    for stop_after in [1, 64, 128, 180] {
        let probes = Cell::new(0);
        assert!(
            snapshot
                .compute(0, 0.0, || {
                    probes.set(probes.get() + 1);
                    probes.get() >= stop_after
                })
                .is_none()
        );
    }
}

#[test]
fn immutable_capture_shares_graph_and_survives_equal_count_replacement() {
    let mut mesh = mesh(3, &[(0, 1, 1.0), (1, 2, 1.0)]);
    let snapshot = mesh.hop_distance_snapshot();
    let second = mesh.hop_distance_snapshot();
    assert!(Arc::ptr_eq(&snapshot.graph, &second.graph));
    let expected = snapshot.compute(0, 0.0, || false).unwrap();
    mesh.clear_links();
    mesh.add_link(link(1, 0, 1.0));
    mesh.add_link(link(2, 1, 1.0));
    let mut node = mesh.get_node(1).unwrap().clone();
    node.hidden = !node.hidden;
    mesh.update_node(1, node);
    assert_eq!(snapshot.compute(0, 0.0, || false).unwrap(), expected);
    assert_ne!(
        mesh.hop_distance_snapshot()
            .compute(0, 0.0, || false)
            .unwrap(),
        expected
    );
}

#[test]
fn cold_hop_query_visits_each_link_once_instead_of_once_per_reached_node() {
    let mesh = mesh(
        1000,
        &(0..1000)
            .flat_map(|source| (1..=10).map(move |offset| (source, (source + offset) % 1000, 10.0)))
            .collect::<Vec<_>>(),
    );
    let (expected, legacy_visits) = legacy(&mesh, 0, 0.0);
    LINK_VISITS.with(|count| count.set(0));
    OUTGOING_VISITS.with(|count| count.set(0));
    let actual = mesh
        .hop_distance_snapshot()
        .compute(0, 0.0, || false)
        .unwrap();
    let visits = LINK_VISITS.with(Cell::get);
    let outgoing = OUTGOING_VISITS.with(Cell::get);
    assert_eq!(actual, expected);
    eprintln!(
        "hop work: legacy link predicates={legacy_visits}, current link visits={visits}, reached outgoing visits={outgoing}; nodes=1000, links=10000 (synthetic operations, not timing)"
    );
    assert_eq!(legacy_visits, 10_000_000);
    assert_eq!(visits, 10_000);
    assert_eq!(outgoing, 10_000);
}
