use super::*;
use crate::analysis::fixtures::{any_link, chain};
use crate::analysis::resilience::discovery_tests::{self, legacy_articulation};

fn legacy_critical_links(snapshot: &NetworkSnapshot, policy: &LinkPolicy) -> AnalysisOutcome {
    let result = legacy_articulation(snapshot, policy, true, &CancellationToken::new()).unwrap();
    let mut critical_links: Vec<_> = result
        .bridges
        .iter()
        .map(|&ix| &snapshot.edges[ix as usize])
        .map(|edge| CriticalLink {
            from: named(snapshot, edge.from),
            to: named(snapshot, edge.to),
            fade_margin_db: edge.rx_margin_db,
        })
        .collect();
    critical_links.sort_by(|left, right| left.fade_margin_db.total_cmp(&right.fade_margin_db));
    AnalysisOutcome::CriticalLinks { critical_links }
}

#[test]
fn critical_bridge_records_match_legacy_across_scope_policy_and_disabled_cases() {
    for snapshot in discovery_tests::cases() {
        for policy in discovery_tests::policies() {
            let expected = legacy_critical_links(&snapshot, &policy);
            let actual = critical_links(&snapshot, &policy, &CancellationToken::new()).unwrap();
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
    }
}

#[test]
fn critical_links_keep_equal_margin_dfs_orientation_without_failure_simulations() {
    let snapshot = chain(64);
    let expected = legacy_critical_links(&snapshot, &any_link());
    discovery_tests::reset_work();
    let actual = critical_links(&snapshot, &any_link(), &CancellationToken::new()).unwrap();
    let work = discovery_tests::work();
    assert_eq!(
        serde_json::to_value(&actual).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
    let AnalysisOutcome::CriticalLinks { critical_links } = actual else {
        panic!("wrong outcome");
    };
    assert_eq!(
        critical_links
            .iter()
            .map(|link| (link.from.node_id, link.to.node_id))
            .collect::<Vec<_>>(),
        (0..63)
            .rev()
            .map(|node| (node, node + 1))
            .collect::<Vec<_>>()
    );
    eprintln!(
        "critical bridges on 64-node chain: {work:?}, bridges={}",
        critical_links.len()
    );
    assert_eq!((work.enrichments, work.failure_simulations), (0, 0));
}

#[test]
fn critical_nodes_retain_all_enriched_fields_and_stable_impact_order() {
    for snapshot in discovery_tests::cases() {
        for policy in discovery_tests::policies() {
            let result =
                legacy_articulation(&snapshot, &policy, true, &CancellationToken::new()).unwrap();
            let mut nodes: Vec<_> = result
                .articulation_points
                .iter()
                .map(|point| CriticalNode {
                    node: named(&snapshot, point.node),
                    newly_disconnected_nodes: point.newly_disconnected_nodes,
                    components_created: point.components_created,
                    impact_score: point.topology_impact_score,
                })
                .collect();
            nodes.sort_by_key(|node| std::cmp::Reverse(node.impact_score));
            let expected = AnalysisOutcome::CriticalNodes {
                critical_nodes: nodes,
                bridge_count: result.bridges.len(),
            };
            let actual = critical_nodes(&snapshot, &policy, &CancellationToken::new()).unwrap();
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
    }
}

#[test]
fn critical_links_stop_when_the_caller_cancels_during_dfs() {
    let cancel = CancellationToken::new();
    discovery_tests::reset_work();
    discovery_tests::cancel_after_tarjan_steps(8, &cancel);
    assert_eq!(
        critical_links(&chain(64), &any_link(), &cancel).unwrap_err(),
        "Canceled"
    );
    assert_eq!(
        discovery_tests::work(),
        discovery_tests::Work {
            tarjan_steps: 8,
            ..Default::default()
        }
    );
}
