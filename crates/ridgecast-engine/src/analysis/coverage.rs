use super::jobs::{AnalysisError, CancellationToken};
use crate::analysis::snapshot::ScenarioRevision;
use std::sync::Arc;

/// Actual retained grid radius in meters, rather than the requested radius which can be
/// coarsened by the whole-run cell limit. Call from a worker with retained cells.
///
/// Measured from the first cell's north-south extent, so it assumes the hexagon has vertices at
/// its north and south points (extent = 2R) and that every cell has the same size. `None` when
/// there are no cells or the first polygon is degenerate.
pub fn retained_hex_resolution_m(cells: &[crate::jobs::HexCell]) -> Option<f64> {
    let polygon = &cells.first()?.polygon;
    if polygon.len() < 3 {
        return None;
    }
    let south = polygon
        .iter()
        .map(|point| point.0)
        .fold(f64::INFINITY, f64::min);
    let north = polygon
        .iter()
        .map(|point| point.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let radius = (north - south) * crate::engine::site_finder::GRID_LAT_M_PER_DEG / 2.0;
    (radius.is_finite() && radius > 0.0).then_some(radius)
}

/// A high-performance bitset for coverage cells.
/// Bits correspond to cell indices in a flattened grid or list.
///
/// Binary operations expect both sets to span the same grid (same `cell_count`).
#[cfg_attr(not(test), derive(Clone))]
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DenseBitSet {
    pub words: Vec<u64>,
    /// Number of meaningful bits. The final word is padded, and those padding
    /// bits must stay clear or `count_ones` would over-report coverage.
    cell_count: usize,
}

impl DenseBitSet {
    pub fn new(cell_count: usize) -> Self {
        #[cfg(test)]
        tests::MASK_CONSTRUCTIONS.with(|count| count.set(count.get() + 1));
        Self {
            words: vec![0; cell_count.div_ceil(64)],
            cell_count,
        }
    }

    pub fn cell_count(&self) -> usize {
        self.cell_count
    }

    /// Sets a bit. Indices at or past `cell_count` are ignored rather than
    /// silently landing in the padding of the last word.
    pub fn set_bit(&mut self, bit_index: usize) {
        if bit_index >= self.cell_count {
            return;
        }
        self.words[bit_index / 64] |= 1u64 << (bit_index % 64);
    }

    pub fn get_bit(&self, bit_index: usize) -> bool {
        if bit_index >= self.cell_count {
            return false;
        }
        (self.words[bit_index / 64] & (1u64 << (bit_index % 64))) != 0
    }

    pub fn count_ones(&self) -> u64 {
        self.words.iter().map(|w| u64::from(w.count_ones())).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|&w| {
            #[cfg(test)]
            availability_tests::record_work(|work| work.word_probes += 1);
            w == 0
        })
    }

    /// Indices of the set bits in ascending order, visiting only non-zero words.
    ///
    /// The alternative — probing `get_bit` for every cell — costs a divide per
    /// cell across the whole raster even when almost nothing is covered.
    ///
    /// Each non-zero word takes one step per set bit, including padding bits
    /// if a caller has set them by editing the public `words` directly.
    pub fn iter_set_bits(&self) -> impl Iterator<Item = usize> + '_ {
        self.words
            .iter()
            .enumerate()
            .filter(|&(_, &word)| word != 0)
            .flat_map(|(word_index, &word)| {
                let base = word_index * 64;
                let mut remaining = word;
                std::iter::from_fn(move || {
                    if remaining == 0 {
                        return None;
                    }
                    let bit = remaining.trailing_zeros() as usize;
                    remaining &= remaining - 1;
                    Some(base + bit)
                })
            })
    }

    /// Panics in debug builds when two masks describe different grids; in
    /// release the shorter length wins, which silently drops or keeps cells.
    fn assert_same_grid(&self, other: &DenseBitSet) {
        debug_assert_eq!(
            self.cell_count, other.cell_count,
            "bitset operations require masks over the same coverage grid"
        );
    }

    pub fn union_with(&mut self, other: &DenseBitSet) {
        self.assert_same_grid(other);
        for (a, b) in self.words.iter_mut().zip(other.words.iter()) {
            *a |= *b;
        }
    }

    pub fn intersect_with(&mut self, other: &DenseBitSet) {
        self.assert_same_grid(other);
        // Words past `other` intersect with implicit zeros, so they clear.
        for (index, word) in self.words.iter_mut().enumerate() {
            *word &= other.words.get(index).copied().unwrap_or(0);
        }
    }

    pub fn difference_with(&mut self, other: &DenseBitSet) {
        self.assert_same_grid(other);
        for (a, b) in self.words.iter_mut().zip(other.words.iter()) {
            *a &= !*b;
        }
    }
}

