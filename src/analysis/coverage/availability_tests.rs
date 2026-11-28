//! Regression coverage for validating sweep coverage once while retaining fresh
//! availability checks for callers that can mutate public mask words.

use super::*;
use crate::analysis::fixtures::{SnapshotBuilder, any_link, chain};
use crate::analysis::jobs::{AnalysisError, CancellationToken};
use crate::analysis::service::{BaselineService, incremental_service_loss};
use crate::analysis::snapshot::{LinkPolicy, NetworkSnapshot, NodeIx};
use crate::analysis::sweep::*;
use crate::analysis::warnings::AnalysisWarning;
use crate::engine::population::PopulationManager;
use rayon::prelude::*;
use std::cell::Cell;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Work {
    pub index_checks: usize,
    pub mask_probes: usize,
    pub word_probes: usize,
}

thread_local! {
    static WORK: Cell<Work> = Cell::new(Work::default());
}

pub(super) fn record_work(update: impl FnOnce(&mut Work)) {
    WORK.with(|counter| {
        let mut work = counter.get();
        update(&mut work);
        counter.set(work);
    });
}

fn with_bits(nodes: usize, cells: usize, entries: &[(usize, usize)]) -> CoverageIndex {
    let mut index = CoverageIndex::new_empty(ScenarioRevision(1), nodes, cells);
    for &(node, cell) in entries {
        Arc::make_mut(&mut index.two_way_masks[node]).set_bit(cell);
    }
    index
}

