//! Service impact of a node failure: who loses coverage, and how much demand
//! sits under the coverage that disappears.
//!
//! A cell counts as served only when a site covers it *and*
//! that site still has the required path to the backbone, so both the baseline
//! and the post-failure union are taken over backbone-connected sites rather than
//! over every site that happens to be switched on. See also
//! docs/concepts/network-analysis.md, section 10.

use super::jobs::{AnalysisError, CancellationToken};
use super::population_weights::PopulationWeights;
use crate::analysis::coverage::CoverageIndex;
use crate::analysis::snapshot::NodeIx;
use crate::analysis::warnings::AnalysisWarning;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Completeness {
    #[default]
    Unavailable,
    Partial,
    Complete,
}

impl Completeness {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Partial => "partial",
            Self::Complete => "complete",
        }
    }
}

/// Affected cells are certain changes only. Eligible cells are the study
/// positions with a known verdict in both scenarios. Population coverage
/// uses the affected set as its own, independent denominator.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct ServiceTotals {
    pub coverage_status: Completeness,
    pub study_cells: Option<usize>,
    pub extent: Option<crate::headless::Bounds>,
    pub eligible_cells: Option<usize>,
    pub unknown_cells: Option<usize>,
    pub affected_cells: Option<u64>,
    pub area_km2: Option<f64>,
    pub method: Option<crate::jobs::CoverageAlgorithm>,
    pub radius_m: Option<f64>,
    pub minimum_margin_db_tenths: Option<i16>,
    pub missing_directions: Option<usize>,
    pub population_status: Completeness,
    pub known_population: Option<f64>,
    pub population_known_cells: Option<usize>,
    pub population_missing_cells: Option<usize>,
    pub facility_status: Completeness,
    pub facilities_total: Option<usize>,
    pub facilities_unknown: Option<usize>,
    pub facilities_affected: Option<usize>,
}

impl ServiceTotals {
    pub(super) fn measure(
        index: &CoverageIndex,
        affected: u64,
        cells: impl Iterator<Item = usize>,
        unknown: usize,
        weights: Option<&PopulationWeights>,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        use Completeness::*;
        let summary = weights
            .map(|w| w.summarize_cancellable(cells, cancel))
            .transpose()?;
        let known = summary.map_or(0, |s| s.known_count);
        let missing = affected as usize - known;
        let eligible = index.cell_count - unknown;
        let affected_cells = (eligible != 0).then_some(affected);
        let known_population = summary
            .filter(|s| {
                s.known_sum.is_finite()
                    && (known > 0 || (affected == 0 && unknown == 0 && eligible > 0))
            })
            .map(|s| s.known_sum);
        let source = index.evidence.as_ref();
        let radius_m = source.map(|s| s.receipt.radius_m);
        Ok(Self {
            coverage_status: if eligible == 0 {
                Unavailable
            } else if unknown > 0 {
                Partial
            } else {
                Complete
            },
            study_cells: Some(index.cell_count),
            extent: source.map(|s| s.extent),
            eligible_cells: Some(eligible),
            unknown_cells: Some(unknown),
            affected_cells,
            area_km2: radius_m
                .zip(affected_cells)
                .map(|(r, n)| n as f64 * 2.598076211353316 * r.powi(2) / 1e6),
            method: source.map(|s| s.receipt.method),
            radius_m,
            minimum_margin_db_tenths: source.map(|s| s.minimum_margin_db_tenths),
            missing_directions: source.map(|s| s.missing_directions),
            population_status: if known_population.is_none() {
                Unavailable
            } else if missing > 0 || unknown > 0 {
                Partial
            } else {
                Complete
            },
            known_population,
            population_known_cells: affected_cells.map(|_| known),
            population_missing_cells: affected_cells.map(|_| missing),
            ..Self::default()
        })
    }

    pub(crate) fn set_facilities(&mut self, total: usize, unknown: usize, affected: usize) {
        use Completeness::*;
        self.facilities_total = Some(total);
        self.facilities_unknown = Some(unknown);
        self.facilities_affected = (total == 0 || unknown < total).then_some(affected);
        self.facility_status = if unknown == 0 {
            Complete
        } else if unknown == total {
            Unavailable
        } else {
            Partial
        };
    }

    pub fn exact_population(&self) -> Option<f64> {
        self.known_population
            .filter(|_| self.population_status == Completeness::Complete)
    }

    pub fn exact_cells(&self) -> Option<u64> {
        self.affected_cells
            .filter(|_| self.coverage_status == Completeness::Complete)
    }
}