/// Shared with the validated service domain. A positive mask takes
/// precedence over an unknown site. Missing directions remain independent.
pub(super) struct ServiceMasks {
    pub receipt: crate::jobs::ServiceReceipt,
    pub extent: crate::headless::Bounds,
    pub minimum_margin_db_tenths: i16,
    pub missing_directions: usize,
    pub tx: Arc<[DenseBitSet]>,
    pub rx: Arc<[DenseBitSet]>,
}

/// A compact representation of coverage across the network.
///
/// Every mask is indexed by dense `NodeIx` and spans the same `cell_count` cells.
pub struct CoverageIndex {
    pub(super) evidence: Option<ServiceMasks>,
    /// Snapshot revision the masks were built from; stale against a newer snapshot.
    pub revision: ScenarioRevision,
    /// Not populated by [`build_coverage_index`] (always 0); reserved for callers that key
    /// caches on the coverage inputs.
    pub profile_hash: u64,
    pub cell_count: usize,
    /// One bitset per node for two-way service coverage.
    pub two_way_masks: Vec<Arc<DenseBitSet>>,
    /// Optional separate masks for diagnostic modes.
    pub downlink_masks: Option<Vec<Arc<DenseBitSet>>>,
    pub uplink_masks: Option<Vec<Arc<DenseBitSet>>>,
    /// Optional quantized margin or throughput bands per cell.
    pub margin_bands: Option<Vec<Arc<[u8]>>>,
}

impl CoverageIndex {
    /// An index with `node_count` independent all-clear masks over `cell_count` cells.
    pub fn new_empty(revision: ScenarioRevision, node_count: usize, cell_count: usize) -> Self {
        Self {
            revision,
            profile_hash: 0,
            cell_count,
            // One allocation per node, not `node_count` clones of one `Arc`:
            // sharing them makes every mask alias, and leaves `Arc::get_mut`
            // returning `None` so nothing can ever be written.
            two_way_masks: (0..node_count)
                .map(|_| Arc::new(DenseBitSet::new(cell_count)))
                .collect(),
            downlink_masks: None,
            uplink_masks: None,
            margin_bands: None,
            evidence: None,
        }
    }

    /// True when no positive mask bit is set. This says nothing about evidence availability.
    pub fn is_empty(&self) -> bool {
        #[cfg(test)]
        availability_tests::record_work(|work| work.index_checks += 1);
        self.two_way_masks.iter().all(|mask| {
            #[cfg(test)]
            availability_tests::record_work(|work| work.mask_probes += 1);
            mask.is_empty()
        })
    }

    /// Distinguishes a known empty two-way footprint from a one-way artifact
    /// whose return paths were never evaluated.
    pub fn has_two_way_inputs(&self) -> bool {
        self.downlink_masks.is_some() && self.uplink_masks.is_some()
    }

    /// Legacy callers sometimes supply just positive masks. A complete
    /// directional solve also proves a zero footprint when every path fails.
    pub fn service_available(&self) -> bool {
        self.evidence.is_some() || self.has_two_way_inputs() || !self.is_empty()
    }

    pub(super) fn has_omissions(&self) -> bool {
        self.evidence
            .as_ref()
            .is_some_and(|s| s.missing_directions != 0)
    }

    pub(super) fn missing_for_nodes(
        &self,
        nodes: &[usize],
        cancel: &CancellationToken,
    ) -> Result<DenseBitSet, AnalysisError> {
        let mut missing = DenseBitSet::new(self.cell_count);
        if let Some(source) = self.evidence.as_ref().filter(|_| self.has_omissions()) {
            for &node in nodes {
                cancel.check()?;
                missing.union_with(&source.tx[node]);
                missing.union_with(&source.rx[node]);
            }
        }
        Ok(missing)
    }

    /// Union of the two-way masks for the given dense node indices; out-of-range indices are
    /// skipped.
    pub fn union_for_nodes(&self, node_indices: &[usize]) -> DenseBitSet {
        let mut result = DenseBitSet::new(self.cell_count);
        for &idx in node_indices {
            if let Some(mask) = self.two_way_masks.get(idx) {
                result.union_with(mask);
            }
        }
        result
    }
}

