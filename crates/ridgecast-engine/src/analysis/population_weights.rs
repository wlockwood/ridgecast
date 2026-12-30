//! Population sampled once on a worker in exactly the order of the coverage masks.

use super::coverage::{CoverageIndex, retained_hex_resolution_m};
use super::jobs::{AnalysisError, CancellationToken};
use crate::engine::population::{PopulationManager, PopulationTile};
use crate::jobs::HexCell;
use std::sync::Arc;

type GridWithCenters = (ServiceGrid, Vec<(f64, f64)>);

/// Worker-owned snapshot shared by the desktop and headless service analyses.
pub struct ServiceGrid {
    pub index: CoverageIndex,
    pub population: Option<PopulationWeights>,
}

impl ServiceGrid {
    /// No two-way input leaves graph-only analysis available.
    pub fn build(
        cells: &[HexCell],
        snapshot: &super::snapshot::NetworkSnapshot,
        policy: &super::snapshot::LinkPolicy,
        manager: Option<&PopulationManager>,
        cancel: &CancellationToken,
    ) -> Result<Option<Self>, AnalysisError> {
        let (grid, _) = Self::with_centers(cells, snapshot, policy, manager, cancel)?;
        Ok(grid.index.has_two_way_inputs().then_some(grid))
    }

    pub(super) fn with_centers(
        cells: &[HexCell],
        snapshot: &super::snapshot::NetworkSnapshot,
        policy: &super::snapshot::LinkPolicy,
        manager: Option<&PopulationManager>,
        cancel: &CancellationToken,
    ) -> Result<GridWithCenters, AnalysisError> {
        cancel.check()?;
        let tiles = manager
            .map(PopulationManager::loaded_tiles)
            .unwrap_or_default();
        let (index, centers) =
            super::coverage::build_coverage_index(cells, snapshot, policy, cancel)?;
        cancel.check()?;
        let population = if tiles.is_empty() || cells.is_empty() {
            None
        } else {
            Some(PopulationWeights::from_retained(
                &tiles, cells, &centers, cancel,
            )?)
        };
        Ok((Self { index, population }, centers))
    }
}

