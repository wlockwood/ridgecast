use super::*;

impl TerrainManager {
    /// Missing-tile jobs (nearest the rectangle's centre first, capped at
    /// `MAX_AREA_TILES`) plus a per-resolution count. `None` means canceled, i.e.
    /// `cancel_flag` no longer equals `active_version`.
    fn site_finder_jobs(
        &self,
        bounds: RasterBounds,
        config: &TerrainManagerConfig,
        cancel_flag: Option<&std::sync::atomic::AtomicU64>,
        active_version: u64,
    ) -> Option<(Vec<PrefetchJob>, TerrainRequestEstimate)> {
        use std::sync::atomic::Ordering;

        let canceled =
            || cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed) != active_version);
        let west = bounds.west.min(bounds.east).clamp(-180.0, 180.0);
        let east = bounds.west.max(bounds.east).clamp(-180.0, 180.0);
        let south = bounds.south.min(bounds.north).clamp(-90.0, 90.0);
        let north = bounds.south.max(bounds.north).clamp(-90.0, 90.0);
        let center_lat = (south + north) * 0.5;
        let center_lon = (west + east) * 0.5;
        let cell_bounds = |key: (i32, i32)| RasterBounds {
            west: key.0 as f64,
            south: key.1 as f64,
            east: key.0 as f64 + 1.0,
            north: key.1 as f64 + 1.0,
        };
        let distance_to_center = |tile: RasterBounds| {
            let nearest_lat = center_lat.clamp(tile.south, tile.north);
            let nearest_lon = center_lon.clamp(tile.west, tile.east);
            haversine_distance_m(center_lat, center_lon, nearest_lat, nearest_lon)
        };

        let mut ranked = Vec::new();

        // Site Finder follows the same preferred-source cascade as blocking
        // profile sampling. Only the source expected to answer for a location
        // is counted; fallback sources are requested later only if it fails.
        for lon_key in west.floor() as i32..=east.floor() as i32 {
            for lat_key in south.floor() as i32..=north.floor() as i32 {
                if canceled() {
                    return None;
                }
                let key = (lon_key, lat_key);
                let in_3dep_coverage = us3dep::Us3depProvider::is_probably_3dep_coverage(
                    lat_key as f64 + 0.5,
                    lon_key as f64 + 0.5,
                );
                let job = if in_3dep_coverage && config.enable_3dep {
                    None // Fine dynamic tiles are enumerated below.
                } else if in_3dep_coverage && config.enable_3dep_s3_mirror {
                    (!self.inner.us3dep_s3.is_tile_on_disk(key))
                        .then_some(PrefetchJob::Bulk10m(key))
                } else if config.enable_gedtm30 && gedtm::pixel_window(key).is_some() {
                    (!self.inner.gedtm30.is_tile_on_disk(key)).then_some(PrefetchJob::Gedtm30(key))
                } else if config.enable_glo30 {
                    (!self.inner.glo30.is_tile_on_disk(key)).then_some(PrefetchJob::Glo30(key))
                } else if config.enable_legacy_skadi_fallback {
                    let legacy_key = (lat_key, lon_key);
                    (!self.inner.legacy_hgt.is_tile_on_disk(legacy_key))
                        .then_some(PrefetchJob::LegacyHgt(legacy_key))
                } else {
                    None
                };
                if let Some(job) = job {
                    ranked.push((distance_to_center(cell_bounds(key)), job));
                }
            }
        }

        let mut extent_capped = false;
        if config.enable_3dep {
            let tile_degrees = us3dep::Us3depProvider::effective_tile_degrees(
                config.three_dep_target_resolution_m,
            );
            let mut lon_start = (west / tile_degrees).floor() as i32;
            let mut lon_end = (east / tile_degrees).floor() as i32;
            let mut lat_start = (south / tile_degrees).floor() as i32;
            let mut lat_end = (north / tile_degrees).floor() as i32;
            let lon_count = i64::from(lon_end) - i64::from(lon_start) + 1;
            let lat_count = i64::from(lat_end) - i64::from(lat_start) + 1;
            let candidate_count = lon_count.saturating_mul(lat_count);
            if candidate_count > MAX_AREA_TILES as i64 {
                // Avoid walking millions of fine-grid cells for an already
                // impractically large scan. Keep the nearest rectangular
                // subset; the estimate clearly reports that it was capped.
                let scale = (MAX_AREA_TILES as f64 / candidate_count as f64).sqrt();
                let keep_lon = ((lon_count as f64 * scale).floor() as i64).max(1);
                let keep_lat = ((lat_count as f64 * scale).floor() as i64).max(1);
                let center_lon_key = (center_lon / tile_degrees).floor() as i32;
                let center_lat_key = (center_lat / tile_degrees).floor() as i32;
                lon_start = lon_start.max(center_lon_key - (keep_lon / 2) as i32);
                lon_end = lon_end.min(lon_start + keep_lon as i32 - 1);
                lat_start = lat_start.max(center_lat_key - (keep_lat / 2) as i32);
                lat_end = lat_end.min(lat_start + keep_lat as i32 - 1);
                extent_capped = true;
            }
            for lon_key in lon_start..=lon_end {
                for lat_key in lat_start..=lat_end {
                    if canceled() {
                        return None;
                    }
                    let key = (lon_key, lat_key);
                    let tile = self.inner.us3dep.three_dep_bounds_for_key(key, config);
                    let tile_lat = (tile.south + tile.north) * 0.5;
                    let tile_lon = (tile.west + tile.east) * 0.5;
                    if us3dep::Us3depProvider::is_probably_3dep_coverage(tile_lat, tile_lon)
                        && !self.inner.us3dep.is_tile_on_disk(key, config)
                    {
                        ranked.push((distance_to_center(tile), PrefetchJob::ThreeDep(key)));
                    }
                }
            }
        }

        ranked.sort_by(|left, right| {
            left.0
                .partial_cmp(&right.0)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let capped = extent_capped || ranked.len() > MAX_AREA_TILES;
        ranked.truncate(MAX_AREA_TILES);
        let jobs = ranked.into_iter().map(|(_, job)| job).collect::<Vec<_>>();

        let mut counts = std::collections::HashMap::<u64, (f64, usize)>::new();
        for job in &jobs {
            let resolution_m = match job {
                PrefetchJob::ThreeDep(_) => config.three_dep_target_resolution_m,
                PrefetchJob::Bulk10m(_) => 10.0,
                PrefetchJob::Gedtm30(_) | PrefetchJob::Glo30(_) | PrefetchJob::LegacyHgt(_) => 30.0,
            };
            counts
                .entry(resolution_m.to_bits())
                .and_modify(|(_, count)| *count += 1)
                .or_insert((resolution_m, 1));
        }
        let mut requirements = counts
            .into_values()
            .map(|(resolution_m, count)| TerrainResolutionRequirement {
                resolution_m,
                count,
            })
            .collect::<Vec<_>>();
        requirements.sort_by(|left, right| {
            left.resolution_m
                .partial_cmp(&right.resolution_m)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        Some((
            jobs,
            TerrainRequestEstimate {
                requirements,
                capped,
            },
        ))
    }

    #[cfg(test)]
    pub fn estimate_site_finder_terrain(&self, bounds: RasterBounds) -> TerrainRequestEstimate {
        let config = self.config_snapshot();
        self.site_finder_jobs(bounds, &config, None, 0)
            .map(|(_, estimate)| estimate)
            .unwrap_or_default()
    }

    /// Estimate of the tiles Site Finder would download for `bounds`, `None` if
    /// canceled. Checks the disk only; starts no downloads.
    pub fn estimate_site_finder_terrain_cancellable(
        &self,
        bounds: RasterBounds,
        cancel_flag: &std::sync::atomic::AtomicU64,
        active_version: u64,
    ) -> Option<TerrainRequestEstimate> {
        let config = self.config_snapshot();
        self.site_finder_jobs(bounds, &config, Some(cancel_flag), active_version)
            .map(|(_, estimate)| estimate)
    }

    /// Downloads the missing tiles for `bounds` and blocks until done or canceled
    /// (worker thread only). `on_estimate` fires once, before any download starts.
    pub fn prepare_site_finder_terrain(
        &self,
        bounds: RasterBounds,
        cancel_flag: &Arc<std::sync::atomic::AtomicU64>,
        active_version: u64,
        on_estimate: impl FnOnce(&TerrainRequestEstimate),
    ) -> TerrainRequestEstimate {
        use std::sync::atomic::Ordering;

        let cancel_generation = crate::engine::download_tracker::cancel_all_generation();
        let config = self.config_snapshot();
        let Some((jobs, estimate)) =
            self.site_finder_jobs(bounds, &config, Some(cancel_flag), active_version)
        else {
            return TerrainRequestEstimate::default();
        };
        on_estimate(&estimate);
        if jobs.is_empty() {
            return estimate;
        }

        let queue = Arc::new(std::sync::Mutex::new(
            jobs.into_iter().collect::<std::collections::VecDeque<_>>(),
        ));
        let mut workers = Vec::new();
        for _ in 0..PREFETCH_WORKERS {
            let manager = self.clone();
            let queue = queue.clone();
            let config = config.clone();
            let cancel_flag = cancel_flag.clone();
            workers.push(std::thread::spawn(move || {
                loop {
                    if cancel_flag.load(Ordering::Relaxed) != active_version
                        || !crate::engine::download_tracker::is_cancel_generation_current(
                            cancel_generation,
                        )
                    {
                        break;
                    }
                    let Some(job) = queue.lock().unwrap().pop_front() else {
                        break;
                    };
                    crate::engine::download_tracker::with_download_trigger(
                        crate::engine::download_tracker::DownloadTrigger::SiteFinder,
                        || manager.run_job(job, &config, cancel_generation),
                    );
                }
            }));
        }
        for worker in workers {
            let _ = worker.join();
        }
        estimate
    }
}