/// Summary of a selected node's failure impact on the network, including demand figures.
/// `resilience::FailureImpactSummary` is the topology-only counterpart.
#[derive(Clone, Debug)]
pub struct ServiceImpactSummary {
    pub service: ServiceTotals,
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
    pub population: Option<&'a PopulationWeights>,
    /// Count cells that drop from two serving sites to one.
    ///
    /// This builds a per-cell serving count, which is `O(N_connected * C)` — the
    /// cost §14 of the analysis plan warns against repeating per scenario. Fine for a
    /// single selected-node failure; leave it off for an N-1 sweep, where it
    /// would be paid once per failed node.
    pub include_redundancy: bool,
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
    cancel: &CancellationToken,
) -> Result<ServiceImpactSummary, AnalysisError> {
    cancel.check()?;
    let nodes = inputs.scenario.baseline_connected.len();
    if nodes != inputs.scenario.surviving_connected.len() {
        return Err(AnalysisError::InvalidInput(
            "Baseline and surviving connectivity lengths differ".into(),
        ));
    }
    PopulationWeights::validate_alignment(inputs.population, inputs.coverage_index, nodes)?;
    let ServiceInputs {
        facilities,
        scenario,
        coverage_index,
        population,
        include_redundancy,
    } = inputs;
    let include_redundancy = *include_redundancy;
    let mut warnings = Vec::new();
    let mut service = ServiceTotals::default();
    let mut redundancy_cells_lost = None;

    match coverage_index {
        None => warnings.push(AnalysisWarning::CoverageDataUnavailable),
        // An index that exists but covers nothing means coverage was never
        // calculated in a mode this can read, not that the network covers
        // nothing. Reporting zero here would be a confident wrong answer.
        Some(index) if !index.has_two_way_inputs() && index.evidence.is_none() => {
            warnings.push(AnalysisWarning::CoverageDataUnavailable);
        }
        Some(index) => {
            let connected_nodes = |connected: &[bool]| -> Vec<usize> {
                (0..connected.len()).filter(|&i| connected[i]).collect()
            };
            let baseline_nodes = connected_nodes(scenario.baseline_connected);
            let surviving_nodes = connected_nodes(scenario.surviving_connected);

            let union = |nodes: &[usize]| -> Result<_, AnalysisError> {
                let mut result = super::coverage::DenseBitSet::new(index.cell_count);
                for &node in nodes {
                    cancel.check()?;
                    result.union_with(&index.two_way_masks[node]);
                }
                Ok(result)
            };
            let mut lost = union(&baseline_nodes)?;
            let surviving = union(&surviving_nodes)?;
            let mut unknown = index.missing_for_nodes(&baseline_nodes, cancel)?;
            unknown.difference_with(&lost);
            let mut uncertain_after = index.missing_for_nodes(&surviving_nodes, cancel)?;
            uncertain_after.difference_with(&surviving);
            unknown.union_with(&uncertain_after);
            lost.difference_with(&surviving);
            lost.difference_with(&unknown);
            service = ServiceTotals::measure(
                index,
                lost.count_ones(),
                lost.iter_set_bits(),
                unknown.count_ones() as usize,
                *population,
                cancel,
            )?;

            // Redundancy loss is a different metric from service loss: these
            // cells keep a serving site but stop having a spare.
            if include_redundancy && !index.has_omissions() {
                redundancy_cells_lost = Some(count_redundancy_lost(
                    index,
                    &baseline_nodes,
                    &surviving_nodes,
                    cancel,
                )?);
            }

            if service.known_population.is_none() {
                warnings.push(AnalysisWarning::PopulationDataUnavailable);
            }
        }
    }

    let facility_service = facilities
        .map(|index| index.statuses(scenario.baseline_connected, scenario.surviving_connected));
    let facilities_lost: Vec<_> = facility_service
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
    if let Some(rows) = &facility_service {
        let unknown = rows
            .iter()
            .filter(|r| r.baseline_served.is_none() || r.surviving_served.is_none())
            .count();
        service.set_facilities(rows.len(), unknown, facilities_lost.len());
    }
    let population_lost = service.exact_population();
    let coverage_cells_lost = service.exact_cells();
    cancel.check()?;
    Ok(ServiceImpactSummary {
        service,
        failed_node,
        newly_disconnected_nodes: newly_disconnected,
        population_lost,
        facilities_lost,
        facility_service,
        coverage_cells_lost,
        redundancy_cells_lost,
        warnings,
    })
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
    // Precompute once. A cell already unknown before a failure remains
    // ineligible even if every missing path is removed.
    missing_count: Vec<u16>,
    baseline_unknown: usize,
    /// Which sites those were. Needed when scoring a scenario: a site that had
    /// no backbone path was never serving anyone, so removing it takes nothing
    /// away no matter how much ground it covers.
    connected: Vec<bool>,
}

