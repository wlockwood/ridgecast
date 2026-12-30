use super::*;

impl TerrainManager {
    /// Body of one prefetch pass; blocks until its workers finish. Stops early when the
    /// global download-cancel generation moves past `cancel_generation`.
    pub(super) fn run_prefetch(
        &self,
        points: &[(f64, f64, f64)],
        config: &Arc<TerrainManagerConfig>,
        cancel_generation: u64,
    ) {
        use std::sync::atomic::Ordering;

        let CoverageTileKeys {
            bulk: bulk_keys,
            dep: dep_keys,
            gedtm: gedtm_keys,
            glo: glo_keys,
        } = self.coverage_tile_keys(points, config);

        // Distance from the nearest node to the closest point of a tile —
        // used to strongly prioritize tiles near nodes, so an accidental
        // huge coverage set downloads the useful (near-node) tiles first and
        // drops the far ones at the cap.
        let nearest_node_dist = |bounds: RasterBounds| -> f64 {
            points
                .iter()
                .map(|&(lat, lon, _)| {
                    let nlat = lat.clamp(bounds.south, bounds.north);
                    let nlon = lon.clamp(bounds.west, bounds.east);
                    haversine_distance_m(lat, lon, nlat, nlon)
                })
                .fold(f64::INFINITY, f64::min)
        };

        // Only tiles that aren't on disk yet: prefetching must not churn
        // memory by decoding tiles that are already cached locally. Each job
        // carries (distance, source rank) so the queue drains nearest-first,
        // with bulk mirror tiles winning ties at a given locality (one covers
        // as much ground as ~400 dynamic tiles, so the area becomes usable at
        // 10 m fastest).
        let mut ranked: Vec<(f64, u8, PrefetchJob)> = Vec::new();
        for key in bulk_keys {
            if !self.inner.us3dep_s3.is_tile_on_disk(key) {
                let d = nearest_node_dist(RasterBounds {
                    west: key.0 as f64,
                    south: key.1 as f64,
                    east: key.0 as f64 + 1.0,
                    north: key.1 as f64 + 1.0,
                });
                ranked.push((d, 0, PrefetchJob::Bulk10m(key)));
            }
        }
        for key in dep_keys {
            if !self.inner.us3dep.is_tile_on_disk(key, config) {
                let d = nearest_node_dist(self.inner.us3dep.three_dep_bounds_for_key(key, config));
                ranked.push((d, 1, PrefetchJob::ThreeDep(key)));
            }
        }
        for key in gedtm_keys {
            if !self.inner.gedtm30.is_tile_on_disk(key) {
                let d = nearest_node_dist(coverage_unit_bounds(key));
                ranked.push((d, 2, PrefetchJob::Gedtm30(key)));
            }
        }
        for key in glo_keys {
            if !self.inner.glo30.is_tile_on_disk(key) {
                let d = nearest_node_dist(RasterBounds {
                    west: key.0 as f64,
                    south: key.1 as f64,
                    east: key.0 as f64 + 1.0,
                    north: key.1 as f64 + 1.0,
                });
                ranked.push((d, 2, PrefetchJob::Glo30(key)));
            }
        }
        if ranked.is_empty() {
            eprintln!(
                "[Terrain] Coverage prefetch: all tiles within range of {} nodes are already cached",
                points.len()
            );
            return;
        }
        ranked.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.1.cmp(&b.1))
        });
        if ranked.len() > MAX_PREFETCH_TILES_PER_RUN {
            eprintln!(
                "[Terrain] Coverage prefetch wants {} tiles; capping this pass at the {} nearest to nodes",
                ranked.len(),
                MAX_PREFETCH_TILES_PER_RUN
            );
            ranked.truncate(MAX_PREFETCH_TILES_PER_RUN);
        }

        let jobs: std::collections::VecDeque<PrefetchJob> =
            ranked.into_iter().map(|(_, _, job)| job).collect();
        eprintln!(
            "[Terrain] Prefetching {} terrain tiles covering {} node coverage discs...",
            jobs.len(),
            points.len()
        );
        self.inner
            .prefetch
            .total
            .store(jobs.len(), Ordering::Relaxed);

        let queue = Arc::new(std::sync::Mutex::new(jobs));
        let mut handles = Vec::new();
        for _ in 0..PREFETCH_WORKERS {
            let manager = self.clone();
            let queue = queue.clone();
            let config = config.clone();
            handles.push(std::thread::spawn(move || {
                loop {
                    if !crate::engine::download_tracker::is_cancel_generation_current(
                        cancel_generation,
                    ) {
                        break;
                    }
                    let job = queue.lock().unwrap().pop_front();
                    let Some(job) = job else { break };
                    // Logged so a stalled pass can be traced to the tile it is stuck on.
                    let label = match job {
                        PrefetchJob::Bulk10m(k) => format!("10m S3 {k:?}"),
                        PrefetchJob::ThreeDep(k) => format!("3DEP {k:?}"),
                        PrefetchJob::Gedtm30(k) => format!("GEDTM30 {k:?}"),
                        PrefetchJob::Glo30(k) => format!("GLO-30 {k:?}"),
                        PrefetchJob::LegacyHgt(k) => format!("legacy HGT {k:?}"),
                    };
                    let started = std::time::Instant::now();
                    eprintln!("[Terrain] Prefetch job started: {label}");
                    crate::engine::download_tracker::with_download_trigger(
                        crate::engine::download_tracker::DownloadTrigger::AutomaticNodePrefetch,
                        || manager.run_job(job, &config, cancel_generation),
                    );
                    eprintln!(
                        "[Terrain] Prefetch job finished: {label} ({} ms)",
                        started.elapsed().as_millis()
                    );
                    manager.inner.prefetch.done.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
        for handle in handles {
            let _ = handle.join();
        }
        eprintln!(
            "[Terrain] Coverage prefetch pass complete ({} tiles)",
            self.inner.prefetch.total.load(Ordering::Relaxed)
        );
    }

    /// Prefetch the requested tile, then fill its footprint through the normal
    /// terrain fallback when the requested source cannot supply a tile.
    pub(super) fn run_job(
        &self,
        job: PrefetchJob,
        config: &Arc<TerrainManagerConfig>,
        generation: u64,
    ) {
        let (source, key) = match job {
            PrefetchJob::Bulk10m(key) => (ElevationSource::Us3depS3, key),
            PrefetchJob::ThreeDep(key) => (ElevationSource::Us3dep, key),
            PrefetchJob::Gedtm30(key) => (ElevationSource::Gedtm30, key),
            PrefetchJob::Glo30(key) => (ElevationSource::Glo30, key),
            PrefetchJob::LegacyHgt((lat, lon)) => (ElevationSource::LegacyHgt, (lon, lat)),
        };
        crate::engine::download_tracker::with_download_generation(generation, || {
            self.prepare_terrain_job(
                CoverageTerrainJob::new(source, key, config),
                None,
                false,
                config,
                generation,
                false,
            );
        });
    }
}
