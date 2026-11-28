//! Service impact of a node failure: who loses coverage, and how much demand
//! sits under the coverage that disappears.
//!
//! A cell counts as served only when a site covers it *and*
//! that site still has the required path to the backbone, so both the baseline
//! and the post-failure union are taken over backbone-connected sites rather than
//! over every site that happens to be switched on. See also
//! docs/concepts/network-analysis.md, section 10.

use crate::analysis::coverage::CoverageIndex;
use crate::analysis::snapshot::NodeIx;
use crate::analysis::warnings::AnalysisWarning;
use crate::engine::population::PopulationManager;

/// Summary of a selected node's failure impact on the network, including demand figures.
/// `resilience::FailureImpactSummary` is the topology-only counterpart.
#[derive(Clone, Debug)]
pub struct ServiceImpactSummary {
    pub failed_node: NodeIx,
    pub newly_disconnected_nodes: Vec<NodeIx>,
    /// `None` when no population dataset or coverage grid was available. Never
    /// `Some(0)` standing in for "not measured".
    pub population_lost: Option<f64>,
    /// `"Name [id]"` for each facility served before the failure and definitely unserved after.
    pub facilities_lost: Vec<String>,
    /// `None` when no facility inventory is configured.
    pub facility_service: Option<Vec<crate::analysis::facilities::FacilityStatus>>,
    /// Cells served before and not after; `None` when two-way coverage was unavailable.
    pub coverage_cells_lost: Option<u64>,
    /// Cells that keep service but drop from two serving sites to one.
    pub redundancy_cells_lost: Option<u64>,
    pub warnings: Vec<AnalysisWarning>,
}

/// Which nodes hold backbone service before and after the failure.
///
/// Both masks are indexed by `NodeIx` and come from the caller's connectivity
/// pass, so this module never has to re-derive reachability or guess at it.
pub struct ServiceScenario<'a> {
    pub baseline_connected: &'a [bool],
    pub surviving_connected: &'a [bool],
}

/// One scenario plus the datasets available to measure it.
pub struct ServiceInputs<'a> {
    pub facilities: Option<&'a crate::analysis::facilities::FacilityIndex>,
    pub scenario: ServiceScenario<'a>,
    pub coverage_index: Option<&'a CoverageIndex>,
    pub cell_centers: Option<&'a [(f64, f64)]>,
    pub population: Option<&'a PopulationManager>,
    /// Count cells that drop from two serving sites to one.
    ///
    /// This builds a per-cell serving count, which is `O(N_connected * C)` — the
    /// cost §14 of the analysis plan warns against repeating per scenario. Fine for a
    /// single selected-node failure; leave it off for an N-1 sweep, where it
    /// would be paid once per failed node.
    pub include_redundancy: bool,
}

/// Population under a set of coverage cells. Cells without a center are skipped; an empty set
/// gives 0.0, so callers must decide separately whether population was measured at all.
fn population_under(
    cells: impl Iterator<Item = usize>,
    centers: &[(f64, f64)],
    population: &PopulationManager,
) -> f64 {
    let affected: Vec<(f64, f64)> = cells
        .filter_map(|cell| centers.get(cell).copied())
        .collect();
    if affected.is_empty() {
        return 0.0;
    }
    population.sum_population_from_centers(&affected)
}