pub type IndexedCoverage = (CoverageIndex, Vec<(f64, f64)>);

/// Builds the per-node coverage bitsets and the center of every coverage cell.
///
/// Takes the cells as a slice rather than reading app state, so it can run on
/// the analysis worker: on a large coverage this is a pass over millions of
/// cells and has no business on the UI thread.
///
/// Reads the explicit per-site directional margins retained by two-way runs.
/// A one-way or legacy artifact has no authoritative return-path evidence and
/// produces no two-way masks, even if its displayed forward margin is positive.
///
/// Lives beside [`CoverageIndex`] rather than in the panel that first needed it:
/// a headless caller builds exactly the same index from the same cells, and a
/// second implementation would be a second set of answers.
///
/// Callers check [`CoverageIndex::has_two_way_inputs`] before reporting service.
/// Two-way runs retain these margins for every merge mode.
///
/// Positions and centers always index the full input, including unavailable cells.
/// A node counts as serving a cell only
/// when both its transmit and receive margins are finite and at least the policy's minimum
/// margin; the policy's other thresholds are not applied here.
pub fn build_coverage_index(
    cells: &[crate::jobs::HexCell],
    snapshot: &super::snapshot::NetworkSnapshot,
    policy: &super::snapshot::LinkPolicy,
    cancel: &CancellationToken,
) -> Result<IndexedCoverage, AnalysisError> {
    cancel.check()?;
    super::evidence::check_storage(cells.len(), snapshot.nodes.len())?;
    let mut cell_centers = Vec::with_capacity(cells.len());
    let mut has_directional_inputs = false;
    for (i, cell) in cells.iter().enumerate() {
        if i % 4096 == 0 {
            cancel.check()?;
        }
        cell_centers.push(cell.center());
        if !cell.unavailable_offline {
            has_directional_inputs |= cell
                .best_unit
                .as_ref()
                .is_some_and(|details| !details.directional_margins.is_empty());
        }
    }
    let policy_margin = policy.minimum_margin_db_tenths as f32 / 10.0;

    // Project ID to dense index, built once. Resolving it per cell meant a
    // linear scan with a string compare inside the innermost loop, which on a
    // million-cell coverage is hundreds of millions of comparisons.
    let index_of: std::collections::HashMap<crate::graph::models::NodeId, usize> = snapshot
        .nodes
        .iter()
        .map(|node| (node.project_id, usize::from(node.ix)))
        .collect();

    // Allocate independent mutable masks directly, then share them only after
    // filling. This avoids copying zero buffers or checking refcounts per bit.
    let empty_masks = || -> Result<Vec<_>, AnalysisError> {
        (0..snapshot.nodes.len())
            .map(|_| {
                cancel.check()?;
                Ok(DenseBitSet::new(cell_centers.len()))
            })
            .collect()
    };
    let mut masks = empty_masks()?;
    // Without retained directional records, the fill loop never uses these.
    let (mut downlink_masks, mut uplink_masks) = if has_directional_inputs {
        (empty_masks()?, empty_masks()?)
    } else {
        (Vec::new(), Vec::new())
    };

    let mut has_paired_site = false;
    for (i, cell) in cells.iter().enumerate() {
        if i % 4096 == 0 {
            cancel.check()?;
        }
        if cell.unavailable_offline {
            continue;
        }
        let cell_index = i;
        let Some(best) = &cell.best_unit else {
            continue;
        };
        for (ordinal, margin) in best.directional_margins.iter().enumerate() {
            if ordinal % 4096 == 0 {
                cancel.check()?;
            }
            #[cfg(test)]
            tests::record_margin();
            // `node_index` addresses the cell's own source list, not the snapshot's `NodeIx`.
            let Some(node) = best.nodes.get(margin.node_index as usize) else {
                continue;
            };
            let Some(&ix) = index_of.get(&node.id) else {
                continue;
            };
            has_paired_site |= margin.tx_margin_db.is_some_and(f32::is_finite)
                && margin.rx_margin_db.is_some_and(f32::is_finite);
            let downlink = margin
                .tx_margin_db
                .is_some_and(|margin| margin.is_finite() && margin >= policy_margin);
            let uplink = margin
                .rx_margin_db
                .is_some_and(|margin| margin.is_finite() && margin >= policy_margin);
            if downlink {
                downlink_masks[ix].set_bit(cell_index);
            }
            if uplink {
                uplink_masks[ix].set_bit(cell_index);
            }
            if downlink && uplink {
                masks[ix].set_bit(cell_index);
            }
        }
    }

    cancel.check()?;
    let coverage_index = CoverageIndex {
        revision: snapshot.revision,
        profile_hash: 0,
        cell_count: cell_centers.len(),
        two_way_masks: masks.into_iter().map(Arc::new).collect(),
        downlink_masks: has_paired_site.then(|| downlink_masks.into_iter().map(Arc::new).collect()),
        uplink_masks: has_paired_site.then(|| uplink_masks.into_iter().map(Arc::new).collect()),
        margin_bands: None,
        evidence: None,
    };
    Ok((coverage_index, cell_centers))
}

