//! Bounded terrain preparation, refilled when a node's calculation finishes.

use super::scheduler::{CacheSchedule, TileCost};
use super::*;

impl Shared {
    pub(super) fn prepare_data(self: &Arc<Self>, pool: &'static rayon::ThreadPool) {
        let discs: Vec<_> = self
            .inputs
            .nodes
            .iter()
            .map(|node| {
                (
                    node.lat,
                    node.lon,
                    node.coverage_range_m.unwrap_or(self.inputs.range_m),
                )
            })
            .collect();
        // Cached coverage needs no terrain at all. Keep positions aligned with
        // the original nodes without enumerating those cache hits' footprints.
        let positions: Vec<_> = (0..discs.len())
            .filter(|&p| !self.inputs.cached[p])
            .collect();
        let uncached_discs: Vec<_> = positions.iter().map(|&p| discs[p]).collect();
        let terrain = self.inputs.terrain.coverage_dependency_jobs(
            &uncached_discs,
            &self.inputs.cancel_flag,
            self.inputs.version,
        );
        let coarse_obstruction = self.inputs.propagation.model
            == crate::engine::propagation::PropagationModel::ItmLongleyRice
            && self.inputs.propagation.itm_dsm.coarse_global_obstruction;
        let land_cover = if self.inputs.land_cover_needed {
            let padded: Vec<_> = uncached_discs
                .iter()
                .map(|&(lat, lon, radius)| (lat, lon, radius + self.inputs.land_cover_padding_m))
                .collect();
            LandCoverManager::coverage_preparation_keys(
                &padded,
                &self.inputs.cancel_flag,
                self.inputs.version,
            )
        } else {
            vec![Vec::new(); positions.len()]
        };
        let (_, automatic) = self.inputs.terrain.coverage_cache_limits();
        let mut requests = vec![Vec::new(); discs.len()];
        let mut footprints = vec![Vec::new(); discs.len()];
        let mut tile_ids = HashMap::new();
        let mut tiles = Vec::new();
        let mut keys = Vec::new();
        for (local, &position) in positions.iter().enumerate() {
            if !self.current() {
                return;
            }
            requests[position] = terrain[local]
                .iter()
                .copied()
                .map(DataJob::Terrain)
                .chain(land_cover[local].iter().copied().map(DataJob::LandCover))
                .collect();
            let mut footprint = Vec::new();
            for &job in &terrain[local] {
                if !self.current() {
                    return;
                }
                footprint.extend(
                    self.inputs
                        .terrain
                        .coverage_job_footprint(job)
                        .into_iter()
                        .map(DataJob::Terrain),
                );
            }
            footprint.extend(land_cover[local].iter().copied().map(DataJob::LandCover));
            footprint.sort_unstable();
            footprint.dedup();
            for job in footprint {
                let id = *tile_ids.entry(job).or_insert_with(|| {
                    let id = tiles.len();
                    tiles.push(match job {
                        DataJob::Terrain(job) => TileCost {
                            pool: if automatic { 0 } else { job.cache_pool() },
                            bytes: job.decoded_bytes(),
                            load_bytes: job.decoded_bytes(),
                        },
                        DataJob::LandCover(key) => TileCost {
                            pool: 4,
                            bytes: LandCoverManager::coverage_cell_cost(key),
                            // Each automatic crop retains original and mapped
                            // 8-bit classes; overlapping sources need separate slots.
                            load_bytes: LandCoverManager::coverage_cell_cost(key) * 2 * 3600 * 3600,
                        },
                    });
                    keys.push(job);
                    id
                });
                footprints[position].push(id);
            }
        }
        let total = requests
            .iter()
            .flatten()
            .copied()
            .collect::<HashSet<_>>()
            .len();
        self.send(
            None,
            vec![if total == 0 {
                PhaseUpdate::skipped(CalcPhase::FetchingTerrain)
            } else {
                PhaseUpdate::counted(CalcPhase::FetchingTerrain, 0, total)
            }],
        );
        let mut schedule = CacheSchedule::new(footprints, tiles, &self.inputs.cached);
        let mut priority = discs.len();
        while self.current() && !schedule.all_admitted() {
            let resident_terrain = self.inputs.terrain.coverage_resident_jobs();
            let resident: Vec<_> = keys
                .iter()
                .map(|job| match job {
                    DataJob::Terrain(job) => resident_terrain.contains(job),
                    DataJob::LandCover(key) => self.inputs.land_cover.coverage_cell_resident(*key),
                })
                .collect();
            let finished: Vec<_> = self
                .readiness
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .nodes
                .iter()
                .map(|node| node.finished)
                .collect();
            let (mut limits, _) = self.inputs.terrain.coverage_cache_limits();
            // A footprint can contain a mix of NLCD and automatic WorldCover.
            // Use the smaller LRU until source-specific reservations can be
            // distinguished, avoiding simultaneous oversized crop sets.
            limits[4] = limits[4].min(crate::engine::landcover::AUTOMATIC_CACHE_TILES);
            let admitted = schedule.admit(&resident, &finished, limits);
            if admitted.is_empty() {
                // The coordinator uses a download-pool worker, never a solver
                // or the UI thread. Timeout also observes superseded runs.
                let state = self.readiness.lock().unwrap_or_else(|e| e.into_inner());
                drop(
                    self.ready
                        .wait_timeout(state, std::time::Duration::from_millis(100))
                        .unwrap_or_else(|e| e.into_inner()),
                );
                continue;
            }
            for tile_id in schedule.releasable_tiles(&finished) {
                if let DataJob::Terrain(job) = keys[tile_id] {
                    self.inputs.terrain.release_coverage_job_grace(job);
                }
            }
            for position in admitted {
                if !self.current() {
                    return;
                }
                self.set_terrain_readiness(position, TerrainReadiness::CheckingCache);
                // Disk validation is deliberately delayed until admission. A
                // previously prepared tile may have been evicted in the meantime.
                let terrain = self.inputs.terrain.coverage_preparation_jobs(
                    &[discs[position]],
                    &self.inputs.cancel_flag,
                    self.inputs.version,
                    coarse_obstruction,
                );
                let mut missing: Vec<_> = terrain
                    .into_iter()
                    .flatten()
                    .map(DataJob::Terrain)
                    .collect();
                for job in &requests[position] {
                    if let DataJob::LandCover((lon, lat)) = *job {
                        let cached = self.inputs.land_cover.coverage_cell_ready((lon, lat));
                        if !cached {
                            missing.push(*job);
                        }
                    }
                }
                if !self.current() {
                    return;
                }
                let mut new_jobs = Vec::new();
                {
                    let mut state = self.readiness.lock().unwrap_or_else(|e| e.into_inner());
                    let node = &mut state.nodes[position];
                    node.priority = priority;
                    priority = priority.saturating_add(1);
                    node.terrain = if missing.is_empty() {
                        TerrainReadiness::Ready
                    } else {
                        TerrainReadiness::NeedsDownloads {
                            done: 0,
                            total: missing.len(),
                        }
                    };
                    let missing_set: HashSet<_> = missing.iter().copied().collect();
                    for job in &requests[position] {
                        if !missing_set.contains(job) {
                            state.completed_jobs.insert(*job);
                        }
                    }
                    for job in missing {
                        match state.pending_jobs.entry(job) {
                            std::collections::hash_map::Entry::Occupied(mut entry) => {
                                entry.get_mut().push(position);
                            }
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                entry.insert(vec![position]);
                                new_jobs.push(job);
                            }
                        }
                    }
                    self.report_node(position, &state.nodes[position]);
                    self.send(
                        None,
                        vec![PhaseUpdate::counted(
                            CalcPhase::FetchingTerrain,
                            state.completed_jobs.len().min(total),
                            total,
                        )],
                    );
                    self.ready.notify_all();
                }
                for job in new_jobs {
                    let shared = self.clone();
                    pool.spawn_fifo(move || {
                        shared.prepare_data_job(job, position, total, coarse_obstruction)
                    });
                }
            }
        }
    }

    fn prepare_data_job(
        &self,
        job: DataJob,
        position: usize,
        total: usize,
        coarse_obstruction: bool,
    ) {
        if !self.current() {
            return;
        }
        let mut prepared_owners = HashSet::new();
        let mut land_cover_prepared = false;
        loop {
            let owners: Vec<_> = {
                let state = self.readiness.lock().unwrap_or_else(|e| e.into_inner());
                state
                    .pending_jobs
                    .get(&job)
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|owner| !prepared_owners.contains(owner))
                    .collect()
            };
            let prepared = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.downloading(|| {
                    if !downloads::is_cancel_generation_current(self.download_generation) {
                        return;
                    }
                    match job {
                        DataJob::Terrain(dependency) => {
                            for &owner in &owners {
                                if !self.current() {
                                    break;
                                }
                                let node = &self.inputs.nodes[owner];
                                let _context = downloads::set_download_context(
                                    downloads::DownloadContext::node_coverage(node),
                                );
                                self.inputs.terrain.prepare_coverage_dependency_for_disc(
                                    dependency,
                                    (
                                        node.lat,
                                        node.lon,
                                        node.coverage_range_m.unwrap_or(self.inputs.range_m),
                                    ),
                                    coarse_obstruction,
                                );
                            }
                        }
                        DataJob::LandCover((lon, lat)) if !land_cover_prepared => {
                            let _context = downloads::set_download_context(
                                downloads::DownloadContext::node_coverage(
                                    &self.inputs.nodes[position],
                                ),
                            );
                            self.inputs
                                .land_cover
                                .fetch_tile_for_point(lat as f64 + 0.5, lon as f64 + 0.5);
                        }
                        _ => {}
                    }
                });
            }));
            prepared_owners.extend(owners);
            land_cover_prepared = true;
            if prepared.is_err() {
                eprintln!("Coverage data preparation failed; retaining available terrain");
            }
            let mut state = self.readiness.lock().unwrap_or_else(|e| e.into_inner());
            // Owners may join while a source is being acquired. Check and remove
            // them under the same lock, so no newly admitted circle is released
            // merely because another circle shared its source-file job.
            if matches!(job, DataJob::Terrain(_))
                && self.current()
                && prepared.is_ok()
                && state
                    .pending_jobs
                    .get(&job)
                    .is_some_and(|owners| owners.iter().any(|p| !prepared_owners.contains(p)))
            {
                drop(state);
                continue;
            }
            for position in state.pending_jobs.remove(&job).unwrap_or_default() {
                let node = &mut state.nodes[position];
                if let TerrainReadiness::NeedsDownloads { done, total } = node.terrain {
                    node.terrain = if done + 1 == total {
                        TerrainReadiness::Ready
                    } else {
                        TerrainReadiness::NeedsDownloads {
                            done: done + 1,
                            total,
                        }
                    };
                    self.report_node(position, node);
                }
            }
            state.completed_jobs.insert(job);
            self.send(
                None,
                vec![PhaseUpdate::counted(
                    CalcPhase::FetchingTerrain,
                    state.completed_jobs.len().min(total),
                    total,
                )],
            );
            self.ready.notify_all();
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::handoff_fixture;
    use super::*;

    #[test]
    fn shared_terrain_job_prepares_each_owners_distinct_circle_and_fallback() {
        use crate::engine::terrain::{ElevationSource, TerrainManagerConfig};
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (root, mut shared, _updates) = handoff_fixture();
        let cache = root.path().join("terrain");
        std::fs::create_dir_all(cache.join("3dep13")).unwrap();
        std::fs::create_dir_all(cache.join("glo30")).unwrap();
        let pixels: Vec<f32> = (0..256 * 256)
            .map(|i| if i % 256 < 128 { 100.0 } else { f32::NAN })
            .collect();
        let encoded = crate::engine::terrain::geotiff::tests::encode_predictor3_tiled_lzw_f32(
            256, 256, 32, 32, &pixels,
        );
        std::fs::write(cache.join("3dep13/USGS_13_n44w079.tif"), encoded).unwrap();
        tiff::encoder::TiffEncoder::new(
            std::fs::File::create(cache.join("glo30/Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif"))
                .unwrap(),
        )
        .unwrap()
        .write_image::<tiff::encoder::colortype::Gray32Float>(2, 2, &[135.0; 4])
        .unwrap();
        let owner = Arc::get_mut(&mut shared).unwrap();
        owner.inputs.nodes[0].lat = 43.75;
        owner.inputs.nodes[0].lon = -78.75;
        owner.inputs.nodes[1].lat = 43.25;
        owner.inputs.nodes[1].lon = -78.25;
        owner.inputs.terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(cache),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: true,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        ));
        let job = shared.inputs.terrain.coverage_dependency_jobs(
            &[(43.75, -78.75, 100.0)],
            &shared.inputs.cancel_flag,
            shared.inputs.version,
        )[0][0];
        let key = DataJob::Terrain(job);
        {
            let mut state = shared.readiness.lock().unwrap();
            state.pending_jobs.insert(key, vec![0, 1]);
            for node in &mut state.nodes {
                node.terrain = TerrainReadiness::NeedsDownloads { done: 0, total: 1 };
            }
        }
        shared.prepare_data_job(key, 0, 1, false);
        assert!(
            shared
                .readiness
                .lock()
                .unwrap()
                .nodes
                .iter()
                .all(|n| n.terrain == TerrainReadiness::Ready)
        );
        assert!(
            shared
                .inputs
                .terrain
                .tile_statuses()
                .iter()
                .any(|j| j.source == ElevationSource::Glo30
                    && matches!(j.kind, crate::engine::terrain::TileStatusKind::Ready)),
            "the second circle's NoData must prepare its global fallback before both owners are released"
        );
    }

    #[test]
    fn shared_preparation_releases_all_owners_and_counts_repeat_validation_once() {
        let (_root, mut shared, _updates) = handoff_fixture();
        Arc::get_mut(&mut shared).unwrap().download_generation = u64::MAX;
        let job = DataJob::LandCover((-123, 47));
        {
            let mut state = shared.readiness.lock().unwrap();
            state.pending_jobs.insert(job, vec![0, 1]);
            for node in &mut state.nodes {
                node.terrain = TerrainReadiness::NeedsDownloads { done: 0, total: 1 };
            }
        }
        shared.prepare_data_job(job, 0, 1, false);
        {
            let mut state = shared.readiness.lock().unwrap();
            assert!(state.pending_jobs.is_empty());
            assert!(
                state
                    .nodes
                    .iter()
                    .all(|node| node.terrain == TerrainReadiness::Ready)
            );
            assert_eq!(state.completed_jobs.len(), 1);
            state.nodes[1].terrain = TerrainReadiness::NeedsDownloads { done: 0, total: 1 };
            state.pending_jobs.insert(job, vec![1]);
        }
        shared.prepare_data_job(job, 1, 1, false);
        let state = shared.readiness.lock().unwrap();
        assert_eq!(state.nodes[1].terrain, TerrainReadiness::Ready);
        assert_eq!(state.completed_jobs.len(), 1);
        assert_eq!(
            shared
                .inputs
                .land_cover
                .download_attempts
                .load(Ordering::Relaxed),
            0
        );
    }
}