/// Computes the service impact of failing a specific node.
///
/// Costs `O(N_connected * W + affected_cells)`: the unions are word-wise over
/// the coverage bitsets, and only cells that actually changed state are visited
/// individually. With `include_redundancy` it also pays an `O(N_connected * C)` per-cell count.
///
/// Runs on the calling thread; large coverage grids make this a worker-thread call. Missing
/// inputs yield `None` fields plus a warning rather than zeros.
pub fn calculate_failure_impact(
    failed_node: NodeIx,
    newly_disconnected: Vec<NodeIx>,
    inputs: &ServiceInputs<'_>,
) -> ServiceImpactSummary {
    let ServiceInputs {
        facilities,
        scenario,
        coverage_index,
        cell_centers,
        population: population_mgr,
        include_redundancy,
    } = inputs;
    let include_redundancy = *include_redundancy;
    let mut warnings = Vec::new();
    let mut population_lost = None;
    let mut coverage_cells_lost = None;
    let mut redundancy_cells_lost = None;

    match coverage_index {
        None => warnings.push(AnalysisWarning::CoverageDataUnavailable),
        // An index that exists but covers nothing means coverage was never
        // calculated in a mode this can read, not that the network covers
        // nothing. Reporting zero here would be a confident wrong answer.
        Some(index) if !index.has_two_way_inputs() => {
            warnings.push(AnalysisWarning::CoverageDataUnavailable);
        }
        Some(index) => {
            let connected_nodes = |connected: &[bool]| -> Vec<usize> {
                (0..index.two_way_masks.len())
                    .filter(|&i| connected.get(i).copied().unwrap_or(false))
                    .collect()
            };
            let baseline_nodes = connected_nodes(scenario.baseline_connected);
            let surviving_nodes = connected_nodes(scenario.surviving_connected);

            let mut lost = index.union_for_nodes(&baseline_nodes);
            lost.difference_with(&index.union_for_nodes(&surviving_nodes));
            coverage_cells_lost = Some(lost.count_ones());

            // Redundancy loss is a different metric from service loss: these
            // cells keep a serving site but stop having a spare.
            if include_redundancy {
                redundancy_cells_lost = Some(count_redundancy_lost(
                    index,
                    &baseline_nodes,
                    &surviving_nodes,
                ));
            }

            match (cell_centers, population_mgr) {
                (Some(centers), Some(population)) => {
                    population_lost =
                        Some(population_under(lost.iter_set_bits(), centers, population));
                }
                _ => warnings.push(AnalysisWarning::PopulationDataUnavailable),
            }
        }
    }

    let facility_service = facilities
        .map(|index| index.statuses(scenario.baseline_connected, scenario.surviving_connected));
    let facilities_lost = facility_service
        .as_ref()
        .map(|rows| {
            rows.iter()
                .filter(|row| {
                    row.baseline_served == Some(true) && row.surviving_served == Some(false)
                })
                .map(|row| format!("{} [{}]", row.name, row.id))
                .collect()
        })
        .unwrap_or_default();
    ServiceImpactSummary {
        failed_node,
        newly_disconnected_nodes: newly_disconnected,
        population_lost,
        facilities_lost,
        facility_service,
        coverage_cells_lost,
        redundancy_cells_lost,
        warnings,
    }
}

/// Per-cell serving counts for the unmodified network, computed once so a batch
/// of failure scenarios does not each rebuild them.
///
/// Recomputing a scenario from scratch means unioning every connected node's
/// mask, which is `O(N * cells/8)` — across a whole N-1 sweep that is
/// `O(R * N * cells/8)`, the cost §14 of the analysis plan exists to avoid.
pub struct BaselineService {
    /// How many backbone-connected sites cover each cell.
    serving_count: Vec<u16>,
    /// Which sites those were. Needed when scoring a scenario: a site that had
    /// no backbone path was never serving anyone, so removing it takes nothing
    /// away no matter how much ground it covers.
    connected: Vec<bool>,
}

impl BaselineService {
    /// Counts, per cell, how many `connected` sites cover it (two-way masks, saturating).
    pub fn new(index: &CoverageIndex, connected: &[bool]) -> Self {
        let mut serving_count = vec![0u16; index.cell_count];
        for (node, mask) in index.two_way_masks.iter().enumerate() {
            if !connected.get(node).copied().unwrap_or(false) {
                continue;
            }
            for cell in mask.iter_set_bits() {
                serving_count[cell] = serving_count[cell].saturating_add(1);
            }
        }
        Self {
            serving_count,
            connected: connected.to_vec(),
        }
    }

    /// Cells that lose service when exactly `removed` stop serving.
    ///
    /// A cell goes dark only when every site that was serving it is in the
    /// removed set, so the work is proportional to what those sites covered
    /// rather than to the whole raster.
    ///
    /// Sites in `removed` that had no backbone path are skipped rather than
    /// tallied. They contributed nothing to `serving_count`, so counting their
    /// coverage here would make a cell look fully abandoned when a connected
    /// site is still serving it.
    pub fn cells_lost_when_removing(&self, index: &CoverageIndex, removed: &[usize]) -> Vec<usize> {
        let mut tally: std::collections::HashMap<usize, u16> = std::collections::HashMap::new();
        for &node in removed {
            if !self.connected.get(node).copied().unwrap_or(false) {
                continue;
            }
            let Some(mask) = index.two_way_masks.get(node) else {
                continue;
            };
            for cell in mask.iter_set_bits() {
                *tally.entry(cell).or_insert(0) += 1;
            }
        }

        let mut lost: Vec<usize> = tally
            .into_iter()
            .filter(|&(cell, removed_here)| {
                let served = self.serving_count.get(cell).copied().unwrap_or(0);
                served > 0 && removed_here >= served
            })
            .map(|(cell, _)| cell)
            .collect();
        // Sorted so a population sum over these cells is order-independent and
        // the result does not depend on hash iteration order.
        lost.sort_unstable();
        lost
    }
}

