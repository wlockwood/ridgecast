//! Full-output and executed-work regressions for mutual cut discovery.

use super::*;
use crate::analysis::fixtures::{self, SnapshotBuilder, any_link, at_least};
use crate::analysis::sweep::{
    FailureOptions, NMinusOneResult, ServiceDirection, SweepScope, n_minus_one_sweep,
    resolve_backbone,
};
use std::cell::{Cell, RefCell};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// Per-thread counters of executed work, so tests can assert what discovery skipped, not just
/// what it returned. Thread-local: each test thread sees only its own counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Work {
    pub enrichments: usize,
    pub failure_simulations: usize,
    pub tarjan_steps: usize,
}

thread_local! {
    static WORK: Cell<Work> = Cell::new(Work::default());
    static CANCEL_DURING: RefCell<Option<(usize, CancellationToken)>> = const { RefCell::new(None) };
}

pub(crate) fn reset_work() {
    WORK.with(|work| work.set(Work::default()));
    CANCEL_DURING.with(|hook| hook.borrow_mut().take());
}

pub(crate) fn work() -> Work {
    WORK.with(Cell::get)
}

pub(super) fn record_enrichment() {
    WORK.with(|cell| {
        let mut value = cell.get();
        value.enrichments += 1;
        cell.set(value);
    });
}

pub(super) fn record_failure_simulation() {
    WORK.with(|cell| {
        let mut value = cell.get();
        value.failure_simulations += 1;
        cell.set(value);
    });
}

pub(super) fn record_tarjan_step() {
    WORK.with(|cell| {
        let mut value = cell.get();
        value.tarjan_steps += 1;
        cell.set(value);
    });
    CANCEL_DURING.with(|hook| {
        let ready = hook
            .borrow()
            .as_ref()
            .is_some_and(|(step, _)| *step == work().tarjan_steps);
        if ready {
            hook.borrow_mut().take().unwrap().1.cancel();
        }
    });
}

/// Arms a one-shot hook that cancels `caller` when the DFS reaches step `steps`.
pub(crate) fn cancel_after_tarjan_steps(steps: usize, caller: &CancellationToken) {
    CANCEL_DURING.with(|hook| *hook.borrow_mut() = Some((steps, caller.clone())));
}

pub(crate) fn cases() -> Vec<NetworkSnapshot> {
    let mixed = SnapshotBuilder::with_nodes(9)
        .backbone(0)
        .backbone(5)
        .mutual(0, 1)
        .mutual_at(1, 2, 10.0)
        .mutual_at(1, 3, 9.95)
        .mutual_at(3, 4, 9.94)
        .mutual(5, 6)
        .mutual(6, 7)
        .directed(0, 8, 20.0)
        .build();
    let mut disabled = mixed.clone();
    Arc::make_mut(&mut disabled.nodes)[3].enabled = false;
    Arc::make_mut(&mut disabled.nodes)[5].enabled = false;
    let directed_bypass = SnapshotBuilder::with_nodes(5)
        .backbone(0)
        .mutual(0, 1)
        .mutual(1, 2)
        .directed(0, 3, 20.0)
        .directed(3, 2, 20.0)
        .directed(2, 4, 20.0)
        .directed(4, 0, 20.0)
        .build();
    let mut result = vec![
        fixtures::chain(7),
        fixtures::star(6),
        fixtures::ring(5),
        fixtures::diamond(),
        fixtures::two_components(),
        fixtures::asymmetric_mesh(),
        mixed,
        disabled,
        directed_bypass,
    ];
    let mut rng = 0x12ac_8074_6314_0867u64;
    for case in 0..24 {
        let mut builder = SnapshotBuilder::with_nodes(8).backbone(0).backbone(4);
        for from in 0..8 {
            for to in 0..8 {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                if (rng >> 32) % 100 < 30 {
                    builder = builder.directed(from, to, ((rng >> 16) % 9) as f32 * 5.0);
                }
            }
        }
        let mut snapshot = builder.build();
        if case % 2 == 0 {
            Arc::make_mut(&mut snapshot.nodes)[3].enabled = false;
        }
        for (index, edge) in Arc::make_mut(&mut snapshot.edges).iter_mut().enumerate() {
            if index % 5 == 0 {
                edge.success_probability = 0.5;
            }
            if index % 7 == 0 {
                edge.phy_rate_bps = 500_000.0;
            }
        }
        result.push(snapshot);
    }
    result
}

pub(crate) fn policies() -> Vec<LinkPolicy> {
    vec![
        any_link(),
        at_least(10.0),
        LinkPolicy {
            minimum_success_ppm: 900_000,
            minimum_phy_rate_bps: 900_000,
            require_enabled_radios: true,
            ..at_least(20.0)
        },
    ]
}

