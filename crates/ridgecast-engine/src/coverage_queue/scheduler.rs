//! Admission of coverage working sets, independent of I/O and solver threads.

use std::cmp::Reverse;

pub(super) struct TileCost {
    pub pool: usize,
    /// Bytes for terrain pools; tile count for the separate NLCD LRU.
    pub bytes: u64,
    pub load_bytes: u64,
}

pub(super) struct CacheSchedule {
    footprints: Vec<Vec<usize>>,
    tiles: Vec<TileCost>,
    admitted: Vec<bool>,
    cached: Vec<bool>,
}

impl CacheSchedule {
    pub fn new(footprints: Vec<Vec<usize>>, tiles: Vec<TileCost>, cached: &[bool]) -> Self {
        Self {
            footprints,
            tiles,
            admitted: cached.to_vec(),
            cached: cached.to_vec(),
        }
    }

    /// Reserve a union of working sets until their calculations finish. Already
    /// resident tiles affect order, not capacity: they can be evicted at any time.
    pub fn admit(&mut self, resident: &[bool], finished: &[bool], limits: [u64; 5]) -> Vec<usize> {
        let mut reserved = vec![false; self.tiles.len()];
        let mut used = [0u64; 5];
        let mut active = 0;
        let mut reuse = vec![0u64; self.tiles.len()];
        for (position, footprint) in self.footprints.iter().enumerate() {
            if self.admitted[position] && !self.cached[position] && !finished[position] {
                active += 1;
                for &tile in footprint {
                    if !std::mem::replace(&mut reserved[tile], true) {
                        let cost = &self.tiles[tile];
                        used[cost.pool] = used[cost.pool].saturating_add(cost.bytes);
                    }
                }
            } else if !self.admitted[position] {
                for &tile in footprint {
                    reuse[tile] = reuse[tile].saturating_add(1);
                }
            }
        }
        let mut admitted = Vec::new();
        while active < 4 {
            if active > 0 && used.iter().zip(limits).any(|(&used, limit)| used > limit) {
                break; // An oversized node progresses alone.
            }
            let best = self
                .footprints
                .iter()
                .enumerate()
                .filter(|(position, _)| !self.admitted[*position])
                .filter_map(|(position, footprint)| {
                    let mut added = [0u64; 5];
                    let mut missing = 0u64;
                    let mut shared = 0u64;
                    for &tile in footprint {
                        let cost = &self.tiles[tile];
                        if !reserved[tile] {
                            added[cost.pool] = added[cost.pool].saturating_add(cost.bytes);
                            if !resident[tile] {
                                missing = missing.saturating_add(cost.load_bytes);
                            }
                        }
                        if reuse[tile] > 1 {
                            shared = shared.saturating_add(cost.load_bytes);
                        }
                    }
                    let fits = added
                        .iter()
                        .zip(used)
                        .zip(limits)
                        .all(|((&added, used), limit)| used.saturating_add(added) <= limit);
                    (fits || active == 0).then_some(((missing, Reverse(shared), position), added))
                })
                .min_by_key(|(score, _)| *score);
            let Some(((_, _, position), added)) = best else {
                break;
            };
            self.admitted[position] = true;
            admitted.push(position);
            active += 1;
            for (used, added) in used.iter_mut().zip(added) {
                *used = used.saturating_add(added);
            }
            for &tile in &self.footprints[position] {
                reserved[tile] = true;
                reuse[tile] = reuse[tile].saturating_sub(1);
            }
        }
        admitted
    }

    pub fn all_admitted(&self) -> bool {
        self.admitted.iter().all(|&admitted| admitted)
    }