/// A sweep's baseline and the nonempty coverage index it was built from.
/// The immutable borrow keeps the availability proof valid for every scenario;
/// no availability flag is cached on the publicly mutable coverage masks.
pub(crate) struct SweepService<'a> {
    index: &'a CoverageIndex,
    baseline: BaselineService,
}

impl<'a> SweepService<'a> {
    /// `None` when the index covers nothing, so callers report "unavailable" instead of
    /// "zero lost".
    pub(crate) fn new(index: &'a CoverageIndex, connected: &[bool]) -> Option<Self> {
        if index.is_empty() {
            return None;
        }
        Some(Self {
            index,
            baseline: BaselineService::new(index, connected),
        })
    }

    pub(crate) fn loss_when_removing(
        &self,
        removed: &[usize],
        cell_centers: Option<&[(f64, f64)]>,
        population_mgr: Option<&PopulationManager>,
    ) -> (Option<u64>, Option<f64>) {
        incremental_loss_with_available_index(
            &self.baseline,
            self.index,
            removed,
            cell_centers,
            population_mgr,
        )
    }
}

/// Coverage and population lost in one scenario, using the precomputed baseline.
///
/// The counterpart to [`calculate_failure_impact`] for batch work: same answer
/// for the two demand figures, at a cost proportional to the removed sites
/// rather than to every site in the network.
///
/// `removed` is the failed node plus every node it cuts off from the backbone, as dense indices.
/// Returns `(None, None)` when the index covers nothing. Unlike [`calculate_failure_impact`] it
/// does not check `has_two_way_inputs`, so callers must not pass a one-way artifact.
pub fn incremental_service_loss(
    baseline: &BaselineService,
    index: Option<&CoverageIndex>,
    removed: &[usize],
    cell_centers: Option<&[(f64, f64)]>,
    population_mgr: Option<&PopulationManager>,
) -> (Option<u64>, Option<f64>) {
    let Some(index) = index.filter(|index| !index.is_empty()) else {
        return (None, None);
    };
    incremental_loss_with_available_index(baseline, index, removed, cell_centers, population_mgr)
}

fn incremental_loss_with_available_index(
    baseline: &BaselineService,
    index: &CoverageIndex,
    removed: &[usize],
    cell_centers: Option<&[(f64, f64)]>,
    population_mgr: Option<&PopulationManager>,
) -> (Option<u64>, Option<f64>) {
    let lost = baseline.cells_lost_when_removing(index, removed);
    let cells_lost = lost.len() as u64;

    let population_lost = match (cell_centers, population_mgr) {
        (Some(centers), Some(population)) => {
            Some(population_under(lost.into_iter(), centers, population))
        }
        _ => None,
    };
    (Some(cells_lost), population_lost)
}

