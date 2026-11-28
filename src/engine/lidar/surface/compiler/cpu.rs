//! Node transactions are merged only after the entire native reader succeeds.
use super::super::*;
use std::collections::HashMap;
mod ept;
pub(in crate::engine::lidar::surface) use ept::{
    AGGREGATE_BYTES, DecodeWave, NodeOutcome, decode_wave, decode_wave_width,
};

/// One node's contribution to one DSM cell. Elevations use `NODATA` for "none seen"; counts
/// saturate rather than wrap.
#[derive(Clone, Copy)]
struct CellAggregate {
    /// Highest return (surface).
    top: f32,
    /// Lowest return classified as ground.
    classified: f32,
    /// Lowest return of any class; the ground fallback when the node has no classified ground.
    minimum: f32,
    total: u16,
    bare: u16,
    ground: u16,
}
/// A node's sparse per-cell staging area, keyed by (crop index, row-major cell index). Nothing
/// touches the shared surfaces until `commit_cancellable`, so a node that fails partway
/// (corrupt data, cancel) is discarded by simply dropping this.
pub(in crate::engine::lidar::surface) struct NodeAggregate {
    cells: HashMap<(usize, usize), CellAggregate>,
    /// Cell count reserved up front; exceeding it is `SurfaceTooLarge`, never a reallocation.
    limit: usize,
    pub(crate) has_ground: bool,
    pub(crate) accepted: u64,
}
impl NodeAggregate {
    /// Reserves room for at most `expected` points per crop, capped by `allowance` (budgeted at
    /// 96 bytes per cell) and 2^20 cells. Fails if the reservation cannot be made.
    pub(in crate::engine::lidar::surface) fn new(
        expected: u64,
        crop_count: usize,
        allowance: u64,
    ) -> SurfaceResult<Self> {
        let wanted = expected
            .saturating_mul(crop_count as u64)
            .min(allowance / 96)
            .min(1_048_576) as usize;
        let mut cells = HashMap::new();
        cells
            .try_reserve(wanted)
            .map_err(|error| memory::too_large(error.to_string()))?;
        Ok(Self {
            cells,
            limit: wanted,
            has_ground: false,
            accepted: 0,
        })
    }
    /// Bins `points` into every crop whose DSM contains them. Row 0 is the north edge
    /// (`max_y`), column 0 the west edge (`min_x`). Checks cancellation every 1024 points and
    /// fails with `SurfaceTooLarge` rather than growing past the reserved cell limit.
    pub(in crate::engine::lidar::surface) fn ingest(
        &mut self,
        pairs: &[SurfacePair],
        points: &[DecodedPoint],
        cancel: &AtomicBool,
    ) -> SurfaceResult<()> {
        let _timing = super::span(super::BuildStage::Aggregate, 0, points.len() as u64);
        self.has_ground |= points.iter().any(|point| point.is_ground());
        self.accepted = self.accepted.saturating_add(points.len() as u64);
        for (number, point) in points.iter().enumerate() {
            if number.is_multiple_of(1024)
                && (cancel.load(Ordering::Relaxed)
                    || !crate::engine::download_tracker::current_task_active())
            {
                return Err(SurfaceError::canceled());
            }
            for (crop, pair) in pairs.iter().enumerate() {
                // Reject west/north of the grid first: a negative float-to-usize cast would
                // saturate to 0 and misplace the point in the edge cell.
                if point.x < pair.dsm.min_x || point.y > pair.dsm.max_y {
                    continue;
                }
                let col = ((point.x - pair.dsm.min_x) / pair.dsm.resolution_m) as usize;
                let row = ((pair.dsm.max_y - point.y) / pair.dsm.resolution_m) as usize;
                if col >= pair.dsm.width || row >= pair.dsm.height {
                    continue;
                }
                let key = (crop, row * pair.dsm.width + col);
                if !self.cells.contains_key(&key) && self.cells.len() >= self.limit {
                    return Err(memory::too_large(
                        "transactional node aggregate exceeds admitted capacity",
                    ));
                }
                let cell = self.cells.entry(key).or_insert(CellAggregate {
                    top: NODATA,
                    classified: NODATA,
                    minimum: NODATA,
                    total: 0,
                    bare: 0,
                    ground: 0,
                });
                let z = point.z as f32;
                if cell.top == NODATA || z > cell.top {
                    cell.top = z;
                }
                if cell.minimum == NODATA || z < cell.minimum {
                    cell.minimum = z;
                }
                cell.total = cell.total.saturating_add(1);
                if point.is_bare_surface() {
                    cell.bare = cell.bare.saturating_add(1);
                }
                if point.is_ground() {
                    cell.ground = cell.ground.saturating_add(1);
                    if cell.classified == NODATA || z < cell.classified {
                        cell.classified = z;
                    }
                }
            }
        }
        Ok(())
    }
    #[cfg(test)]
    fn commit(self, pairs: &mut [SurfacePair]) {
        self.commit_cancellable(pairs, &AtomicBool::new(false))
            .unwrap();
    }
    /// Merges the staged cells into `pairs`: DSM keeps the highest top, DTM the lowest ground,
    /// support counts add (saturating at 255). If this node is the first to carry classified
    /// ground, ground previously inferred from unclassified minima is wiped first, because
    /// classified ground supersedes that fallback. Cancel leaves `pairs` partially merged, so
    /// callers must treat a canceled build as discarded.
    pub(in crate::engine::lidar::surface) fn commit_cancellable(
        self,
        pairs: &mut [SurfacePair],
        cancel: &AtomicBool,
    ) -> SurfaceResult<()> {
        let check = || {
            if cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
            {
                Err(SurfaceError::canceled())
            } else {
                Ok(())
            }
        };
        if self.has_ground && pairs.iter().any(|pair| !pair.has_classified_ground) {
            for pair in pairs.iter_mut() {
                for (index, (ground, support)) in pair
                    .dtm
                    .data
                    .iter_mut()
                    .zip(&mut pair.support.cells)
                    .enumerate()
                {
                    if index.is_multiple_of(1024) {
                        check()?;
                    }
                    *ground = NODATA;
                    support.clear_ground();
                }
                pair.has_classified_ground = true;
            }
        }
        for (ordinal, ((number, index), cell)) in self.cells.into_iter().enumerate() {
            if ordinal.is_multiple_of(1024) {
                check()?;
            }
            let pair = &mut pairs[number];
            let top = &mut pair.dsm.data[index];
            if *top == NODATA || cell.top > *top {
                *top = cell.top;
            }
            let evidence = &mut pair.support.cells[index];
            let old = evidence.surface_returns;
            evidence.observe_surface();
            evidence.surface_returns = old.saturating_add(cell.total.min(255) as u8);
            let ground = if pair.has_classified_ground {
                cell.classified
            } else {
                cell.minimum
            };
            if ground != NODATA {
                let dtm = &mut pair.dtm.data[index];
                if *dtm == NODATA || ground < *dtm {
                    *dtm = ground;
                }
                let old = evidence.ground_returns;
                evidence.observe_ground(pair.has_classified_ground);
                let count = if pair.has_classified_ground {
                    cell.ground
                } else {
                    cell.total
                };
                evidence.ground_returns = old.saturating_add(count.min(255) as u8);
            }
            pair.occupancy.total[index] = pair.occupancy.total[index].saturating_add(cell.total);
            pair.occupancy.bare[index] = pair.occupancy.bare[index].saturating_add(cell.bare);
        }
        check()
    }
    /// A provider's edited bare-earth XYZ product contributes ground observations only.
    /// It must never count again as a DSM return or manufacture a classification-density ratio.
    pub(in crate::engine::lidar::surface) fn commit_ground_only(
        self,
        pairs: &mut [SurfacePair],
        cancel: &AtomicBool,
    ) -> SurfaceResult<()> {
        for (ordinal, ((number, index), cell)) in self.cells.into_iter().enumerate() {
            if ordinal.is_multiple_of(1024)
                && (cancel.load(Ordering::Acquire)
                    || !crate::engine::download_tracker::current_task_active())
            {
                return Err(SurfaceError::canceled());
            }
            if cell.minimum == NODATA {
                continue;
            }
            let pair = &mut pairs[number];
            let ground = &mut pair.dtm.data[index];
            if *ground == NODATA || cell.minimum < *ground {
                *ground = cell.minimum;
            }
            let support = &mut pair.support.cells[index];
            let old = support.ground_returns;
            support.observe_ground(true);
            support.ground_returns = old.saturating_add(cell.total.min(255) as u8);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Vec<SurfacePair> {
        surface_pairs_for_crops(&[(0.0, 8.0, 0.0, 8.0), (20.0, 28.0, 0.0, 8.0)], 1.0).unwrap()
    }
    fn point(x: f64, z: f64, class: u8) -> DecodedPoint {
        DecodedPoint {
            x,
            y: 7.5,
            z,
            class,
        }
    }
    fn compare(a: &[SurfacePair], b: &[SurfacePair]) {
        for (a, b) in a.iter().zip(b) {
            assert_eq!(a.dsm.data, b.dsm.data);
            assert_eq!(a.dtm.data, b.dtm.data);
            assert_eq!(a.support.cells, b.support.cells);
            assert_eq!(a.occupancy.total, b.occupancy.total);
            assert_eq!(a.occupancy.bare, b.occupancy.bare);
            assert_eq!(a.has_classified_ground, b.has_classified_ground);
        }
    }
    #[test]
    fn cpu_parallel_nodes_match_serial_contract() {
        let nodes = [
            vec![point(0.5, 12.0, 1), point(20.5, -1.0, 9)],
            vec![point(0.5, 3.0, 2), point(0.5, 19.0, 6)],
            vec![point(20.5, -3.0, 2); 70_000],
        ];
        let mut serial = fixture();
        let mut staged = fixture();
        for node in nodes {
            ingest_into_tiles(&mut serial, &node);
            let mut aggregate =
                NodeAggregate::new(node.len() as u64, staged.len(), 32 * 1024 * 1024).unwrap();
            aggregate
                .ingest(&staged, &node, &AtomicBool::new(false))
                .unwrap();
            aggregate.commit(&mut staged);
        }
        compare(&serial, &staged);
    }
    #[test]
    fn later_ground_resets_disjoint_fallbacks() {
        let mut staged = fixture();
        ingest_into_tiles(&mut staged, &[point(20.5, 80.0, 1)]);
        let mut node = NodeAggregate::new(1, 2, 1024).unwrap();
        node.ingest(&staged, &[point(0.5, 20.0, 2)], &AtomicBool::new(false))
            .unwrap();
        node.commit(&mut staged);
        assert_eq!(staged[1].dtm.data[0], NODATA);
        assert_eq!(staged[1].support.cells[0].ground_returns, 0);
        assert_eq!(staged[1].dsm.data[0], 80.0);
    }
    #[test]
    fn late_corrupt_node_discards_all_contributions() {
        let mut pairs = fixture();
        ingest_into_tiles(&mut pairs, &[point(20.5, 80.0, 1)]);
        let old = pairs[1].support.cells.clone();
        let mut node = NodeAggregate::new(1, 2, 1024).unwrap();
        node.ingest(&pairs, &[point(0.5, 20.0, 2)], &AtomicBool::new(false))
            .unwrap();
        assert!(node.has_ground);
        drop(node);
        assert_eq!(pairs[1].dtm.data[0], 80.0);
        assert_eq!(pairs[1].support.cells, old);
    }
    #[test]
    fn node_staging_too_large_uses_journal_path() {
        let pairs = fixture();
        let mut node = NodeAggregate::new(2, 2, 0).unwrap();
        assert!(
            node.ingest(&pairs, &[point(0.5, 20.0, 2)], &AtomicBool::new(false))
                .is_err()
        );
    }
}