    /// Tile indices that belong to admitted, finished nodes and are not reserved
    /// by any currently active (admitted and unfinished) node.
    pub fn releasable_tiles(&self, finished: &[bool]) -> Vec<usize> {
        let mut active_reserved = vec![false; self.tiles.len()];
        for (position, footprint) in self.footprints.iter().enumerate() {
            if self.admitted[position] && !self.cached[position] && !finished[position] {
                for &tile in footprint {
                    active_reserved[tile] = true;
                }
            }
        }
        let mut releasable = vec![false; self.tiles.len()];
        for (position, footprint) in self.footprints.iter().enumerate() {
            if self.admitted[position] && !self.cached[position] && finished[position] {
                for &tile in footprint {
                    if !active_reserved[tile] {
                        releasable[tile] = true;
                    }
                }
            }
        }
        releasable
            .into_iter()
            .enumerate()
            .filter_map(|(id, release)| release.then_some(id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tile(pool: usize, bytes: u64) -> TileCost {
        TileCost {
            pool,
            bytes,
            load_bytes: bytes,
        }
    }

    #[test]
    fn interleaved_nodes_share_one_cache_load_per_cluster() {
        let mut scheduler = CacheSchedule::new(
            vec![vec![0], vec![1], vec![0], vec![1]],
            vec![tile(0, 100), tile(0, 100)],
            &[false; 4],
        );
        let limits = [100; 5];
        let first = scheduler.admit(&[false; 2], &[false; 4], limits);
        assert_eq!(first, vec![0, 2]);
        assert!(
            scheduler
                .admit(&[true, false], &[true, false, false, false], limits)
                .is_empty()
        );
        let second = scheduler.admit(&[true, false], &[true, false, true, false], limits);
        assert_eq!(second, vec![1, 3]);
        // Independent one-tile cache oracle: count loads for the emitted order.
        let count_loads = |order: Vec<usize>| {
            let node_tiles = [0, 1, 0, 1];
            let mut resident = None;
            let mut loads = 0;
            for node in order {
                let tile = node_tiles[node];
                if resident != Some(tile) {
                    loads += 1;
                    resident = Some(tile);
                }
            }
            loads
        };
        assert_eq!(count_loads(vec![0, 1, 2, 3]), 4);
        assert_eq!(count_loads(first.into_iter().chain(second).collect()), 2);
    }

    #[test]
    fn residency_and_bytes_outweigh_node_position_and_tile_count() {
        let mut scheduler = CacheSchedule::new(
            vec![vec![0], vec![1, 2], vec![3]],
            vec![tile(0, 100), tile(0, 10), tile(0, 10), tile(0, 90)],
            &[false; 3],
        );
        assert_eq!(
            scheduler.admit(&[false, false, false, true], &[false; 3], [100; 5]),
            vec![2]
        );
        assert_eq!(
            scheduler.admit(&[false; 4], &[false, false, true], [100; 5]),
            vec![1]
        );
    }

    #[test]
    fn source_allowances_and_active_solve_reservations_are_independent() {
        let mut scheduler = CacheSchedule::new(
            vec![vec![0], vec![1], vec![2]],
            vec![tile(0, 100), tile(1, 100), tile(0, 100)],
            &[false; 3],
        );
        assert_eq!(
            scheduler.admit(&[false; 3], &[false; 3], [100; 5]),
            vec![0, 1]
        );
        // Claiming a solve is not completion: node 2 cannot evict node 0.
        assert!(
            scheduler
                .admit(&[false; 3], &[false; 3], [100; 5])
                .is_empty()
        );
        assert_eq!(
            scheduler.admit(&[false; 3], &[true, false, false], [100; 5]),
            vec![2]
        );
    }

    #[test]
    fn automatic_land_cover_admission_respects_the_smaller_crop_lru() {
        let capacity = crate::engine::landcover::AUTOMATIC_CACHE_TILES as usize;
        let mut scheduler = CacheSchedule::new(
            vec![(0..capacity).collect(), vec![capacity]],
            (0..=capacity).map(|_| tile(4, 1)).collect(),
            &[false; 2],
        );
        let mut limits = [u64::MAX; 5];
        limits[4] = capacity as u64;
        assert_eq!(
            scheduler.admit(&vec![false; capacity + 1], &[false; 2], limits),
            vec![1]
        );
        // The smaller job runs first; while it is active, the eight-crop job
        // cannot exceed the shared automatic WorldCover working set.
        assert!(
            scheduler
                .admit(&vec![false; capacity + 1], &[false; 2], limits)
                .is_empty()
        );
        assert_eq!(
            scheduler.admit(&vec![false; capacity + 1], &[false, true], limits),
            vec![0]
        );
    }

    #[test]
    fn overlapping_polar_crops_are_reserved_as_distinct_cache_entries() {
        let overlap = crate::engine::landcover::LandCoverManager::coverage_cell_cost((-40, 82));
        assert!(overlap >= 3, "WorldCover, Canada and MODIS can overlap");
        let mut scheduler = CacheSchedule::new(
            vec![vec![0], vec![1], vec![2]],
            (0..3).map(|_| tile(4, overlap)).collect(),
            &[false; 3],
        );
        let mut limits = [u64::MAX; 5];
        limits[4] = crate::engine::landcover::AUTOMATIC_CACHE_TILES;
        assert_eq!(scheduler.admit(&[false; 3], &[false; 3], limits).len(), 2);
        assert!(scheduler.admit(&[true; 3], &[false; 3], limits).is_empty());
    }

    #[test]
    fn one_oversized_node_progresses_alone_and_empty_work_is_bounded() {
        let mut scheduler = CacheSchedule::new(
            vec![vec![0], vec![1]],
            vec![tile(0, 200), tile(0, 300)],
            &[false; 2],
        );
        assert_eq!(scheduler.admit(&[false; 2], &[false; 2], [100; 5]), vec![0]);
        assert!(
            scheduler
                .admit(&[false; 2], &[false; 2], [100; 5])
                .is_empty()
        );
        assert_eq!(
            scheduler.admit(&[false; 2], &[true, false], [100; 5]),
            vec![1]
        );
        let mut empty = CacheSchedule::new(vec![vec![]; 7], vec![], &[false; 7]);
        assert_eq!(empty.admit(&[], &[false; 7], [0; 5]), vec![0, 1, 2, 3]);
        assert_eq!(
            empty.admit(
                &[],
                &[true, false, false, false, false, false, false],
                [0; 5]
            ),
            vec![4]
        );
    }

    #[test]
    fn completed_coverage_hits_need_no_tile_reservation() {
        let mut scheduler = CacheSchedule::new(
            vec![vec![0], vec![1]],
            vec![tile(0, 500), tile(0, 100)],
            &[true, false],
        );
        assert_eq!(scheduler.admit(&[false; 2], &[false; 2], [100; 5]), vec![1]);
    }

    #[test]
    fn releasable_tiles_excludes_active_and_newly_admitted_footprints() {
        let mut scheduler = CacheSchedule::new(
            vec![vec![0, 1], vec![1, 2]],
            vec![tile(0, 50), tile(0, 50), tile(0, 50)],
            &[false; 2],
        );
        assert_eq!(scheduler.admit(&[false; 3], &[false; 2], [100; 5]), vec![0]);
        assert!(scheduler.releasable_tiles(&[false, false]).is_empty());
        assert_eq!(
            scheduler.admit(&[true, true, false], &[true, false], [100; 5]),
            vec![1]
        );
        // Tile 0 was only used by finished node 0; tile 1 is shared with newly admitted node 1.
        assert_eq!(scheduler.releasable_tiles(&[true, false]), vec![0]);
    }
}