/// Cells that had at least two serving sites and now have exactly one.
fn count_redundancy_lost(
    index: &CoverageIndex,
    baseline_nodes: &[usize],
    surviving_nodes: &[usize],
) -> u64 {
    let serving_counts = |nodes: &[usize]| -> Vec<u8> {
        let mut per_cell = vec![0u8; index.cell_count];
        for &node in nodes {
            let Some(mask) = index.two_way_masks.get(node) else {
                continue;
            };
            for cell in mask.iter_set_bits() {
                per_cell[cell] = per_cell[cell].saturating_add(1);
            }
        }
        per_cell
    };

    let before = serving_counts(baseline_nodes);
    let after = serving_counts(surviving_nodes);
    before
        .iter()
        .zip(after.iter())
        .filter(|&(&b, &a)| b >= 2 && a == 1)
        .count() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::snapshot::ScenarioRevision;
    use std::sync::Arc;

    /// Three nodes over an 8-cell grid: node 0 covers cells 0-3, node 1 covers
    /// 2-5, node 2 covers 6-7.
    fn index() -> CoverageIndex {
        let mut index = CoverageIndex::new_empty(ScenarioRevision(1), 3, 8);
        let mut set = |node: usize, cells: &[usize]| {
            let mask = Arc::get_mut(&mut index.two_way_masks[node]).unwrap();
            for &cell in cells {
                mask.set_bit(cell);
            }
        };
        set(0, &[0, 1, 2, 3]);
        set(1, &[2, 3, 4, 5]);
        set(2, &[6, 7]);
        index.downlink_masks = Some(index.two_way_masks.clone());
        index.uplink_masks = Some(index.two_way_masks.clone());
        index
    }

    #[test]
    fn coverage_from_a_backbone_isolated_node_never_counts_as_service() {
        let index = index();
        // Node 2 covers cells 6 and 7 but has no backbone path, so those cells
        // were never served and cannot be "lost" when something else fails.
        let impact = calculate_failure_impact(
            1,
            vec![],
            &ServiceInputs {
                facilities: None,
                scenario: ServiceScenario {
                    baseline_connected: &[true, true, false],
                    surviving_connected: &[true, false, false],
                },
                coverage_index: Some(&index),
                cell_centers: None,
                population: None,
                include_redundancy: true,
            },
        );
        // Baseline service was cells 0-5; losing node 1 costs 4 and 5.
        assert_eq!(impact.coverage_cells_lost, Some(2));
        // Cells 2 and 3 keep node 0, so they lose redundancy but not service.
        assert_eq!(impact.redundancy_cells_lost, Some(2));
    }

    #[test]
    fn losing_a_node_whose_coverage_is_fully_overlapped_costs_no_service() {
        let mut index = CoverageIndex::new_empty(ScenarioRevision(1), 2, 8);
        for mask in &mut index.two_way_masks {
            let mask = Arc::get_mut(mask).unwrap();
            for cell in 0..4 {
                mask.set_bit(cell);
            }
        }
        index.downlink_masks = Some(index.two_way_masks.clone());
        index.uplink_masks = Some(index.two_way_masks.clone());
        let impact = calculate_failure_impact(
            1,
            vec![],
            &ServiceInputs {
                facilities: None,
                scenario: ServiceScenario {
                    baseline_connected: &[true, true],
                    surviving_connected: &[true, false],
                },
                coverage_index: Some(&index),
                cell_centers: None,
                population: None,
                include_redundancy: true,
            },
        );
        assert_eq!(impact.coverage_cells_lost, Some(0));
        assert_eq!(impact.redundancy_cells_lost, Some(4));
    }

    #[test]
    fn an_empty_coverage_index_reports_unavailable_rather_than_zero() {
        let index = CoverageIndex::new_empty(ScenarioRevision(1), 3, 8);
        let impact = calculate_failure_impact(
            0,
            vec![],
            &ServiceInputs {
                facilities: None,
                scenario: ServiceScenario {
                    baseline_connected: &[true, true, true],
                    surviving_connected: &[false, true, true],
                },
                coverage_index: Some(&index),
                cell_centers: None,
                population: None,
                include_redundancy: true,
            },
        );
        assert_eq!(impact.coverage_cells_lost, None);
        assert_eq!(impact.population_lost, None);
        assert!(
            impact
                .warnings
                .contains(&AnalysisWarning::CoverageDataUnavailable)
        );
    }

    #[test]
    fn a_missing_population_dataset_is_reported_not_zeroed() {
        let index = index();
        let impact = calculate_failure_impact(
            1,
            vec![],
            &ServiceInputs {
                facilities: None,
                scenario: ServiceScenario {
                    baseline_connected: &[true, true, true],
                    surviving_connected: &[true, false, true],
                },
                coverage_index: Some(&index),
                cell_centers: None,
                population: None,
                include_redundancy: true,
            },
        );
        assert!(impact.coverage_cells_lost.is_some());
        assert_eq!(impact.population_lost, None);
        assert!(
            impact
                .warnings
                .contains(&AnalysisWarning::PopulationDataUnavailable)
        );
    }
}