/// Population in people per indexed cell. A missing sample occupies its own slot.
#[derive(Debug)]
pub struct PopulationWeights {
    values: Vec<Option<f64>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PopulationSummary {
    pub known_sum: f64,
    pub known_count: usize,
    pub total_count: usize,
}

impl PopulationSummary {
    /// Legacy totals can only express complete measurements.
    pub fn complete_sum(&self) -> Option<f64> {
        (self.known_count == self.total_count && self.known_sum.is_finite())
            .then_some(self.known_sum)
    }
}

const SAMPLE_BATCH: usize = 4096;

impl PopulationWeights {
    /// Content identity in study order, preserving missing samples separately from zero.
    pub(super) fn digest(&self, cancel: &CancellationToken) -> Result<[u8; 32], AnalysisError> {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for (i, sample) in self.values.iter().enumerate() {
            if i.is_multiple_of(SAMPLE_BATCH) {
                cancel.check()?;
            }
            hash.update([sample.is_some() as u8]);
            hash.update(sample.unwrap_or_default().to_le_bytes());
        }
        Ok(hash.finalize().into())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn fixture(values: Vec<Option<f64>>) -> Self {
        Self { values }
    }

    /// Use the effective retained grid, which can be coarser than the requested grid.
    /// Only indexed cells have a slot in the returned array.
    pub fn from_retained(
        tiles: &[Arc<PopulationTile>],
        cells: &[HexCell],
        centers: &[(f64, f64)],
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        cancel.check()?;
        let bad_grid = || {
            AnalysisError::InvalidInput(
                "Population requires a consistent retained hex grid. Recalculate coverage.".into(),
            )
        };
        let radius = retained_hex_resolution_m(cells).ok_or_else(bad_grid)?;
        // The producer uses the same six offsets for every pointy-topped
        // polygon. Compare in degrees to allow for roundoff when translating.
        let offsets = crate::engine::site_finder::hex_cell_polygon(0, 0, radius);
        let mut indexed = centers.iter();
        for chunk in cells.chunks(SAMPLE_BATCH) {
            cancel.check()?;
            for cell in chunk {
                if cell.polygon.len() != offsets.len() {
                    return Err(bad_grid());
                }
                let (lat, lon) = cell.center();
                if indexed.next().copied() != Some((lat, lon)) {
                    return Err(bad_grid());
                }
                let valid = cell.polygon.iter().zip(offsets).all(|(&(y, x), (dy, dx))| {
                    (y - lat - dy).abs() < 1e-11 && (x - lon - dx).abs() < 1e-11
                });
                if !valid {
                    return Err(bad_grid());
                }
            }
        }
        if indexed.next().is_some() {
            return Err(bad_grid());
        }
        Self::from_cells(tiles, centers, radius, cancel)
    }

    /// Sample a frozen tile list at a known hex circumradius in meters.
    pub fn from_cells(
        tiles: &[Arc<PopulationTile>],
        centers: &[(f64, f64)],
        radius_m: f64,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        cancel.check()?;
        let area_m2 = 2.598076211353316 * radius_m.powi(2);
        if radius_m <= 0.0 || !area_m2.is_finite() || area_m2 <= 0.0 {
            return Err(AnalysisError::InvalidInput(
                "Invalid coverage cell radius".into(),
            ));
        }
        for chunk in centers.chunks(SAMPLE_BATCH) {
            cancel.check()?;
            if chunk.iter().any(|&(lat, lon)| {
                !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon)
            }) {
                return Err(AnalysisError::InvalidInput(
                    "Invalid coverage cell center".into(),
                ));
            }
        }
        let mut values = Vec::new();
        values.try_reserve_exact(centers.len()).map_err(|_| {
            AnalysisError::ComputationFailed("Insufficient memory for population weights".into())
        })?;
        for chunk in centers.chunks(SAMPLE_BATCH) {
            cancel.check()?;
            let samples = PopulationManager::coverage_hex_populations(tiles, chunk, radius_m);
            values.extend(
                samples
                    .into_iter()
                    .map(|value| value.filter(|v| v.is_finite())),
            );
        }
        cancel.check()?;
        Ok(Self { values })
    }

    pub fn summarize(&self, cells: &[usize]) -> PopulationSummary {
        self.summarize_iter(cells.iter().copied())
    }

    /// Workers must discard a partial sum when superseded.
    pub(crate) fn summarize_cancellable(
        &self,
        cells: impl Iterator<Item = usize>,
        cancel: &CancellationToken,
    ) -> Result<PopulationSummary, AnalysisError> {
        cancel.check()?;
        let summary = self.summarize_iter(cells.enumerate().map_while(|(count, cell)| {
            (count % SAMPLE_BATCH != 0 || !cancel.is_canceled()).then_some(cell)
        }));
        cancel.check()?;
        Ok(summary)
    }

    fn summarize_iter(&self, cells: impl Iterator<Item = usize>) -> PopulationSummary {
        let mut summary = PopulationSummary::default();
        for cell in cells {
            #[cfg(test)]
            tests::record_sample();
            summary.total_count += 1;
            if let Some(Some(value)) = self.values.get(cell) {
                summary.known_sum += value;
                summary.known_count += 1;
            }
        }
        summary
    }