fn assert_resilience_eq(actual: &ResilienceResult, expected: &ResilienceResult) {
    let points = |result: &ResilienceResult| {
        result
            .articulation_points
            .iter()
            .map(|point| {
                (
                    point.node,
                    point.newly_disconnected_nodes,
                    point.components_created,
                    point.topology_impact_score,
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(points(actual), points(expected));
    assert_eq!(actual.bridges, expected.bridges);
}

#[test]
fn detailed_outputs_match_legacy_for_scope_policy_direction_and_disabled_nodes() {
    for snapshot in cases() {
        for policy in policies() {
            for scoped in [false, true] {
                let token = CancellationToken::new();
                let expected = legacy_articulation(&snapshot, &policy, scoped, &token).unwrap();
                let actual =
                    analyze_articulation_points_cancellable(&snapshot, &policy, scoped, &token)
                        .unwrap();
                assert_resilience_eq(&actual, &expected);
            }
        }
    }
}

fn assert_sweep_eq(actual: &NMinusOneResult, expected: &NMinusOneResult) {
    let rows = |result: &NMinusOneResult| {
        result
            .rows
            .iter()
            .map(|row| {
                (
                    row.failed_node,
                    row.newly_disconnected,
                    row.largest_component_after,
                    row.components_after,
                    row.severity.to_bits(),
                    row.population_lost.map(f64::to_bits),
                    row.coverage_cells_lost,
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(rows(actual), rows(expected));
    assert_eq!(actual.scope_size, expected.scope_size);
    assert_eq!(actual.canceled, expected.canceled);
    assert_eq!(actual.warnings, expected.warnings);
}

#[test]
fn quick_sweep_matches_expected_rows_on_symmetric_and_directed_networks() {
    for snapshot in cases() {
        for policy in policies() {
            for direction in [
                ServiceDirection::TwoWay,
                ServiceDirection::Downlink,
                ServiceDirection::Uplink,
            ] {
                let options = FailureOptions {
                    backbone: if direction == ServiceDirection::TwoWay {
                        Vec::new()
                    } else {
                        vec![0, (snapshot.nodes.len() - 1) as NodeIx, 0]
                    },
                    direction,
                };
                let cancel = CancellationToken::new();
                let mut legacy_targets: Vec<_> =
                    legacy_articulation(&snapshot, &policy, false, &cancel)
                        .unwrap()
                        .articulation_points
                        .into_iter()
                        .map(|point| point.node)
                        .collect();
                legacy_targets.extend(resolve_backbone(&snapshot, &options).unwrap());
                legacy_targets.sort_unstable();
                legacy_targets.dedup();
                legacy_targets.retain(|&ix| snapshot.nodes[usize::from(ix)].enabled);
                let asymmetric = snapshot.edges.iter().any(|edge| {
                    edge.from != edge.to
                        && snapshot.nodes[usize::from(edge.from)].enabled
                        && snapshot.nodes[usize::from(edge.to)].enabled
                        && policy.accepts(edge)
                        && !snapshot.outgoing[usize::from(edge.to)].iter().any(|&ix| {
                            let reverse = &snapshot.edges[ix as usize];
                            reverse.to == edge.from && policy.accepts(reverse)
                        })
                });
                let expected_scope = if asymmetric {
                    SweepScope::AllNodes
                } else {
                    SweepScope::Selected(legacy_targets)
                };
                let mut expected = n_minus_one_sweep(
                    &snapshot,
                    &policy,
                    &options,
                    &expected_scope,
                    None,
                    None,
                    &cancel,
                    &|_| {},
                )
                .unwrap();
                let actual = n_minus_one_sweep(
                    &snapshot,
                    &policy,
                    &options,
                    &SweepScope::ArticulationPointsOnly,
                    None,
                    None,
                    &cancel,
                    &|_| {},
                )
                .unwrap();
                if asymmetric {
                    expected.warnings.push(
                        crate::analysis::warnings::AnalysisWarning::FastSweepExpandedForOneWayLinks,
                    );
                }
                assert_sweep_eq(&actual, &expected);
            }
        }
    }
}

#[test]
fn quick_target_preparation_executes_no_discarded_failure_simulations() {
    let snapshot = fixtures::chain(64);
    reset_work();
    let result = n_minus_one_sweep(
        &snapshot,
        &any_link(),
        &FailureOptions::default(),
        &SweepScope::ArticulationPointsOnly,
        None,
        None,
        &CancellationToken::new(),
        &|_| {},
    )
    .unwrap();
    let actual = work();
    assert_eq!(
        result
            .rows
            .iter()
            .map(|row| row.failed_node)
            .collect::<Vec<_>>(),
        (0..63).collect::<Vec<_>>()
    );
    eprintln!(
        "quick targets on 64-node chain: {actual:?}, rows={}",
        result.rows.len()
    );
    assert_eq!((actual.enrichments, actual.failure_simulations), (0, 0));
}

#[test]
fn quick_cancellation_stops_during_target_discovery_using_the_callers_token() {
    let cancel = CancellationToken::new();
    let progress = AtomicU64::new(0);
    reset_work();
    cancel_after_tarjan_steps(8, &cancel);
    let result = n_minus_one_sweep(
        &fixtures::chain(64),
        &any_link(),
        &FailureOptions::default(),
        &SweepScope::ArticulationPointsOnly,
        None,
        None,
        &cancel,
        &|_| {
            progress.fetch_add(1, Ordering::Relaxed);
        },
    );
    assert!(matches!(result, Err(AnalysisError::Canceled)));
    assert!(cancel.is_canceled());
    assert_eq!(progress.load(Ordering::Relaxed), 0);
    assert_eq!(
        work(),
        Work {
            tarjan_steps: 8,
            ..Work::default()
        }
    );
}

#[test]
fn detailed_impacts_still_measure_directed_service_after_mutual_discovery() {
    let snapshot = SnapshotBuilder::with_nodes(5)
        .backbone(0)
        .mutual(0, 1)
        .mutual(1, 2)
        .directed(0, 3, 20.0)
        .directed(3, 2, 20.0)
        .directed(2, 4, 20.0)
        .directed(4, 0, 20.0)
        .build();
    reset_work();
    let result = analyze_articulation_points(&snapshot, &any_link(), false);
    assert_eq!(result.articulation_points.len(), 1);
    let point = &result.articulation_points[0];
    assert_eq!(
        (
            point.node,
            point.components_created,
            point.newly_disconnected_nodes,
            point.topology_impact_score
        ),
        (1, 2, 0, 0)
    );
    assert_eq!((work().enrichments, work().failure_simulations), (1, 1));
}

// Frozen pre-PC01 traversal and enrichment, independent of the new discovery boundary.
pub(crate) fn legacy_articulation(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    limit_to_backbone_reachable: bool,
    cancel: &CancellationToken,
) -> Result<ResilienceResult, AnalysisError> {
    let n = snapshot.nodes.len();

    // First, build mutual graph adjacency
    let mut mutual_adj = vec![Vec::new(); n];
    let mut mutual_edges = vec![Vec::new(); n];

    for (i, node) in snapshot.nodes.iter().enumerate() {
        if !node.enabled {
            continue;
        }

        for &edge_ix in snapshot.outgoing[i].iter() {
            let edge = &snapshot.edges[edge_ix as usize];
            if !policy.accepts(edge) {
                continue;
            }

            let to_i = usize::from(edge.to);
            if !snapshot.nodes[to_i].enabled {
                continue;
            }

            if snapshot
                .find_edge(edge.to, node.ix)
                .is_some_and(|reverse| policy.accepts(&snapshot.edges[reverse as usize]))
            {
                mutual_adj[i].push(edge.to);
                mutual_edges[i].push(edge_ix);
            }
        }
    }

    // Tarjan's DFS. The traversal state travels together in one struct rather
    // than as ten separate `&mut` parameters threaded through the traversal.
    struct Frame {
        node: usize,
        parent: Option<usize>,
        incoming_edge: Option<EdgeIx>,
        next_neighbor: usize,
        children: usize,
    }

    struct Tarjan<'a> {
        timer: i32,
        tin: Vec<i32>,
        low: Vec<i32>,
        visited: Vec<bool>,
        is_articulation: Vec<bool>,
        bridges: Vec<EdgeIx>,
        mutual_adj: &'a [Vec<NodeIx>],
        mutual_edges: &'a [Vec<EdgeIx>],
        scope_filter: &'a [bool],
    }

    impl Tarjan<'_> {
        fn dfs_iterative(
            &mut self,
            start: usize,
            cancel: &CancellationToken,
        ) -> Result<(), AnalysisError> {
            self.visited[start] = true;
            self.timer += 1;
            self.tin[start] = self.timer;
            self.low[start] = self.timer;
            let mut stack = vec![Frame {
                node: start,
                parent: None,
                incoming_edge: None,
                next_neighbor: 0,
                children: 0,
            }];

            while !stack.is_empty() {
                cancel.check()?;
                let frame_index = stack.len() - 1;
                let node = stack[frame_index].node;
                if stack[frame_index].next_neighbor == self.mutual_adj[node].len() {
                    let finished = stack.pop().expect("stack has a frame");
                    if let Some(parent) = finished.parent {
                        self.low[parent] = cmp::min(self.low[parent], self.low[finished.node]);
                        if self.low[finished.node] > self.tin[parent] {
                            self.bridges
                                .push(finished.incoming_edge.expect("child traversal has an edge"));
                        }
                        if stack.last().and_then(|frame| frame.parent).is_some()
                            && self.low[finished.node] >= self.tin[parent]
                        {
                            self.is_articulation[parent] = true;
                        }
                    } else if finished.children > 1 {
                        self.is_articulation[finished.node] = true;
                    }
                    continue;
                }

                let edge_position = stack[frame_index].next_neighbor;
                stack[frame_index].next_neighbor += 1;
                let neighbor = usize::from(self.mutual_adj[node][edge_position]);
                if stack[frame_index].parent == Some(neighbor) || !self.scope_filter[neighbor] {
                    continue;
                }

                if self.visited[neighbor] {
                    self.low[node] = cmp::min(self.low[node], self.tin[neighbor]);
                    continue;
                }

                stack[frame_index].children += 1;
                self.visited[neighbor] = true;
                self.timer += 1;
                self.tin[neighbor] = self.timer;
                self.low[neighbor] = self.timer;
                stack.push(Frame {
                    node: neighbor,
                    parent: Some(node),
                    incoming_edge: Some(self.mutual_edges[node][edge_position]),
                    next_neighbor: 0,
                    children: 0,
                });
            }
            Ok(())
        }
    }

    // Optionally filter to only backbone reachable component
    let mut scope_filter = vec![true; n];
    if limit_to_backbone_reachable {
        let default_backbones: Vec<NodeIx> = snapshot
            .nodes
            .iter()
            .filter(|n| n.is_backbone && n.enabled)
            .map(|n| n.ix)
            .collect();
        let dl = multi_source_reachable(snapshot, &default_backbones, false, policy);
        let ul = multi_source_reachable(snapshot, &default_backbones, true, policy);
        for i in 0..n {
            scope_filter[i] = dl[i] && ul[i];
        }
    }

    let mut tarjan = Tarjan {
        timer: 0,
        tin: vec![-1; n],
        low: vec![-1; n],
        visited: vec![false; n],
        is_articulation: vec![false; n],
        bridges: Vec::new(),
        mutual_adj: &mutual_adj,
        mutual_edges: &mutual_edges,
        scope_filter: &scope_filter,
    };

    for (i, &in_scope) in scope_filter.iter().enumerate() {
        if in_scope && !tarjan.visited[i] && snapshot.nodes[i].enabled {
            tarjan.dfs_iterative(i, cancel)?;
        }
    }

    let Tarjan {
        is_articulation,
        bridges,
        ..
    } = tarjan;

    // Baseline component count, so each articulation point can report how many
    // pieces its own component falls into rather than a placeholder.
    let disabled: Vec<bool> = (0..n).map(|i| !snapshot.nodes[i].enabled).collect();
    let (components_before, _) =
        crate::analysis::sweep::component_sizes_excluding(&mutual_adj, &disabled);

    let baseline_conn = analyze_backbone_connectivity(snapshot, policy, None);
    let baseline_reachable: Vec<bool> = baseline_conn
        .statuses
        .iter()
        .map(|s| s.two_way_reachable)
        .collect();

    let mut articulation_points = Vec::new();

    for (i, &is_art) in is_articulation.iter().enumerate() {
        cancel.check()?;
        if is_art && scope_filter[i] {
            // Compute topology impact by simulating failure
            let impact = simulate_node_failure_topology(
                snapshot,
                policy,
                snapshot.nodes[i].ix,
                &baseline_reachable,
            );

            let mut without_point = disabled.clone();
            without_point[i] = true;
            let (components_after, _) =
                crate::analysis::sweep::component_sizes_excluding(&mutual_adj, &without_point);

            articulation_points.push(ArticulationPointResult {
                node: snapshot.nodes[i].ix,
                newly_disconnected_nodes: impact.newly_disconnected_nodes.len(),
                // Removing the point turns its one component into several; the
                // rest of the graph's component count is unchanged.
                components_created: (components_after + 1).saturating_sub(components_before),
                topology_impact_score: impact.newly_disconnected_nodes.len(),
            });
        }
    }

    // Sort by impact score descending
    articulation_points.sort_by_key(|point| std::cmp::Reverse(point.topology_impact_score));

    Ok(ResilienceResult {
        articulation_points,
        bridges,
    })
}