/// The incremental path exists only to be faster. These check it is also the
/// same answer as recomputing the scenario from scratch, on random coverage,
/// since a fast result that quietly differs is worse than a slow one.
#[cfg(test)]
mod incremental_tests {
    use super::*;
    use crate::analysis::snapshot::ScenarioRevision;
    use std::sync::Arc;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn random_index(rng: &mut Rng, nodes: usize, cells: usize, density: u64) -> CoverageIndex {
        let mut index = CoverageIndex::new_empty(ScenarioRevision(1), nodes, cells);
        for mask in &mut index.two_way_masks {
            let mask = Arc::get_mut(mask).unwrap();
            for cell in 0..cells {
                if rng.next() % 100 < density {
                    mask.set_bit(cell);
                }
            }
        }
        index
    }

    /// Recomputes the scenario the direct way: union the connected sites before
    /// and after, and difference them.
    fn cells_lost_by_full_union(
        index: &CoverageIndex,
        connected: &[bool],
        removed: &[usize],
    ) -> Vec<usize> {
        let nodes_of = |mask: &dyn Fn(usize) -> bool| -> Vec<usize> {
            (0..index.two_way_masks.len())
                .filter(|&n| mask(n))
                .collect()
        };
        let baseline_nodes = nodes_of(&|n| connected.get(n).copied().unwrap_or(false));
        let surviving_nodes =
            nodes_of(&|n| connected.get(n).copied().unwrap_or(false) && !removed.contains(&n));

        let mut lost = index.union_for_nodes(&baseline_nodes);
        lost.difference_with(&index.union_for_nodes(&surviving_nodes));
        lost.iter_set_bits().collect()
    }

    #[test]
    fn incremental_loss_matches_recomputing_the_whole_union() {
        let mut rng = Rng(0x1C0F_FEE0_0000_0001);
        for case in 0..400 {
            let nodes = 6;
            let index = random_index(&mut rng, nodes, 96, 30);

            // A random subset of nodes is backbone-connected, and a random
            // subset of those (plus sometimes a disconnected one) is removed.
            let connected: Vec<bool> = (0..nodes).map(|_| rng.next() % 100 < 70).collect();
            let removed: Vec<usize> = (0..nodes).filter(|_| rng.next() % 100 < 35).collect();

            let baseline = BaselineService::new(&index, &connected);
            let mut incremental = baseline.cells_lost_when_removing(&index, &removed);
            incremental.sort_unstable();

            let mut expected = cells_lost_by_full_union(&index, &connected, &removed);
            expected.sort_unstable();

            assert_eq!(
                incremental, expected,
                "case {case}: connected {connected:?}, removed {removed:?}"
            );
        }
    }

    #[test]
    fn removing_a_site_that_was_never_connected_costs_nothing() {
        let mut rng = Rng(0x1C0F_FEE0_0000_0002);
        let index = random_index(&mut rng, 4, 64, 50);
        // Only node 0 has backbone service; the others cover ground but serve
        // nobody, so losing them cannot take service away.
        let connected = [true, false, false, false];
        let baseline = BaselineService::new(&index, &connected);
        assert!(
            baseline
                .cells_lost_when_removing(&index, &[1, 2, 3])
                .is_empty()
        );
    }

    #[test]
    fn a_cell_with_a_surviving_server_is_not_lost() {
        let mut index = CoverageIndex::new_empty(ScenarioRevision(1), 2, 8);
        for mask in &mut index.two_way_masks {
            let mask = Arc::get_mut(mask).unwrap();
            mask.set_bit(3);
        }
        // Cell 3 is served by both; removing one leaves it served.
        let baseline = BaselineService::new(&index, &[true, true]);
        assert!(baseline.cells_lost_when_removing(&index, &[0]).is_empty());
        // Removing both takes it out.
        assert_eq!(baseline.cells_lost_when_removing(&index, &[0, 1]), vec![3]);
    }

    #[test]
    fn no_coverage_index_yields_no_figures_rather_than_zero() {
        let index = CoverageIndex::new_empty(ScenarioRevision(1), 2, 8);
        let baseline = BaselineService::new(&index, &[true, true]);
        let (cells, population) =
            incremental_service_loss(&baseline, Some(&index), &[0], None, None);
        // An index that covers nothing means coverage was never calculated in a
        // mode this can read, not that nothing is covered.
        assert_eq!(cells, None);
        assert_eq!(population, None);
    }
}