    pub(crate) fn validate_alignment(
        weights: Option<&Self>,
        index: Option<&CoverageIndex>,
        node_count: usize,
    ) -> Result<(), AnalysisError> {
        if let Some(index) = index {
            if index.evidence.as_ref().is_some_and(|m| {
                m.receipt.cells != index.cell_count
                    || m.tx.len() != node_count
                    || m.rx.len() != node_count
            }) {
                return Err(AnalysisError::InvalidInput(
                    "Service evidence dimensions differ from coverage".into(),
                ));
            }
            if index.two_way_masks.len() != node_count {
                return Err(AnalysisError::InvalidInput(
                    "Coverage node count differs from the network".into(),
                ));
            }
            // Masks are publicly mutable. Reject a mismatched bitset or a set
            // padding bit before unioning masks or indexing per-cell arrays.
            let remainder = index.cell_count % 64;
            if index.two_way_masks.iter().any(|mask| {
                mask.cell_count() != index.cell_count
                    || mask.words.len() != index.cell_count.div_ceil(64)
                    || (remainder > 0
                        && mask.words.last().is_some_and(|last| last >> remainder != 0))
            }) {
                return Err(AnalysisError::InvalidInput(
                    "Service masks must match the indexed coverage cells".into(),
                ));
            }
        }
        if let Some(weights) = weights
            && index.is_none_or(|index| index.cell_count != weights.values.len())
        {
            return Err(AnalysisError::InvalidInput(
                "Population weights must match the indexed coverage cells".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{AnalysisError, PopulationWeights};
    use crate::analysis::{
        candidates::{CandidateInputs, CandidateOptions, rank_candidates_with_options},
        coverage::CoverageIndex,
        fixtures::{any_link, chain},
        jobs::CancellationToken,
        service::{
            BaselineService, ServiceInputs, ServiceScenario, calculate_failure_impact,
            incremental_service_loss,
        },
        sweep::{FailureOptions, ServiceDirection, SweepScope, n_minus_one_sweep},
    };
    use crate::engine::population::PopulationManager;
    use std::sync::Arc;

    thread_local! {
        static CANCEL_SUM: std::cell::RefCell<Option<CancellationToken>> = const { std::cell::RefCell::new(None) };
        static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(super) fn record_sample() {
        VISITS.with(|visits| visits.set(visits.get() + 1));
        if let Some(cancel) = CANCEL_SUM.take() {
            cancel.cancel();
        }
    }

    fn service_index(count: usize) -> CoverageIndex {
        let mut index = CoverageIndex::new_empty(chain(2).revision, 2, count);
        for i in 0..count {
            Arc::make_mut(&mut index.two_way_masks[1]).set_bit(i);
        }
        index.downlink_masks = Some(index.two_way_masks.clone());
        index.uplink_masks = Some(index.two_way_masks.clone());
        index
    }

    #[test]
    fn service_alignment_rejects_short_and_long_node_states() {
        let index = service_index(1);
        let weights = PopulationWeights {
            values: vec![Some(12.0)],
        };
        let valid = [true, true];
        let cancel = CancellationToken::new();
        for length in [1, 3] {
            let wrong = vec![true; length];
            for (before, after) in [
                (&valid[..], wrong.as_slice()),
                (wrong.as_slice(), &valid[..]),
                (wrong.as_slice(), wrong.as_slice()),
            ] {
                let direct = calculate_failure_impact(
                    0,
                    vec![],
                    &ServiceInputs {
                        scenario: ServiceScenario {
                            baseline_connected: before,
                            surviving_connected: after,
                        },
                        coverage_index: Some(&index),
                        population: Some(&weights),
                        facilities: None,
                        include_redundancy: false,
                    },
                    &cancel,
                );
                assert!(matches!(direct, Err(AnalysisError::InvalidInput(_))));
            }
            assert!(matches!(
                BaselineService::new(&index, &wrong, &cancel),
                Err(AnalysisError::InvalidInput(_))
            ));
            let other = CoverageIndex::new_empty(chain(2).revision, length, 1);
            let baseline = BaselineService::new(&other, &wrong, &cancel).unwrap();
            let incremental =
                incremental_service_loss(&baseline, Some(&index), &[1], Some(&weights), &cancel);
            assert!(matches!(incremental, Err(AnalysisError::InvalidInput(_))));
            let sweep = n_minus_one_sweep(
                &chain(length),
                &any_link(),
                &FailureOptions::default(),
                &SweepScope::AllNodes,
                Some(&index),
                Some(&weights),
                &cancel,
                &|_| {},
            );
            assert!(matches!(sweep, Err(AnalysisError::InvalidInput(_))));
        }
    }

    #[test]
    fn service_alignment_cancels_inside_direct_and_incremental_sums() {
        let count = 16_384;
        let index = service_index(count);
        let weights = PopulationWeights {
            values: vec![Some(12.0); count],
        };
        let baseline =
            BaselineService::new(&index, &[true, true], &CancellationToken::new()).unwrap();
        for direct in [true, false] {
            let cancel = CancellationToken::new();
            CANCEL_SUM.set(Some(cancel.clone()));
            VISITS.set(0);
            let result = if direct {
                calculate_failure_impact(
                    1,
                    vec![],
                    &ServiceInputs {
                        scenario: ServiceScenario {
                            baseline_connected: &[true, true],
                            surviving_connected: &[true, false],
                        },
                        coverage_index: Some(&index),
                        population: Some(&weights),
                        facilities: None,
                        include_redundancy: false,
                    },
                    &cancel,
                )
                .map(|impact| impact.population_lost)
            } else {
                incremental_service_loss(&baseline, Some(&index), &[1], Some(&weights), &cancel)
                    .map(|(_, lost)| lost)
            };
            assert!(matches!(result, Err(AnalysisError::Canceled)));
            assert!((1..count).contains(&VISITS.get()));
        }
    }

    #[test]
    fn service_alignment_canceled_sweep_sum_never_publishes_a_completed_row() {
        // Run the one selected failure on this thread so the sample counter
        // observes exactly the worker that is summing the lost population.
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| {
                let count = 16_384;
                let index = service_index(count);
                let weights = PopulationWeights {
                    values: vec![Some(12.0); count],
                };
                let cancel = CancellationToken::new();
                CANCEL_SUM.set(Some(cancel.clone()));
                VISITS.set(0);
                let result = n_minus_one_sweep(
                    &chain(2),
                    &any_link(),
                    &FailureOptions::default(),
                    &SweepScope::Selected(vec![1]),
                    Some(&index),
                    Some(&weights),
                    &cancel,
                    &|_| panic!("canceled row completed"),
                );
                assert!(matches!(result, Err(AnalysisError::Canceled)));
                assert!((1..count).contains(&VISITS.get()));
            });
    }

    fn hex(radius: f64) -> crate::jobs::HexCell {
        crate::jobs::HexCell {
            polygon: crate::engine::site_finder::hex_cell_polygon(1, 1, radius).to_vec(),
            color_rgba: (0, 0, 0, 0),
            snr_db: 0.0,
            unavailable_offline: false,
            best_unit: None,
        }
    }

    #[test]
    fn retained_weights_require_one_valid_hex_radius_and_aligned_centers() {
        let dir = tempfile::tempdir().unwrap();
        let manager = PopulationManager::new(Some(dir.path().into()));
        raster(&manager, "tst", &[1000.0]);
        let cancel = CancellationToken::new();
        let retained = |cells: &[crate::jobs::HexCell]| {
            let centers: Vec<_> = cells.iter().map(crate::jobs::HexCell::center).collect();
            PopulationWeights::from_retained(&manager.loaded_tiles(), cells, &centers, &cancel)
        };
        let single = |radius| retained(&[hex(radius)]).unwrap().summarize(&[0]).known_sum;
        let fine = single(15.0);
        let coarse = single(200.0);
        assert!(fine > 0.0 && (coarse / fine - 40000.0 / 225.0).abs() < 1e-6);
        let cell = hex(100.0);
        let mut skipped = cell.clone();
        skipped.unavailable_offline = true;
        let cells = [skipped, cell.clone()];
        let indexed = |centers: &[(f64, f64)]| {
            PopulationWeights::from_retained(&manager.loaded_tiles(), &cells, centers, &cancel)
        };
        assert_eq!(
            indexed(&[cell.center(), cell.center()])
                .unwrap()
                .summarize(&[0, 1])
                .complete_sum(),
            Some(2.0 * single(100.0))
        );
        assert!(indexed(&[cell.center()]).is_err());
        assert!(indexed(&[(0.0, 0.0)]).is_err());
        assert!(indexed(&[]).is_err());
        assert!(retained(&[]).is_err());
        assert!(retained(&[hex(50.0), hex(100.0)]).is_err());
        assert!(retained(&[hex(0.0)]).is_err());
        let mut invalid = hex(50.0);
        invalid.polygon[1].1 = f64::NAN;
        assert!(retained(&[hex(50.0), invalid]).is_err());
        let mut missing = hex(50.0);
        missing.polygon.clear();
        assert!(retained(&[missing]).is_err());
        for radius in [0.0, -1.0, f64::INFINITY, f64::NAN, f64::MAX] {
            assert!(PopulationWeights::from_cells(&[], &[(0.0, 0.0)], radius, &cancel).is_err());
        }
        assert!(PopulationWeights::from_cells(&[], &[(f64::NAN, 0.0)], 50.0, &cancel).is_err());
        cancel.cancel();
        assert!(matches!(
            PopulationWeights::from_cells(&[], &[], 50.0, &cancel),
            Err(AnalysisError::Canceled)
        ));
    }

    #[test]
    fn missing_first_cell_and_overlapping_zero_survive_chunked_sampling() {
        let dir = tempfile::tempdir().unwrap();
        let manager = PopulationManager::new(Some(dir.path().into()));
        let cancel = CancellationToken::new();
        let mut centers = vec![(0.005, 0.005); 4097];
        centers[0] = (2.0, 2.0);
        centers[4096] = (0.005, 0.015);
        let sample = || {
            PopulationWeights::from_cells(&manager.loaded_tiles(), &centers, 100.0, &cancel)
                .unwrap()
        };
        let empty = sample().summarize(&[0, 1]);
        assert_eq!(
            (empty.known_count, empty.total_count, empty.complete_sum()),
            (0, 2, None)
        );
        raster(&manager, "aaa", &[0.0, -9999.0]);
        let partial = sample();
        assert_eq!(partial.summarize(&[4096]).complete_sum(), None);
        raster(&manager, "bbb", &[1000.0, 1000.0]);
        let overlap = sample();
        assert_eq!(overlap.summarize(&[1]).complete_sum(), Some(0.0));
        assert_eq!(partial.summarize(&[4096]).complete_sum(), None);
        let known = overlap.summarize(&[4096]).complete_sum().unwrap();
        assert!(known > 0.0);
        let summary = overlap.summarize(&[0, 1, 4096]);
        assert_eq!(
            (summary.known_count, summary.total_count, summary.known_sum),
            (2, 3, known)
        );
        assert_eq!(summary.complete_sum(), None);
        assert_eq!(overlap.summarize(&[4097]).complete_sum(), None);
    }

    fn raster(manager: &PopulationManager, country: &str, samples: &[f32]) {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        use tiff::tags::Tag;
        let path = manager
            .cache_dir()
            .join(format!("{country}_ppp_2020_UNadj_constrained.tif"));
        let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        let mut image = encoder
            .new_image::<Gray32Float>(samples.len() as u32, 1)
            .unwrap();
        image
            .encoder()
            .write_tag(Tag::ModelPixelScaleTag, &[0.01f64, 0.01, 0.0][..])
            .unwrap();
        image
            .encoder()
            .write_tag(
                Tag::ModelTiepointTag,
                &[0.0f64, 0.0, 0.0, 0.0, 0.01, 0.0][..],
            )
            .unwrap();
        image.write_data(samples).unwrap();
        drop(encoder);
        assert!(manager.load_cached_country(country));
    }

    /// Only site 1 covers the grid. Removing it loses the entire population,
    /// and adding it as the only candidate gains exactly that population.
    fn totals(
        index: &CoverageIndex,
        weights: &PopulationWeights,
    ) -> [Result<Option<f64>, AnalysisError>; 4] {
        let snapshot = chain(2);
        let cancel = CancellationToken::new();
        let baseline = BaselineService::new(index, &[true, true], &cancel).unwrap();
        let direct = calculate_failure_impact(
            1,
            vec![],
            &ServiceInputs {
                scenario: ServiceScenario {
                    baseline_connected: &[true, true],
                    surviving_connected: &[true, false],
                },
                coverage_index: Some(index),
                population: Some(weights),
                facilities: None,
                include_redundancy: true,
            },
            &cancel,
        );
        let incremental =
            incremental_service_loss(&baseline, Some(index), &[1], Some(weights), &cancel);
        let candidates = rank_candidates_with_options(
            &snapshot,
            &[1],
            CandidateInputs {
                coverage: Some(index),
                population: Some(weights),
                facilities: None,
            },
            &CandidateOptions {
                policy: any_link(),
                direction: ServiceDirection::TwoWay,
                route_pair: None,
                weights: Default::default(),
            },
            &cancel,
        );
        let sweep = n_minus_one_sweep(
            &snapshot,
            &any_link(),
            &FailureOptions::default(),
            &SweepScope::Selected(vec![1]),
            Some(index),
            Some(weights),
            &cancel,
            &|_| {},
        );
        [
            direct.map(|impact| {
                assert_eq!(impact.coverage_cells_lost, Some(index.cell_count as u64));
                impact.population_lost
            }),
            incremental.map(|(cells, population)| {
                assert_eq!(cells, Some(index.cell_count as u64));
                population
            }),
            candidates.map(|rows| {
                rows[0]
                    .population_gain_available
                    .then_some(rows[0].raw_metrics.added_population)
            }),
            sweep.map(|result| result.rows[0].population_lost),
        ]
    }

    #[test]
    fn consumers_reject_mismatched_weights_and_withhold_partial_totals() {
        let index = service_index(2);
        for values in [vec![Some(12.0)], vec![None; 3]] {
            for result in totals(&index, &PopulationWeights { values }) {
                assert!(matches!(result, Err(AnalysisError::InvalidInput(_))));
            }
        }
        for (values, expected) in [
            (vec![None, Some(12.0)], None),
            (vec![None; 2], None),
            (vec![Some(0.0); 2], Some(0.0)),
            (vec![Some(0.0), Some(12.0)], Some(12.0)),
        ] {
            for result in totals(&index, &PopulationWeights { values }) {
                assert_eq!(result.unwrap(), expected);
            }
        }
    }

    #[test]
    fn malformed_coverage_masks_cannot_index_population() {
        let mut index = CoverageIndex::new_empty(chain(2).revision, 2, 2);
        let weights = PopulationWeights {
            values: vec![Some(10.0); 2],
        };
        index.downlink_masks = Some(index.two_way_masks.clone());
        index.uplink_masks = Some(index.two_way_masks.clone());
        for (count, bits) in [(3, 1u64), (2, 4u64)] {
            let mut mask = crate::analysis::coverage::DenseBitSet::new(count);
            mask.words[0] = bits;
            index.two_way_masks[1] = Arc::new(mask);
            for result in totals(&index, &weights) {
                assert!(matches!(result, Err(AnalysisError::InvalidInput(_))));
            }
        }
    }

    #[test]
    fn service_population_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let manager = PopulationManager::new(Some(dir.path().into()));
        raster(&manager, "tst", &[1000.0; 16]);
        let snapshot = chain(2);
        let cancel = CancellationToken::new();
        let totals = |count, radius| {
            let mut cell = hex(radius);
            cell.best_unit = Some(crate::jobs::BestUnitCoverage {
                nodes: Arc::from([crate::jobs::CoverageNodeSummary {
                    id: 1,
                    name: "Test".into(),
                }]),
                winner_index: 0,
                margins: vec![],
                directional_margins: vec![crate::jobs::CoverageNodeDirectionalMargins {
                    node_index: 0,
                    tx_margin_db: Some(15.0),
                    rx_margin_db: Some(15.0),
                }],
            });
            let cells: Vec<_> = (0..count)
                .map(|q| {
                    let mut cell = cell.clone();
                    cell.polygon =
                        crate::engine::site_finder::hex_cell_polygon(q, 1, radius).to_vec();
                    cell
                })
                .collect();
            let grid =
                super::ServiceGrid::build(&cells, &snapshot, &any_link(), Some(&manager), &cancel)
                    .unwrap()
                    .unwrap();
            totals(&grid.index, grid.population.as_ref().unwrap())
                .map(|result| result.unwrap().unwrap())
        };
        let at_25 = totals(16, 25.0);
        let at_50 = totals(4, 50.0);
        let at_100 = totals(1, 100.0);
        // 1,000 people per 0.01-degree pixel, corrected for the grid's 45-degree
        // reference longitude scale, gives 29.649713 people in one 100 m hex.
        assert!((at_100[0] - 29.649713).abs() < 1e-6);
        for i in 0..4 {
            let (sum_25m, sum_50m, sum_100m) = (at_25[i], at_50[i], at_100[i]);
            assert!((sum_25m - sum_100m).abs() < 1e-6 && (sum_50m - sum_100m).abs() < 1e-6);
            assert!(sum_100m > 0.0 && (sum_100m - at_100[0]).abs() < 1e-6);
        }
    }
}