#[cfg(test)]
#[path = "coverage/availability_tests.rs"]
mod availability_tests;

#[cfg(test)]
mod tests {
    use super::*;

    std::thread_local! {
        static MASK_CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static MASK_CONSTRUCTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        static CANCEL_INDEX: std::cell::RefCell<Option<CancellationToken>> = const { std::cell::RefCell::new(None) };
        static MARGINS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(super) fn record_margin() {
        MARGINS.with(|visits| visits.set(visits.get() + 1));
        if let Some(cancel) = CANCEL_INDEX.take() {
            cancel.cancel();
        }
    }

    #[test]
    fn service_alignment_cancels_inside_index_build() {
        use crate::analysis::{fixtures, population_weights::ServiceGrid};
        let cancel = CancellationToken::new();
        let margin = crate::jobs::CoverageNodeDirectionalMargins {
            node_index: 0,
            tx_margin_db: Some(5.0),
            rx_margin_db: Some(5.0),
        };
        let count = 16_384;
        CANCEL_INDEX.set(Some(cancel.clone()));
        MARGINS.set(0);
        let result = ServiceGrid::build(
            &[cell(vec![margin; count])],
            &fixtures::chain(2),
            &fixtures::any_link(),
            None,
            &cancel,
        );
        assert!(matches!(result, Err(AnalysisError::Canceled)));
        assert!((1..count).contains(&MARGINS.get()));
    }

    // Keep production's derived Clone; count only this test thread's payload
    // clones so parallel tests cannot affect the ownership regression.
    impl Clone for DenseBitSet {
        fn clone(&self) -> Self {
            MASK_CLONES.with(|count| count.set(count.get() + 1));
            Self {
                words: self.words.clone(),
                cell_count: self.cell_count,
            }
        }
    }

    pub(super) fn cell(
        raw: Vec<crate::jobs::CoverageNodeDirectionalMargins>,
    ) -> crate::jobs::HexCell {
        crate::jobs::HexCell {
            polygon: vec![(47.0, -122.0)],
            color_rgba: (0, 0, 0, 255),
            snr_db: 30.0,
            unavailable_offline: false,
            best_unit: Some(crate::jobs::BestUnitCoverage {
                nodes: Arc::from(vec![
                    crate::jobs::CoverageNodeSummary {
                        id: 0,
                        name: "a".into(),
                    },
                    crate::jobs::CoverageNodeSummary {
                        id: 1,
                        name: "b".into(),
                    },
                ]),
                winner_index: 0,
                margins: vec![crate::jobs::CoverageNodeMargin {
                    node_index: 0,
                    fade_margin_db: 30.0,
                }],
                directional_margins: raw,
            }),
        }
    }

    #[test]
    fn service_masks_require_both_directions_from_the_same_site() {
        use crate::jobs::CoverageNodeDirectionalMargins as Raw;
        let snapshot = crate::analysis::fixtures::SnapshotBuilder::with_nodes(2).build();
        let cells = vec![
            cell(vec![
                Raw {
                    node_index: 0,
                    tx_margin_db: Some(20.0),
                    rx_margin_db: Some(-5.0),
                },
                Raw {
                    node_index: 1,
                    tx_margin_db: Some(-10.0),
                    rx_margin_db: Some(30.0),
                },
            ]),
            cell(vec![
                Raw {
                    node_index: 0,
                    tx_margin_db: Some(5.0),
                    rx_margin_db: Some(5.0),
                },
                Raw {
                    node_index: 1,
                    tx_margin_db: Some(50.0),
                    rx_margin_db: None,
                },
            ]),
            cell(vec![Raw {
                node_index: 0,
                tx_margin_db: Some(f32::NAN),
                rx_margin_db: Some(50.0),
            }]),
        ];
        let (index, _) = build_coverage_index(
            &cells,
            &snapshot,
            &crate::analysis::fixtures::at_least(5.0),
            &CancellationToken::new(),
        )
        .unwrap();
        assert!(index.has_two_way_inputs());
        assert_eq!(
            index.two_way_masks[0].iter_set_bits().collect::<Vec<_>>(),
            vec![1]
        );
        assert!(index.two_way_masks[1].is_empty());
        assert_eq!(index.downlink_masks.as_ref().unwrap()[0].count_ones(), 2);
        assert_eq!(index.uplink_masks.as_ref().unwrap()[1].count_ones(), 1);
    }

    #[test]
    fn one_way_artifacts_do_not_claim_known_two_way_service() {
        let snapshot = crate::analysis::fixtures::SnapshotBuilder::with_nodes(2).build();
        let (index, _) = build_coverage_index(
            &[cell(Vec::new())],
            &snapshot,
            &crate::analysis::fixtures::any_link(),
            &CancellationToken::new(),
        )
        .unwrap();
        assert!(!index.has_two_way_inputs());
        assert!(index.is_empty());
    }

    #[test]
    fn building_coverage_does_not_clone_fresh_masks() {
        let snapshot = crate::analysis::fixtures::SnapshotBuilder::with_nodes(3).build();
        let cells = vec![
            cell(vec![crate::jobs::CoverageNodeDirectionalMargins {
                node_index: 0,
                tx_margin_db: Some(5.0),
                rx_margin_db: Some(5.0),
            }]);
            65
        ];

        MASK_CLONES.with(|count| count.set(0));
        MASK_CONSTRUCTIONS.with(|count| count.set(0));
        let (index, centers) = build_coverage_index(
            &cells,
            &snapshot,
            &crate::analysis::fixtures::at_least(5.0),
            &CancellationToken::new(),
        )
        .unwrap();
        let clones = MASK_CLONES.with(|count| count.replace(0));
        let constructions = MASK_CONSTRUCTIONS.with(|count| count.replace(0));

        assert_eq!(index.two_way_masks[0].words, vec![u64::MAX, 1]);
        assert_eq!(centers.len(), 65);
        assert_eq!(
            constructions, 9,
            "directional builds need three masks per node"
        );
        assert_eq!(
            clones, 0,
            "fresh masks must be filled without payload copies"
        );
    }

    #[test]
    fn coverage_build_preserves_grid_source_mapping_and_directional_masks() {
        use crate::jobs::{CoverageNodeDirectionalMargins as Raw, CoverageNodeSummary};

        let mut snapshot = crate::analysis::fixtures::SnapshotBuilder::with_nodes(3).build();
        snapshot.revision = ScenarioRevision(42);
        for (node, project_id) in Arc::make_mut(&mut snapshot.nodes)
            .iter_mut()
            .zip([20, 10, 30])
        {
            node.project_id = project_id;
        }
        snapshot.node_project_ids = Arc::from([20, 10, 30]);
        // Coverage ordinals differ from dense indices and include a site absent
        // from the snapshot. This is the retained artifact's source order.
        let sources: Arc<[CoverageNodeSummary]> = Arc::from(
            [30, 999, 10, 20]
                .map(|id| CoverageNodeSummary {
                    id,
                    name: format!("site-{id}"),
                })
                .to_vec(),
        );
        let mut cells: Vec<_> = (0..67)
            .map(|i| {
                let mut cell = cell(Vec::new());
                cell.polygon = vec![(10.0 + i as f64, -20.0), (12.0 + i as f64, -18.0)];
                cell.best_unit.as_mut().unwrap().nodes = sources.clone();
                cell
            })
            .collect();
        let raw = |node_index, tx_margin_db, rx_margin_db| Raw {
            node_index,
            tx_margin_db,
            rx_margin_db,
        };
        cells[0].best_unit.as_mut().unwrap().directional_margins = vec![
            raw(3, Some(2.5), Some(2.5)),
            raw(2, Some(2.4999), Some(2.5)),
            raw(0, Some(2.5), Some(2.4999)),
        ];
        cells[1] = cells[0].clone(); // Duplicate cells retain separate bit positions.
        cells[2].best_unit.as_mut().unwrap().directional_margins = vec![
            raw(3, None, Some(2.5)),
            raw(2, Some(2.5), None),
            raw(0, None, None),
        ];
        cells[3].best_unit.as_mut().unwrap().directional_margins = vec![
            raw(3, Some(f32::INFINITY), Some(2.5)),
            raw(2, Some(2.5), Some(f32::NAN)),
            raw(0, Some(f32::NEG_INFINITY), Some(2.5)),
        ];
        cells[4].best_unit.as_mut().unwrap().directional_margins = vec![
            raw(1, Some(100.0), Some(100.0)),
            raw(99, Some(100.0), Some(100.0)),
        ];
        // Separate directional records do not prove a two-way path together.
        cells[5].best_unit.as_mut().unwrap().directional_margins =
            vec![raw(3, Some(2.5), None), raw(3, None, Some(2.5))];
        cells[6].best_unit = None;
        cells[63].best_unit.as_mut().unwrap().directional_margins =
            vec![raw(2, Some(3.0), Some(3.0))];
        cells[64].best_unit.as_mut().unwrap().directional_margins =
            vec![raw(0, Some(2.5), Some(2.5))];
        cells[65].best_unit.as_mut().unwrap().directional_margins =
            vec![raw(3, Some(2.5), Some(2.5)); 2];
        cells[66].polygon.clear();
        let mut offline = cells[0].clone();
        offline.unavailable_offline = true;
        cells.push(offline.clone());
        cells.push(offline);

        let (mut index, centers) = build_coverage_index(
            &cells,
            &snapshot,
            &crate::analysis::fixtures::at_least(2.5),
            &CancellationToken::new(),
        )
        .unwrap();

        let mut expected_centers: Vec<_> = (0..67).map(|i| (11.0 + i as f64, -19.0)).collect();
        expected_centers[1] = (11.0, -19.0);
        expected_centers[66] = (0.0, 0.0);
        expected_centers.extend([(11.0, -19.0); 2]);
        assert_eq!(centers, expected_centers);
        assert_eq!(index.revision, ScenarioRevision(42));
        assert_eq!(index.profile_hash, 0);
        assert_eq!(index.cell_count, 69);
        assert!(index.margin_bands.is_none());
        for (masks, expected) in [
            (&index.two_way_masks, [[3, 2], [1 << 63, 0], [0, 1]]),
            (
                index.downlink_masks.as_ref().unwrap(),
                [[35, 2], [(1 << 63) | 12, 0], [3, 1]],
            ),
            (
                index.uplink_masks.as_ref().unwrap(),
                [[47, 2], [(1 << 63) | 3, 0], [8, 1]],
            ),
        ] {
            assert_eq!(masks.len(), 3);
            for (mask, words) in masks.iter().zip(expected) {
                assert_eq!(mask.cell_count(), 69);
                assert_eq!(mask.words, words);
                assert_eq!(Arc::strong_count(mask), 1);
            }
        }

        // All nine outputs own separate payloads, across three nodes and both directions.
        Arc::get_mut(&mut index.two_way_masks[0])
            .unwrap()
            .set_bit(6);
        assert!(!index.two_way_masks[1].get_bit(6));
        assert!(!index.two_way_masks[2].get_bit(6));
        assert!(
            index
                .downlink_masks
                .as_ref()
                .unwrap()
                .iter()
                .all(|mask| !mask.get_bit(6))
        );
        assert!(
            index
                .uplink_masks
                .as_ref()
                .unwrap()
                .iter()
                .all(|mask| !mask.get_bit(6))
        );
        Arc::get_mut(&mut index.downlink_masks.as_mut().unwrap()[0])
            .unwrap()
            .set_bit(6);
        assert!(!index.downlink_masks.as_ref().unwrap()[1].get_bit(6));
        assert!(!index.uplink_masks.as_ref().unwrap()[0].get_bit(6));
    }

    #[test]
    fn coverage_without_usable_directional_inputs_only_builds_retained_masks() {
        let mut offline = cell(vec![crate::jobs::CoverageNodeDirectionalMargins {
            node_index: 0,
            tx_margin_db: Some(100.0),
            rx_margin_db: Some(100.0),
        }]);
        offline.unavailable_offline = true;
        let mut missing = cell(Vec::new());
        missing.best_unit = None;
        for nodes in [0, 3] {
            let snapshot = crate::analysis::fixtures::SnapshotBuilder::with_nodes(nodes).build();
            for (cells, expected_centers) in [
                (vec![cell(Vec::new()); 65], vec![(47.0, -122.0); 65]),
                (vec![], vec![]),
                (vec![offline.clone()], vec![(47.0, -122.0)]),
                (
                    vec![offline.clone(), missing.clone(), cell(Vec::new())],
                    vec![(47.0, -122.0); 3],
                ),
            ] {
                MASK_CONSTRUCTIONS.with(|count| count.set(0));
                let (index, centers) = build_coverage_index(
                    &cells,
                    &snapshot,
                    &crate::analysis::fixtures::at_least(2.5),
                    &CancellationToken::new(),
                )
                .unwrap();
                let constructions = MASK_CONSTRUCTIONS.with(|count| count.replace(0));
                assert_eq!(centers, expected_centers);
                assert_eq!(index.revision, snapshot.revision);
                assert_eq!(index.profile_hash, 0);
                assert_eq!(index.cell_count, expected_centers.len());
                assert_eq!(index.two_way_masks.len(), nodes);
                assert!(!index.has_two_way_inputs());
                assert!(index.downlink_masks.is_none());
                assert!(index.uplink_masks.is_none());
                assert!(index.margin_bands.is_none());
                for mask in &index.two_way_masks {
                    assert_eq!(mask.cell_count(), expected_centers.len());
                    assert_eq!(mask.words, vec![0; expected_centers.len().div_ceil(64)]);
                }
                assert_eq!(
                    constructions, nodes,
                    "legacy/empty/offline builds only need their returned two-way masks"
                );
            }
        }
    }

    #[test]
    fn set_bits_are_bounded_by_the_declared_cell_count() {
        // 100 cells occupy two words; the 28 padding bits must stay clear or
        // `count_ones` would report coverage of cells that do not exist.
        let mut mask = DenseBitSet::new(100);
        mask.set_bit(99);
        mask.set_bit(100);
        mask.set_bit(127);
        assert!(mask.get_bit(99));
        assert!(!mask.get_bit(100));
        assert_eq!(mask.count_ones(), 1);
    }

    #[test]
    fn iterating_set_bits_agrees_with_probing_each_one() {
        let mut mask = DenseBitSet::new(200);
        for bit in [0usize, 63, 64, 65, 199] {
            mask.set_bit(bit);
        }
        assert_eq!(
            mask.iter_set_bits().collect::<Vec<_>>(),
            vec![0, 63, 64, 65, 199]
        );
        assert_eq!(mask.count_ones(), 5);
        let probed: Vec<usize> = (0..200).filter(|&i| mask.get_bit(i)).collect();
        assert_eq!(probed, mask.iter_set_bits().collect::<Vec<_>>());
    }

    #[test]
    fn iterating_set_bits_preserves_every_bit_position_and_empty_words() {
        for cell_count in 0..=193 {
            let mut mask = DenseBitSet::new(cell_count);
            assert_eq!(mask.iter_set_bits().next(), None);
            for bit in 0..cell_count {
                mask.set_bit(bit);
                {
                    let mut bits = mask.iter_set_bits();
                    assert_eq!(bits.next(), Some(bit), "cell_count={cell_count}");
                    assert_eq!(bits.next(), None);
                    assert_eq!(bits.next(), None);
                }
                mask.words.fill(0);
            }
        }
    }

    #[test]
    fn iterating_set_bits_preserves_dense_order_across_word_boundaries() {
        for cell_count in (0..=193).chain([511, 512, 513, 4095, 4096, 4097]) {
            let mut mask = DenseBitSet::new(cell_count);
            for bit in 0..cell_count {
                mask.set_bit(bit);
            }
            assert_eq!(
                mask.iter_set_bits().collect::<Vec<_>>(),
                (0..cell_count).collect::<Vec<_>>()
            );
            assert_eq!(mask.count_ones(), cell_count as u64);
        }
    }

    #[test]
    fn iterating_set_bits_matches_an_independent_scan_of_random_words() {
        let mut state = 0x6a09_e667_f3bc_c909u64;
        for cell_count in (0..=193).chain([511, 512, 513, 4095, 4096, 4097]) {
            for trial in 0..16 {
                let mut mask = DenseBitSet::new(cell_count);
                for word in &mut mask.words {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    *word = match trial % 4 {
                        0 => 0,
                        1 => 1 << (state % 64),
                        2 => state & 0x0101_0101_0101_0101,
                        _ => state,
                    };
                }
                let original_words = mask.words.clone();
                // Scan every position, including padding, independently of
                // the production iterator's set-bit traversal.
                let expected = (0..mask.words.len() * 64)
                    .filter(|&bit| mask.words[bit / 64] & (1u64 << (bit % 64)) != 0)
                    .collect::<Vec<_>>();
                assert_eq!(
                    mask.iter_set_bits().collect::<Vec<_>>(),
                    expected,
                    "cell_count={cell_count}, trial={trial}"
                );
                assert_eq!(mask.words, original_words);
            }
        }
    }

    #[test]
    fn iterating_set_bits_preserves_direct_public_word_edits_and_padding() {
        let mut mask = DenseBitSet::new(65);
        mask.words = vec![1 | (1 << 63), u64::MAX, 0, 1 << 63];
        let expected = [0, 63]
            .into_iter()
            .chain(64..128)
            .chain([255])
            .collect::<Vec<_>>();
        assert_eq!(mask.iter_set_bits().collect::<Vec<_>>(), expected);
        assert_eq!(mask.cell_count(), 65);
        assert_eq!(mask.count_ones(), 67);

        mask.words.truncate(1);
        assert_eq!(mask.iter_set_bits().collect::<Vec<_>>(), vec![0, 63]);
        mask.words.clear();
        assert_eq!(mask.iter_set_bits().next(), None);

        let mut no_cells = DenseBitSet::new(0);
        no_cells.words.push(1 << 63);
        assert_eq!(no_cells.iter_set_bits().collect::<Vec<_>>(), vec![63]);
    }

    #[test]
    fn iterating_set_bits_matches_large_sparse_and_dense_masks() {
        for stride in [64, 1] {
            let mut mask = DenseBitSet::new(1_000_003);
            for bit in (0..mask.cell_count()).step_by(stride) {
                mask.set_bit(bit);
            }
            assert!(
                mask.iter_set_bits()
                    .eq((0..mask.cell_count()).step_by(stride))
            );
            let nonzero_words = mask.words.iter().filter(|&&word| word != 0).count();
            println!(
                "stride={stride}: word_scan={}, old_bit_position_probes={}, set_bits={}; \
                 source-derived work counts, not timing or CPU instruction counts",
                mask.words.len(),
                nonzero_words * 64,
                mask.count_ones()
            );
        }
    }

    #[test]
    fn difference_and_union_compose_as_set_operations() {
        let mut a = DenseBitSet::new(64);
        let mut b = DenseBitSet::new(64);
        a.set_bit(1);
        a.set_bit(2);
        b.set_bit(2);
        b.set_bit(3);

        let mut only_in_a = a.clone();
        only_in_a.difference_with(&b);
        assert_eq!(only_in_a.iter_set_bits().collect::<Vec<_>>(), vec![1]);

        let mut both = a.clone();
        both.intersect_with(&b);
        assert_eq!(both.iter_set_bits().collect::<Vec<_>>(), vec![2]);

        let mut either = a.clone();
        either.union_with(&b);
        assert_eq!(either.iter_set_bits().collect::<Vec<_>>(), vec![1, 2, 3]);
    }

    #[test]
    fn an_index_with_no_coverage_reports_itself_empty() {
        let index = CoverageIndex::new_empty(ScenarioRevision(1), 4, 128);
        assert!(index.is_empty());
        assert_eq!(index.union_for_nodes(&[0, 1, 2, 3]).count_ones(), 0);
    }

    #[test]
    fn each_node_gets_its_own_mask() {
        let mut index = CoverageIndex::new_empty(ScenarioRevision(1), 3, 128);
        // Writing through one node's mask must not be visible from another's,
        // and must actually be writable in the first place.
        let mask = Arc::get_mut(&mut index.two_way_masks[0])
            .expect("a freshly built index must hand out unique masks");
        mask.set_bit(5);
        assert!(index.two_way_masks[0].get_bit(5));
        assert!(!index.two_way_masks[1].get_bit(5));
        assert_eq!(index.two_way_masks[1].count_ones(), 0);
    }
}