impl BaselineService {
    /// Counts, per cell, how many `connected` sites cover it (two-way masks, saturating).
    pub fn new(
        index: &CoverageIndex,
        connected: &[bool],
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        cancel.check()?;
        if connected.len() != index.two_way_masks.len() {
            return Err(AnalysisError::InvalidInput(
                "Baseline connectivity length differs from the coverage node count".into(),
            ));
        }
        let mut serving_count = vec![0u16; index.cell_count];
        let mut missing_count = if index.has_omissions() {
            vec![0u16; index.cell_count]
        } else {
            Vec::new()
        };
        for (node, mask) in index.two_way_masks.iter().enumerate() {
            cancel.check()?;
            if !connected[node] {
                continue;
            }
            if !missing_count.is_empty() {
                for (i, cell) in index
                    .missing_for_nodes(&[node], cancel)?
                    .iter_set_bits()
                    .enumerate()
                {
                    if i % 4096 == 0 {
                        cancel.check()?;
                    }
                    missing_count[cell] += 1;
                }
            }
            for (i, cell) in mask.iter_set_bits().enumerate() {
                if i % 4096 == 0 {
                    cancel.check()?;
                }
                if let Some(count) = serving_count.get_mut(cell) {
                    *count = count.saturating_add(1);
                }
            }
        }
        let mut baseline_unknown = 0;
        for (i, &missing) in missing_count.iter().enumerate() {
            if i % 4096 == 0 {
                cancel.check()?;
            }
            baseline_unknown += usize::from(missing != 0 && serving_count[i] == 0);
        }
        Ok(Self {
            baseline_unknown,
            missing_count,
            serving_count,
            connected: connected.to_vec(),
        })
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
    pub fn cells_lost_when_removing(
        &self,
        index: &CoverageIndex,
        removed: &[usize],
        cancel: &CancellationToken,
    ) -> Result<Vec<usize>, AnalysisError> {
        Ok(self.changes(index, removed, cancel)?.0)
    }

    fn changes(
        &self,
        index: &CoverageIndex,
        removed: &[usize],
        cancel: &CancellationToken,
    ) -> Result<(Vec<usize>, usize), AnalysisError> {
        cancel.check()?;
        if self.connected.len() != index.two_way_masks.len()
            || self.serving_count.len() != index.cell_count
        {
            return Err(AnalysisError::InvalidInput(
                "Service baseline and coverage dimensions differ".into(),
            ));
        }
        let mut tally: std::collections::HashMap<usize, (u16, u16)> =
            std::collections::HashMap::new();
        for &node in removed {
            cancel.check()?;
            let Some(mask) = index.two_way_masks.get(node) else {
                return Err(AnalysisError::InvalidInput(
                    "Removed node is outside the baseline".into(),
                ));
            };
            if !self.connected[node] {
                continue;
            }
            for (i, cell) in mask.iter_set_bits().enumerate() {
                if i % 4096 == 0 {
                    cancel.check()?;
                }
                let (count, _) = tally.entry(cell).or_default();
                *count = count.saturating_add(1);
            }
        }

        // Only a cell losing all known servers can acquire a new
        // uncertainty. Count removed missing sites only at affected positions.
        if !self.missing_count.is_empty() && !tally.is_empty() {
            for &node in removed {
                if !self.connected[node] {
                    continue;
                }
                for (i, cell) in index
                    .missing_for_nodes(&[node], cancel)?
                    .iter_set_bits()
                    .enumerate()
                {
                    if i % 4096 == 0 {
                        cancel.check()?;
                    }
                    if let Some((_, missing)) = tally.get_mut(&cell) {
                        *missing = missing.saturating_add(1);
                    }
                }
            }
        }
        let mut unknown = self.baseline_unknown;
        let mut lost = Vec::new();
        for (i, (cell, (removed_here, missing_removed))) in tally.into_iter().enumerate() {
            if i % 4096 == 0 {
                cancel.check()?;
            }
            let served = self.serving_count.get(cell).copied().unwrap_or(0);
            if served > 0 && removed_here >= served {
                if self
                    .missing_count
                    .get(cell)
                    .is_some_and(|&n| n > missing_removed)
                {
                    unknown += 1;
                } else {
                    lost.push(cell);
                }
            }
        }
        cancel.check()?;
        // Sorted so a population sum over these cells is order-independent and
        // the result does not depend on hash iteration order.
        lost.sort_unstable();
        cancel.check()?;
        Ok((lost, unknown))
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
    /// `None` when there is no two-way evidence.
    pub(crate) fn new(
        index: &'a CoverageIndex,
        connected: &[bool],
        cancel: &CancellationToken,
    ) -> Result<Option<Self>, AnalysisError> {
        if !index.service_available() {
            return Ok(None);
        }
        Ok(Some(Self {
            index,
            baseline: BaselineService::new(index, connected, cancel)?,
        }))
    }

    pub(crate) fn loss_when_removing(
        &self,
        removed: &[usize],
        population: Option<&PopulationWeights>,
        cancel: &CancellationToken,
    ) -> Result<ServiceTotals, AnalysisError> {
        incremental_loss_with_available_index(
            &self.baseline,
            self.index,
            removed,
            population,
            cancel,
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
/// Returns `(None, None)` when there is no two-way evidence.
pub fn incremental_service_loss(
    baseline: &BaselineService,
    index: Option<&CoverageIndex>,
    removed: &[usize],
    population: Option<&PopulationWeights>,
    cancel: &CancellationToken,
) -> Result<(Option<u64>, Option<f64>), AnalysisError> {
    cancel.check()?;
    PopulationWeights::validate_alignment(population, index, baseline.connected.len())?;
    let Some(index) = index.filter(|index| index.service_available()) else {
        return Ok((None, None));
    };
    let totals =
        incremental_loss_with_available_index(baseline, index, removed, population, cancel)?;
    Ok((totals.exact_cells(), totals.exact_population()))
}

fn incremental_loss_with_available_index(
    baseline: &BaselineService,
    index: &CoverageIndex,
    removed: &[usize],
    population: Option<&PopulationWeights>,
    cancel: &CancellationToken,
) -> Result<ServiceTotals, AnalysisError> {
    let (lost, unknown) = baseline.changes(index, removed, cancel)?;
    ServiceTotals::measure(
        index,
        lost.len() as u64,
        lost.into_iter(),
        unknown,
        population,
        cancel,
    )
}

/// Cells that had at least two serving sites and now have exactly one.
fn count_redundancy_lost(
    index: &CoverageIndex,
    baseline_nodes: &[usize],
    surviving_nodes: &[usize],
    cancel: &CancellationToken,
) -> Result<u64, AnalysisError> {
    let serving_counts = |nodes: &[usize]| -> Result<Vec<u8>, AnalysisError> {
        let mut per_cell = vec![0u8; index.cell_count];
        for &node in nodes {
            let Some(mask) = index.two_way_masks.get(node) else {
                continue;
            };
            for (i, cell) in mask.iter_set_bits().enumerate() {
                if i % 4096 == 0 {
                    cancel.check()?;
                }
                per_cell[cell] = per_cell[cell].saturating_add(1);
            }
        }
        Ok(per_cell)
    };

    let before = serving_counts(baseline_nodes)?;
    let after = serving_counts(surviving_nodes)?;
    let mut count = 0;
    for (i, (&b, &a)) in before.iter().zip(&after).enumerate() {
        if i % 4096 == 0 {
            cancel.check()?;
        }
        if b >= 2 && a == 1 {
            count += 1;
        }
    }
    Ok(count)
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
                population: None,
                include_redundancy: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();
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
                population: None,
                include_redundancy: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();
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
                population: None,
                include_redundancy: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();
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
                population: None,
                include_redundancy: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();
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

            let baseline =
                BaselineService::new(&index, &connected, &CancellationToken::new()).unwrap();
            let mut incremental = baseline
                .cells_lost_when_removing(&index, &removed, &CancellationToken::new())
                .unwrap();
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
        let baseline = BaselineService::new(&index, &connected, &CancellationToken::new()).unwrap();
        assert!(
            baseline
                .cells_lost_when_removing(&index, &[1, 2, 3], &CancellationToken::new())
                .unwrap()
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
        let baseline =
            BaselineService::new(&index, &[true, true], &CancellationToken::new()).unwrap();
        assert!(
            baseline
                .cells_lost_when_removing(&index, &[0], &CancellationToken::new())
                .unwrap()
                .is_empty()
        );
        // Removing both takes it out.
        assert_eq!(
            baseline
                .cells_lost_when_removing(&index, &[0, 1], &CancellationToken::new())
                .unwrap(),
            vec![3]
        );
    }

    #[test]
    fn no_coverage_index_yields_no_figures_rather_than_zero() {
        let index = CoverageIndex::new_empty(ScenarioRevision(1), 2, 8);
        let baseline =
            BaselineService::new(&index, &[true, true], &CancellationToken::new()).unwrap();
        let (cells, population) = incremental_service_loss(
            &baseline,
            Some(&index),
            &[0],
            None,
            &CancellationToken::new(),
        )
        .unwrap();
        // An index that covers nothing means coverage was never calculated in a
        // mode this can read, not that nothing is covered.
        assert_eq!(cells, None);
        assert_eq!(population, None);
    }
}
