use super::*;

impl TerrainManager {
    /// Resolve the provider that actually supplied a probe, including fallbacks.
    pub(crate) fn offline_source_file(
        &self,
        source: ElevationSource,
        lat: f64,
        lon: f64,
    ) -> Option<PathBuf> {
        let config = self.config_snapshot();
        let key = (lon.floor() as i32, lat.floor() as i32);
        Some(match source {
            ElevationSource::LocalDem => {
                return config
                    .local_dem_sources
                    .iter()
                    .filter(|s| {
                        s.enabled && s.role == crate::engine::local_raster::RasterRole::BareEarthDem
                    })
                    .find_map(|s| {
                        self.inner
                            .local
                            .get(s)?
                            .elevation(lat, lon)
                            .map(|_| s.cached_path.clone())
                    });
            }
            ElevationSource::Us3dep => {
                let provider = &self.inner.us3dep;
                let grid = provider.three_dep_key(lat, lon, &config);
                provider.tile_path(provider.three_dep_bounds_for_key(grid, &config))
            }
            ElevationSource::Us3depS3 => self.inner.us3dep_s3.tile_path(key),
            ElevationSource::Gedtm30 => self.inner.gedtm30.tile_path(key),
            ElevationSource::Glo30 => self.inner.glo30.tile_path(key),
            ElevationSource::LegacyHgt => self.inner.legacy_hgt.hgt_path((key.1, key.0)),
            ElevationSource::Fallback => return None,
        })
    }
    /// Enumerate the not-yet-cached terrain tiles intersecting an arbitrary
    /// rectangle, ordered nearest-to-center first. Returns the ordered jobs
    /// plus whether the set was truncated at `MAX_AREA_TILES`.
    pub(super) fn enumerate_area_jobs(
        &self,
        bounds: RasterBounds,
        config: &TerrainManagerConfig,
    ) -> (Vec<PrefetchJob>, bool) {
        use std::collections::HashSet;

        let west = bounds.west.min(bounds.east).clamp(-180.0, 180.0);
        let east = bounds.west.max(bounds.east).clamp(-180.0, 180.0);
        let south = bounds.south.min(bounds.north).clamp(-90.0, 90.0);
        let north = bounds.south.max(bounds.north).clamp(-90.0, 90.0);
        let center_lat = (south + north) * 0.5;
        let center_lon = (west + east) * 0.5;

        let mut bulk_keys: HashSet<(i32, i32)> = HashSet::new();
        let mut dep_keys: HashSet<(i32, i32)> = HashSet::new();
        let mut gedtm_keys: HashSet<(i32, i32)> = HashSet::new();
        let mut glo_keys: HashSet<(i32, i32)> = HashSet::new();

        // 1° cells intersecting the rect: bulk mirror for US, GLO-30 elsewhere.
        for kx in west.floor() as i32..=east.floor() as i32 {
            for ky in south.floor() as i32..=north.floor() as i32 {
                let us = us3dep::Us3depProvider::is_probably_3dep_coverage(
                    ky as f64 + 0.5,
                    kx as f64 + 0.5,
                );
                if us {
                    if config.enable_3dep_s3_mirror {
                        bulk_keys.insert((kx, ky));
                    } else if !config.enable_3dep
                        && config.enable_gedtm30
                        && gedtm::pixel_window((kx, ky)).is_some()
                    {
                        gedtm_keys.insert((kx, ky));
                    } else if !config.enable_3dep && config.enable_glo30 {
                        glo_keys.insert((kx, ky));
                    }
                } else if config.enable_gedtm30 && gedtm::pixel_window((kx, ky)).is_some() {
                    gedtm_keys.insert((kx, ky));
                } else if config.enable_glo30 {
                    glo_keys.insert((kx, ky));
                }
            }
        }

        // Fine-grained exportImage tiles intersecting the rect.
        if config.enable_3dep {
            let deg = us3dep::Us3depProvider::effective_tile_degrees(
                config.three_dep_target_resolution_m,
            );
            let kx0 = (west / deg).floor() as i32;
            let kx1 = (east / deg).floor() as i32;
            let ky0 = (south / deg).floor() as i32;
            let ky1 = (north / deg).floor() as i32;
            for kx in kx0..=kx1 {
                for ky in ky0..=ky1 {
                    let b = self.inner.us3dep.three_dep_bounds_for_key((kx, ky), config);
                    let cl = (b.south + b.north) * 0.5;
                    let cn = (b.west + b.east) * 0.5;
                    if us3dep::Us3depProvider::is_probably_3dep_coverage(cl, cn) {
                        dep_keys.insert((kx, ky));
                    }
                }
            }
        }

        let dist_to_center = |b: RasterBounds| -> f64 {
            let nlat = center_lat.clamp(b.south, b.north);
            let nlon = center_lon.clamp(b.west, b.east);
            haversine_distance_m(center_lat, center_lon, nlat, nlon)
        };
        let cell_bounds = |key: (i32, i32)| RasterBounds {
            west: key.0 as f64,
            south: key.1 as f64,
            east: key.0 as f64 + 1.0,
            north: key.1 as f64 + 1.0,
        };

        let mut ranked: Vec<(f64, u8, PrefetchJob)> = Vec::new();
        for key in bulk_keys {
            if !self.inner.us3dep_s3.is_tile_on_disk(key) {
                ranked.push((
                    dist_to_center(cell_bounds(key)),
                    0,
                    PrefetchJob::Bulk10m(key),
                ));
            }
        }
        for key in dep_keys {
            if !self.inner.us3dep.is_tile_on_disk(key, config) {
                let d = dist_to_center(self.inner.us3dep.three_dep_bounds_for_key(key, config));
                ranked.push((d, 1, PrefetchJob::ThreeDep(key)));
            }
        }
        for key in gedtm_keys {
            if !self.inner.gedtm30.is_tile_on_disk(key) {
                ranked.push((
                    dist_to_center(cell_bounds(key)),
                    2,
                    PrefetchJob::Gedtm30(key),
                ));
            }
        }
        for key in glo_keys {
            if !self.inner.glo30.is_tile_on_disk(key) {
                ranked.push((dist_to_center(cell_bounds(key)), 2, PrefetchJob::Glo30(key)));
            }
        }
        ranked.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.1.cmp(&b.1))
        });

        let truncated = ranked.len() > MAX_AREA_TILES;
        ranked.truncate(MAX_AREA_TILES);
        (ranked.into_iter().map(|(_, _, j)| j).collect(), truncated)
    }

    /// How many not-yet-cached tiles a "download visible area" request would
    /// fetch for `bounds`, and whether that count was capped at
    /// `MAX_AREA_TILES` (meaning the area is too large to grab in one pass).
    pub fn count_area_missing_tiles(&self, bounds: RasterBounds) -> (usize, bool) {
        let (missing, capped, _) = self.inspect_area_tiles(bounds);
        (missing, capped)
    }

    pub fn inspect_areas_tiles(&self, areas: &[RasterBounds]) -> (usize, bool, bool) {
        let mut total = 0;
        let mut applicable = false;
        for &bounds in areas {
            let (missing, capped, planned) = self.inspect_area_tiles(bounds);
            applicable |= planned;
            total += missing;
            if capped || total > MAX_AREA_TILES {
                return (MAX_AREA_TILES, true, applicable);
            }
        }
        (total, false, applicable)
    }

    /// The third field distinguishes an empty provider plan from an all-cached plan.
    pub(crate) fn inspect_area_tiles(&self, bounds: RasterBounds) -> (usize, bool, bool) {
        self.inspect_provider_tiles(bounds, false)
    }

    /// Area readiness decodes files. Estimates and preparation still use the inexpensive count.
    pub(crate) fn inspect_provider_tiles(
        &self,
        bounds: RasterBounds,
        decode: bool,
    ) -> (usize, bool, bool) {
        let config = self.config_snapshot();
        let usable = |path: PathBuf, bounds| {
            path.is_file()
                && (!decode
                    || geotiff::load_geotiff_tile(&path, bounds, "offline area")
                        .is_some_and(|tile| tile.has_any_valid_data()))
        };
        let west = bounds.west.min(bounds.east).clamp(-180.0, 180.0);
        let east = bounds.west.max(bounds.east).clamp(-180.0, 180.0);
        let south = bounds.south.min(bounds.north).clamp(-90.0, 90.0);
        let north = bounds.south.max(bounds.north).clamp(-90.0, 90.0);
        let mut missing = 0usize;
        let mut applicable = false;

        // Count directly and stop once the UI-facing cap is exceeded. The
        // previous implementation built and sorted every candidate job just
        // to obtain a count; a multi-state 3DEP view can contain millions of
        // fine-grid candidates.
        for kx in west.floor() as i32..=east.floor() as i32 {
            for ky in south.floor() as i32..=north.floor() as i32 {
                if !crate::engine::download_tracker::current_task_active() {
                    return (missing, true, applicable);
                }
                let key = (kx, ky);
                let cell = coverage_unit_bounds(key);
                let us = us3dep::Us3depProvider::is_probably_3dep_coverage(
                    ky as f64 + 0.5,
                    kx as f64 + 0.5,
                );
                let tile_is_missing = if us {
                    if config.enable_3dep_s3_mirror {
                        Some(!usable(self.inner.us3dep_s3.tile_path(key), cell))
                    } else if !config.enable_3dep
                        && config.enable_gedtm30
                        && gedtm::pixel_window((kx, ky)).is_some()
                    {
                        Some(!self.inner.gedtm30.is_tile_on_disk((kx, ky)))
                    } else if !config.enable_3dep && config.enable_glo30 {
                        Some(!usable(self.inner.glo30.tile_path(key), cell))
                    } else {
                        None
                    }
                } else if config.enable_gedtm30 && gedtm::pixel_window((kx, ky)).is_some() {
                    Some(!self.inner.gedtm30.is_tile_on_disk((kx, ky)))
                } else if config.enable_glo30 {
                    Some(!usable(self.inner.glo30.tile_path(key), cell))
                } else {
                    None
                };
                if let Some(tile_is_missing) = tile_is_missing {
                    applicable = true;
                    missing += usize::from(tile_is_missing);
                    if missing > MAX_AREA_TILES {
                        return (MAX_AREA_TILES, true, true);
                    }
                }
            }
        }

        if config.enable_3dep {
            let deg = us3dep::Us3depProvider::effective_tile_degrees(
                config.three_dep_target_resolution_m,
            );
            let kx0 = (west / deg).floor() as i32;
            let kx1 = (east / deg).floor() as i32;
            let ky0 = (south / deg).floor() as i32;
            let ky1 = (north / deg).floor() as i32;
            for kx in kx0..=kx1 {
                for ky in ky0..=ky1 {
                    if !crate::engine::download_tracker::current_task_active() {
                        return (missing, true, applicable);
                    }
                    let key = (kx, ky);
                    let tile_bounds = self.inner.us3dep.three_dep_bounds_for_key(key, &config);
                    let center_lat = (tile_bounds.south + tile_bounds.north) * 0.5;
                    let center_lon = (tile_bounds.west + tile_bounds.east) * 0.5;
                    if us3dep::Us3depProvider::is_probably_3dep_coverage(center_lat, center_lon) {
                        applicable = true;
                        missing += usize::from(!usable(
                            self.inner.us3dep.tile_path(tile_bounds),
                            tile_bounds,
                        ));
                        if missing > MAX_AREA_TILES {
                            return (MAX_AREA_TILES, true, true);
                        }
                    }
                }
            }
        }

        (missing, false, applicable)
    }

    /// Force a download of every not-yet-cached terrain tile in `bounds`,
    /// regardless of node coverage. Active provider cooldowns remain in force.
    /// Non-blocking: work runs on a background worker pool and shows up in the
    /// downloads window.
    pub fn prefetch_area(&self, bounds: RasterBounds) {
        self.prefetch_areas(vec![bounds]);
    }

    pub fn prefetch_areas(&self, areas: Vec<RasterBounds>) {
        let manager = self.clone();
        let cancel_generation = crate::engine::download_tracker::cancel_all_generation();
        std::thread::spawn(move || {
            let config = manager.config_snapshot();

            let mut batches = Vec::with_capacity(areas.len());
            let mut truncated = false;
            for bounds in areas {
                let (jobs, capped) = manager.enumerate_area_jobs(bounds, &config);
                batches.push(jobs.into_iter());
                truncated |= capped;
            }
            let mut visited = std::collections::HashSet::new();
            let mut jobs = Vec::new();
            loop {
                let mut found = false;
                for batch in &mut batches {
                    if let Some(job) = batch.next() {
                        found = true;
                        if jobs.len() == MAX_AREA_TILES {
                            truncated = true;
                        } else if visited.insert(job) {
                            jobs.push(job);
                        }
                    }
                }
                if truncated && jobs.len() == MAX_AREA_TILES || !found {
                    break;
                }
            }
            if jobs.is_empty() {
                eprintln!(
                    "[Terrain] Area download: all tiles in the visible area are already cached"
                );
                return;
            }
            eprintln!(
                "[Terrain] Area download: fetching {} terrain tiles for the visible area{}...",
                jobs.len(),
                if truncated {
                    format!(" (capped at {})", MAX_AREA_TILES)
                } else {
                    String::new()
                }
            );

            let queue = Arc::new(std::sync::Mutex::new(
                jobs.into_iter().collect::<std::collections::VecDeque<_>>(),
            ));
            let mut handles = Vec::new();
            for _ in 0..PREFETCH_WORKERS {
                let manager = manager.clone();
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
                        crate::engine::download_tracker::with_download_trigger(
                            crate::engine::download_tracker::DownloadTrigger::UserRequestedArea,
                            || manager.run_job(job, &config, cancel_generation),
                        );
                    }
                }));
            }
            for handle in handles {
                let _ = handle.join();
            }
            eprintln!("[Terrain] Area download complete");
        });
    }
}