fn assert_sweep_eq(actual: &NMinusOneResult, expected: &NMinusOneResult) {
    let records = |result: &NMinusOneResult| {
        result
            .rows
            .iter()
            .map(|row| {
                (
                    row.failed_node,
                    row.newly_disconnected,
                    row.components_after,
                    row.largest_component_after,
                    row.severity.to_bits(),
                    row.coverage_cells_lost,
                    row.population_lost.map(f64::to_bits),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(records(actual), records(expected));
    assert_eq!(actual.scope_size, expected.scope_size);
    assert_eq!(actual.canceled, expected.canceled);
    assert_eq!(actual.warnings, expected.warnings);
}

struct PopulationFixture {
    manager: PopulationManager,
    centers: Vec<(f64, f64)>,
    // Drop the manager/decoder before attempting to remove its local directory.
    _cache: tempfile::TempDir,
}

fn population_fixture() -> PopulationFixture {
    let cache = tempfile::tempdir().unwrap();
    {
        let file =
            std::fs::File::create(cache.path().join("usa_ppp_2020_UNadj_constrained.tif")).unwrap();
        let mut encoder = tiff::encoder::TiffEncoder::new(file).unwrap();
        let mut image = encoder
            .new_image::<tiff::encoder::colortype::Gray32Float>(130, 1)
            .unwrap();
        image
            .encoder()
            .write_tag(
                tiff::tags::Tag::ModelPixelScaleTag,
                &[0.001, 0.001, 0.0][..],
            )
            .unwrap();
        image
            .encoder()
            .write_tag(
                tiff::tags::Tag::ModelTiepointTag,
                &[0.0, 0.0, 0.0, 0.0, 0.001, 0.0][..],
            )
            .unwrap();
        image
            .write_data(&(1..=130).map(|value| value as f32).collect::<Vec<_>>())
            .unwrap();
    }
    // No providers are configured. Only this generated local raster is loaded.
    let manager = PopulationManager::with_sources(Some(cache.path().to_owned()), Vec::new());
    assert!(manager.load_cached_country("USA"));
    let centers = (0..130)
        .map(|cell| (0.0005, (cell as f64 + 0.5) * 0.001))
        .collect::<Vec<_>>();
    assert!(manager.sum_population_from_centers(&centers) > 0.0);
    PopulationFixture {
        manager,
        centers,
        _cache: cache,
    }
}

#[test]
fn complete_sweep_rows_and_warnings_match_legacy_coverage_availability() {
    let population = population_fixture();
    let mut known_empty = with_bits(4, 130, &[]);
    known_empty.downlink_masks = Some(known_empty.two_way_masks.clone());
    known_empty.uplink_masks = Some(known_empty.two_way_masks.clone());
    let indexes = vec![
        None,
        Some(with_bits(4, 130, &[])),
        Some(with_bits(4, 0, &[])),
        Some(with_bits(0, 130, &[])),
        Some(known_empty),
        Some(with_bits(4, 130, &[(0, 0)])),
        Some(with_bits(4, 130, &[(3, 129)])),
        Some(with_bits(4, 130, &[(0, 64), (1, 64), (2, 64), (3, 64)])),
        Some(with_bits(
            4,
            130,
            &[(0, 0), (1, 64), (1, 65), (2, 129), (3, 128)],
        )),
    ];
    let disconnected = SnapshotBuilder::with_nodes(4)
        .backbone(0)
        .chain_through(&[0, 1, 2])
        .build();
    for snapshot in [chain(4), disconnected] {
        for index in &indexes {
            for scope in [
                SweepScope::AllNodes,
                SweepScope::ArticulationPointsOnly,
                SweepScope::Selected(vec![3, 1, 1]),
            ] {
                for (centers, manager) in [
                    (None, None),
                    (Some(population.centers.as_slice()), None),
                    (None, Some(&population.manager)),
                    (
                        Some(population.centers.as_slice()),
                        Some(&population.manager),
                    ),
                ] {
                    let cancel = CancellationToken::new();
                    let expected = legacy_sweep(
                        &snapshot,
                        &any_link(),
                        &FailureOptions::default(),
                        &scope,
                        index.as_ref(),
                        centers,
                        manager,
                        &cancel,
                        &|_| {},
                    )
                    .unwrap();
                    let actual = n_minus_one_sweep(
                        &snapshot,
                        &any_link(),
                        &FailureOptions::default(),
                        &scope,
                        index.as_ref(),
                        centers,
                        manager,
                        &cancel,
                        &|_| {},
                    )
                    .unwrap();
                    assert_sweep_eq(&actual, &expected);
                }
            }
        }
    }
}

#[test]
fn disconnected_coverage_is_available_but_loses_zero_service() {
    let snapshot = SnapshotBuilder::with_nodes(4)
        .backbone(0)
        .chain_through(&[0, 1, 2])
        .build();
    let index = with_bits(4, 130, &[(3, 129)]);
    let result = n_minus_one_sweep(
        &snapshot,
        &any_link(),
        &FailureOptions::default(),
        &SweepScope::AllNodes,
        Some(&index),
        None,
        None,
        &CancellationToken::new(),
        &|_| {},
    )
    .unwrap();
    assert!(
        result
            .rows
            .iter()
            .all(|row| row.coverage_cells_lost == Some(0) && row.population_lost.is_none())
    );
    assert!(result.warnings.is_empty());
    let empty = with_bits(4, 130, &[]);
    let unavailable = n_minus_one_sweep(
        &snapshot,
        &any_link(),
        &FailureOptions::default(),
        &SweepScope::AllNodes,
        Some(&empty),
        None,
        None,
        &CancellationToken::new(),
        &|_| {},
    )
    .unwrap();
    assert!(
        unavailable
            .rows
            .iter()
            .all(|row| row.coverage_cells_lost.is_none())
    );
}

#[test]
fn public_incremental_wrapper_rechecks_mutated_and_replaced_masks() {
    let mut index = with_bits(2, 130, &[]);
    let baseline = BaselineService::new(&index, &[true, true]);
    assert_eq!(
        incremental_service_loss(&baseline, None, &[], None, None),
        (None, None)
    );
    assert_eq!(
        incremental_service_loss(&baseline, Some(&index), &[], None, None),
        (None, None)
    );
    Arc::make_mut(&mut index.two_way_masks[0]).words[0] = 1;
    assert_eq!(
        incremental_service_loss(&baseline, Some(&index), &[], None, None),
        (Some(0), None)
    );
    Arc::make_mut(&mut index.two_way_masks[0]).words[0] = 0;
    assert_eq!(
        incremental_service_loss(&baseline, Some(&index), &[], None, None),
        (None, None)
    );
    Arc::make_mut(&mut index.two_way_masks[1]).set_bit(129);
    assert_eq!(
        incremental_service_loss(&baseline, Some(&index), &[], None, None),
        (Some(0), None)
    );
    index.two_way_masks[1] = Arc::new(DenseBitSet::new(130));
    assert_eq!(
        incremental_service_loss(&baseline, Some(&index), &[], None, None),
        (None, None)
    );
}

fn assert_one_availability_scan(late: bool) {
    // Running the real parallel iterator in one dedicated worker keeps every
    // measured probe on one test-local counter, independent of other tests.
    rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap().install(|| {
        let snapshot = chain(32);
        let index = with_bits(32, 4096, &[if late { (31, 4095) } else { (0, 0) }]);
        WORK.with(|counter| counter.set(Work::default()));
        let expected = legacy_sweep(&snapshot, &any_link(), &FailureOptions::default(),
            &SweepScope::AllNodes, Some(&index), None, None, &CancellationToken::new(), &|_| {}).unwrap();
        let legacy_work = WORK.with(Cell::get);
        WORK.with(|counter| counter.set(Work::default()));
        let actual = n_minus_one_sweep(&snapshot, &any_link(), &FailureOptions::default(),
            &SweepScope::AllNodes, Some(&index), None, None, &CancellationToken::new(), &|_| {}).unwrap();
        let actual_work = WORK.with(Cell::get);
        assert_sweep_eq(&actual, &expected);
        eprintln!("coverage availability: late={late}, legacy={legacy_work:?}, actual={actual_work:?}, rows={}", actual.rows.len());
        // Legacy re-checks per row (32) plus once up front. Each late scan reads all
        // 32 masks * 64 words = 2048 words, so 33 * 2048 = 67_584.
        assert_eq!(legacy_work.index_checks, 33);
        assert_eq!(legacy_work.word_probes, if late { 67_584 } else { 33 });
        assert_eq!(actual_work, Work { index_checks: 1, mask_probes: if late { 32 } else { 1 },
            word_probes: if late { 2048 } else { 1 } });
    });
}

#[test]
fn early_coverage_is_checked_once_for_the_entire_sweep() {
    assert_one_availability_scan(false);
}

#[test]
fn late_coverage_words_are_probed_once_for_the_entire_sweep() {
    assert_one_availability_scan(true);
}

#[test]
fn missing_and_empty_coverage_do_not_add_per_row_checks() {
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap()
        .install(|| {
            let empty = with_bits(32, 4096, &[]);
            for (index, expected_work) in [
                (None, Work::default()),
                (
                    Some(&empty),
                    Work {
                        index_checks: 1,
                        mask_probes: 32,
                        word_probes: 2048,
                    },
                ),
            ] {
                WORK.with(|counter| counter.set(Work::default()));
                let result = n_minus_one_sweep(
                    &chain(32),
                    &any_link(),
                    &FailureOptions::default(),
                    &SweepScope::AllNodes,
                    index,
                    None,
                    None,
                    &CancellationToken::new(),
                    &|_| {},
                )
                .unwrap();
                assert_eq!(WORK.with(Cell::get), expected_work);
                assert_eq!(result.rows.len(), 32);
                assert!(
                    result
                        .rows
                        .iter()
                        .all(|row| row.coverage_cells_lost.is_none()
                            && row.population_lost.is_none())
                );
            }
        });
}

#[test]
fn canceling_after_one_scenario_preserves_partial_rows_and_warnings() {
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap()
        .install(|| {
            let snapshot = chain(4);
            let index = with_bits(4, 130, &[(3, 129)]);
            let legacy_cancel = CancellationToken::new();
            let expected = legacy_sweep(
                &snapshot,
                &any_link(),
                &FailureOptions::default(),
                &SweepScope::AllNodes,
                Some(&index),
                None,
                None,
                &legacy_cancel,
                &|_| legacy_cancel.cancel(),
            )
            .unwrap();
            let cancel = CancellationToken::new();
            let actual = n_minus_one_sweep(
                &snapshot,
                &any_link(),
                &FailureOptions::default(),
                &SweepScope::AllNodes,
                Some(&index),
                None,
                None,
                &cancel,
                &|_| cancel.cancel(),
            )
            .unwrap();
            assert_sweep_eq(&actual, &expected);
            assert_eq!(actual.rows.len(), 1);
            assert!(actual.canceled);
            assert_eq!(
                actual.warnings,
                vec![AnalysisWarning::PartialResult {
                    completed: 1,
                    total: 4
                }]
            );
        });
}

// Frozen pre-PC02 sweep: retains the public helper and its per-row availability scan.
#[allow(clippy::too_many_arguments)]
fn legacy_sweep(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    options: &FailureOptions,
    scope: &SweepScope,
    coverage_index: Option<&crate::analysis::coverage::CoverageIndex>,
    cell_centers: Option<&[(f64, f64)]>,
    population_mgr: Option<&crate::engine::population::PopulationManager>,
    cancel: &CancellationToken,
    progress: &(dyn Fn(u64) + Sync),
) -> Result<NMinusOneResult, AnalysisError> {
    let backbone = resolve_backbone(snapshot, options)?;
    let node_count = snapshot.nodes.len();
    let adjacency = mutual_neighbors(snapshot, policy);

    let disabled: Vec<bool> = (0..node_count)
        .map(|i| !snapshot.nodes[i].enabled)
        .collect();
    let baseline =
        backbone_service_state(snapshot, policy, &disabled, &backbone, options.direction);

    // Per-cell serving counts for the unmodified network, built once. Each
    // scenario then costs only what the sites it removes were covering, instead
    // of re-unioning every connected node's coverage mask.
    let baseline_service = coverage_index
        .filter(|index| !index.is_empty())
        .map(|index| crate::analysis::service::BaselineService::new(index, &baseline.connected));

    let targets: Vec<NodeIx> = match scope {
        SweepScope::AllNodes => (0..node_count)
            .filter(|&i| snapshot.nodes[i].enabled)
            .map(|i| i as NodeIx)
            .collect(),
        SweepScope::BackboneConnected => (0..node_count)
            .filter(|&i| baseline.connected[i])
            .map(|i| i as NodeIx)
            .collect(),
        SweepScope::ArticulationPointsOnly => {
            let cuts =
                crate::analysis::resilience::discover_mutual_cuts(snapshot, policy, false, cancel)?;
            let mut points: Vec<NodeIx> = cuts
                .is_articulation
                .iter()
                .enumerate()
                .filter(|(_, is_articulation)| **is_articulation)
                .map(|(index, _)| snapshot.nodes[index].ix)
                .collect();
            // Losing the last gateway disconnects the whole network, so the
            // backbone belongs in this scope even though a hub-and-spoke root
            // is not an articulation point of the mutual graph.
            points.extend(backbone.iter().copied());
            points.sort_unstable();
            points.dedup();
            points.retain(|&ix| snapshot.nodes[usize::from(ix)].enabled);
            points
        }
        SweepScope::Selected(list) => {
            let mut selected = list.clone();
            selected.sort_unstable();
            selected.dedup();
            if let Some(&bad) = selected.iter().find(|&&ix| usize::from(ix) >= node_count) {
                return Err(AnalysisError::InvalidInput(format!(
                    "node index {bad} is outside the snapshot"
                )));
            }
            selected
        }
    };

    let scope_size = targets.len();
    let completed = std::sync::atomic::AtomicU64::new(0);

    let mut rows: Vec<NMinusOneRow> = targets
        .par_iter()
        .filter_map(|&failed| {
            if cancel.is_canceled() {
                return None;
            }

            let mut excluded = disabled.clone();
            excluded[usize::from(failed)] = true;
            let after =
                backbone_service_state(snapshot, policy, &excluded, &backbone, options.direction);
            let newly_disconnected_vec: Vec<NodeIx> = (0..node_count)
                .filter(|&i| {
                    i != usize::from(failed) && baseline.connected[i] && !after.connected[i]
                })
                .map(|i| i as NodeIx)
                .collect();
            let newly_disconnected = newly_disconnected_vec.len();

            // Coverage loss from the precomputed baseline rather than a fresh
            // union per scenario. Redundancy is not reported here: it needs a
            // full per-cell serving count for the surviving set, which is the
            // per-scenario cost this exists to avoid.
            let (coverage_cells_lost, population_lost) = match &baseline_service {
                Some(baseline_service) => {
                    let mut removed_nodes: Vec<usize> = newly_disconnected_vec
                        .iter()
                        .map(|&node| usize::from(node))
                        .collect();
                    removed_nodes.push(usize::from(failed));
                    crate::analysis::service::incremental_service_loss(
                        baseline_service,
                        coverage_index,
                        &removed_nodes,
                        cell_centers,
                        population_mgr,
                    )
                }
                None => (None, None),
            };

            let (components_after, largest_after) =
                component_sizes_excluding(&adjacency, &excluded);

            let surviving = node_count.saturating_sub(1).max(1) as f64;
            let fragmentation = (1.0 - largest_after as f64 / surviving).clamp(0.0, 1.0);
            let severity = newly_disconnected as f64 + 0.5 * fragmentation;

            let done = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            progress(done);

            Some(NMinusOneRow {
                failed_node: failed,
                newly_disconnected,
                largest_component_after: largest_after,
                components_after,
                severity,
                population_lost,
                coverage_cells_lost,
            })
        })
        .collect();

    rows.sort_by_key(|row| row.failed_node);
    let canceled = rows.len() < scope_size;
    if canceled && rows.is_empty() {
        return Err(AnalysisError::Canceled);
    }

    let mut warnings = Vec::new();
    if canceled {
        warnings.push(AnalysisWarning::PartialResult {
            completed: rows.len(),
            total: scope_size,
        });
    }

    Ok(NMinusOneResult {
        rows,
        scope_size,
        canceled,
        warnings,
    })
}
