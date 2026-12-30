//! Complete pre-PC09 output equivalence and executed conflict-work regressions.
use super::*;
use crate::analysis::fixtures::SnapshotBuilder;
use std::cell::Cell;
use std::sync::Arc;

include!("throughput_no_channel_oracle.rs");

thread_local! {
    static PAIRS: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn record_pair() {
    PAIRS.with(|pairs| pairs.set(pairs.get() + 1));
}

fn route(hops: usize, variant: usize) -> (NetworkSnapshot, Vec<EdgeIx>) {
    let mut builder = SnapshotBuilder::with_nodes(hops + 1);
    for hop in 0..hops {
        builder = builder.directed(hop as NodeIx, hop as NodeIx + 1, 20.0);
    }
    let mut snapshot = builder.build();
    let mut edges = snapshot.edges.to_vec();
    for (ordinal, edge) in edges.iter_mut().enumerate() {
        edge.phy_rate_bps = match (ordinal + variant) % 11 {
            0 => 0.0,
            1 => -1.0,
            2 => f64::INFINITY,
            3 => f64::from_bits(0x7ff8_0000_0000_0042),
            _ => 500_000.0 + ordinal as f64 * 77_123.0,
        };
        edge.success_probability = match (ordinal + variant) % 5 {
            0 => 0.0,
            1 => 0.125,
            2 => 0.75,
            3 => 1.0,
            _ => 1.25,
        };
        edge.protocol_efficiency = 0.5 + (ordinal % 3) as f32 * 0.125;
        edge.channel_id = None;
        if ordinal % 2 == 0 {
            edge.radio_id_from = Some(format!("relay-{ordinal}"));
            edge.radio_id_to = Some(format!("relay-{}", ordinal + 1));
        }
    }
    let route = edges.iter().map(|edge| edge.ix).collect();
    snapshot.edges = Arc::from(edges);
    (snapshot, route)
}

fn assert_result(actual: &ThroughputResult, expected: &ThroughputResult) {
    assert_eq!(actual.model, expected.model);
    let numeric = |result: &ThroughputResult| {
        [
            result.estimated_bps,
            result.bottleneck_bps,
            result.serial_bps,
            result.interference_aware_bps,
        ]
        .map(|value| value.map(f64::to_bits))
    };
    assert_eq!(numeric(actual), numeric(expected));
    assert_eq!(actual.limiting_edge, expected.limiting_edge);
    assert_eq!(actual.limiting_domain, expected.limiting_domain);
    assert_eq!(actual.timed_out, expected.timed_out);
    assert_eq!(actual.warnings, expected.warnings);
    assert_eq!(actual.per_hop.len(), expected.per_hop.len());
    for (left, right) in actual.per_hop.iter().zip(&expected.per_hop) {
        assert_eq!(
            (left.edge, left.from, left.to),
            (right.edge, right.from, right.to)
        );
        assert_eq!(
            left.goodput_bps.map(f64::to_bits),
            right.goodput_bps.map(f64::to_bits)
        );
        assert_eq!(
            left.expected_airtime_seconds.map(f64::to_bits),
            right.expected_airtime_seconds.map(f64::to_bits)
        );
        assert_eq!(
            left.expected_attempts.to_bits(),
            right.expected_attempts.to_bits()
        );
    }
}

#[test]
fn all_missing_channels_preserve_every_result_field_and_float_bit() {
    let mut cases = 0;
    for hops in [0, 1, 2, 7, 16, 33] {
        for variant in 0..12 {
            let (snapshot, mut route) = route(hops, variant);
            // Retain caller order, duplicate route entries and existing filtering
            // of invalid edge indices. None of these is a new input restriction.
            if variant % 2 == 0 {
                route.reverse();
            }
            if let Some(&edge) = route.first() {
                route.push(edge);
            }
            route.push(EdgeIx::MAX);
            for model in [
                ThroughputModel::BottleneckUpperBound,
                ThroughputModel::SerialSharedAirtime,
                ThroughputModel::InterferenceAware,
            ] {
                for packet in [
                    PacketProfile::default(),
                    PacketProfile {
                        payload_bytes: 0,
                        ..PacketProfile::default()
                    },
                ] {
                    let request = ThroughputRequest {
                        model,
                        packet,
                        ..ThroughputRequest::default()
                    };
                    let cancel = CancellationToken::default();
                    let expected =
                        legacy_estimate_route_throughput(&snapshot, &route, &request, &cancel);
                    let actual = estimate_route_throughput(&snapshot, &route, &request, &cancel);
                    assert_result(&actual, &expected);
                    cases += 1;
                }
            }
        }
    }
    eprintln!("no-channel complete legacy comparisons: {cases}");
    assert_eq!(cases, 432);
}

#[test]
fn no_channel_chain_eliminates_all_quadratic_pair_checks() {
    let (snapshot, route) = route(1000, 4);
    let request = ThroughputRequest::default();
    let cancel = CancellationToken::default();
    PAIRS.with(|pairs| pairs.set(0));
    let expected = legacy_estimate_route_throughput(&snapshot, &route, &request, &cancel);
    let legacy_pairs = PAIRS.with(Cell::get);
    PAIRS.with(|pairs| pairs.set(0));
    let actual = estimate_route_throughput(&snapshot, &route, &request, &cancel);
    let actual_pairs = PAIRS.with(Cell::get);
    assert_result(&actual, &expected);
    eprintln!(
        "1000-hop actual conflict comparisons: legacy={legacy_pairs}, candidate={actual_pairs}"
    );
    assert_eq!(legacy_pairs, 499_500);
    assert_eq!(actual_pairs, 0);
}

#[test]
fn mixed_and_explicit_channels_keep_the_general_conflict_graph() {
    for missing in [None, Some(0), Some(3), Some(7)] {
        let (mut snapshot, route) = route(8, 5);
        let mut edges = snapshot.edges.to_vec();
        for (ordinal, edge) in edges.iter_mut().enumerate() {
            edge.channel_id = (missing != Some(ordinal)).then(|| format!("channel-{ordinal}"));
            edge.radio_id_from = None;
            edge.radio_id_to = None;
            edge.phy_rate_bps = 1_000_000.0;
            edge.success_probability = 1.0;
            edge.protocol_efficiency = 1.0;
        }
        snapshot.edges = Arc::from(edges);
        let request = ThroughputRequest::default();
        let cancel = CancellationToken::default();
        let expected = legacy_estimate_route_throughput(&snapshot, &route, &request, &cancel);
        PAIRS.with(|pairs| pairs.set(0));
        let actual = estimate_route_throughput(&snapshot, &route, &request, &cancel);
        assert_result(&actual, &expected);
        assert_eq!(PAIRS.with(Cell::get), 28);
        if missing == Some(3) {
            assert!(
                !hops_conflict(&snapshot.edges[0], &snapshot.edges[7]),
                "one unknown channel does not make other known-channel pairs conflict"
            );
        }
    }
}

#[test]
fn exact_no_channel_mode_retains_limits_timeout_and_cancellation() {
    let (snapshot, route) = route(8, 5);
    for mode in 0..4 {
        let cancel = CancellationToken::default();
        if mode == 2 {
            cancel.cancel();
        }
        let request = ThroughputRequest {
            exact_contention: true,
            exact_hop_limit: if mode == 1 { 4 } else { 30 },
            exact_timeout: if mode == 3 {
                Duration::ZERO
            } else {
                Duration::from_secs(5)
            },
            ..ThroughputRequest::default()
        };
        let expected = legacy_estimate_route_throughput(&snapshot, &route, &request, &cancel);
        PAIRS.with(|pairs| pairs.set(0));
        let actual = estimate_route_throughput(&snapshot, &route, &request, &cancel);
        assert_result(&actual, &expected);
        assert_eq!(PAIRS.with(Cell::get), 28);
        assert_eq!(actual.timed_out, mode != 0);
    }
}
