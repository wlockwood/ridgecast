use super::*;

impl TerrainManager {
    /// Plan all dependencies before a coverage solve starts, aligned with the
    /// input discs. This worker-only scan warms and validates disk caches but
    /// starts no network acquisition. It has no automatic-prefetch tile cap.
    pub(crate) fn coverage_preparation_jobs(
        &self,
        discs: &[(f64, f64, f64)],
        cancel_flag: &AtomicU64,
        version: u64,
        coarse_obstruction: bool,
    ) -> Vec<Vec<CoverageTerrainJob>> {
        let config = self.config_snapshot();
        let active = || cancel_flag.load(Ordering::Relaxed) == version;
        let mut cached_jobs = std::collections::HashMap::new();
        self.coverage_dependency_jobs(discs, cancel_flag, version)
            .into_iter()
            .zip(discs)
            .map(|(mut jobs, &disc)| {
                if config.local_dem_first
                    && coverage_disc_bounds(disc)
                        .iter()
                        .all(|&region| self.local_covers_coverage_region(region, &config, &active))
                {
                    return Vec::new();
                }
                jobs.retain(|job| {
                    let bounds = if job.source == ElevationSource::Us3dep {
                        self.inner.us3dep.three_dep_bounds_for_key(job.key, &config)
                    } else {
                        coverage_unit_bounds(job.key)
                    };
                    active()
                        && !(config.local_dem_first
                            && self.local_covers_coverage_region(bounds, &config, &active))
                        && !*cached_jobs
                            .entry((*job, disc.0.to_bits(), disc.1.to_bits(), disc.2.to_bits()))
                            .or_insert_with(|| {
                                let footprint = TerrainFootprint::Circle {
                                    center: GeoPoint {
                                        lat: disc.0,
                                        lon: disc.1,
                                    },
                                    radius_m: disc.2,
                                };
                                self.coverage_job_cached_complete_for_footprint(
                                    *job,
                                    &config,
                                    &active,
                                    Some(&footprint),
                                    coarse_obstruction,
                                )
                            })
                });
                jobs
            })
            .collect()
    }

    /// Full preferred-source footprints, including cached tiles. Geometry and
    /// configuration only: do not decode the entire selection to choose its order.
    pub(crate) fn coverage_dependency_jobs(
        &self,
        discs: &[(f64, f64, f64)],
        cancel_flag: &AtomicU64,
        version: u64,
    ) -> Vec<Vec<CoverageTerrainJob>> {
        let config = self.config_snapshot();
        let active = || cancel_flag.load(Ordering::Relaxed) == version;
        discs
            .iter()
            .map(|&disc| {
                let regions = coverage_disc_bounds(disc);
                if !active() || regions.is_empty() {
                    return Vec::new();
                }
                let mut jobs = std::collections::HashSet::new();
                if config.enable_3dep {
                    let degree = us3dep::Us3depProvider::effective_tile_degrees(
                        config.three_dep_target_resolution_m,
                    );
                    for covered in coverage_3dep_regions() {
                        for key in coverage_disc_tile_keys(
                            disc,
                            degree,
                            Some(covered),
                            cancel_flag,
                            version,
                        ) {
                            jobs.insert(CoverageTerrainJob::new(
                                ElevationSource::Us3dep,
                                key,
                                &config,
                            ));
                        }
                    }
                }
                for key in coverage_disc_tile_keys(disc, 1.0, None, cancel_flag, version) {
                    if !active() {
                        return Vec::new();
                    }
                    let bounds = coverage_unit_bounds(key);
                    let in_3dep = coverage_3dep_regions().iter().any(|&covered| {
                        coverage_bounds_intersection(bounds, covered)
                            .is_some_and(|region| coverage_disc_intersects_bounds(disc, region))
                    });
                    if in_3dep && !config.enable_3dep && config.enable_3dep_s3_mirror {
                        jobs.insert(CoverageTerrainJob::new(
                            ElevationSource::Us3depS3,
                            key,
                            &config,
                        ));
                    }
                    // A disc can cross a dataset boundary inside one tile. Its
                    // global part still needs a preferred global dependency.
                    let outside_3dep = coverage_outside_3dep(bounds)
                        .iter()
                        .any(|&region| coverage_disc_intersects_bounds(disc, region));
                    let global_needed = outside_3dep
                        || (in_3dep && !config.enable_3dep && !config.enable_3dep_s3_mirror);
                    if global_needed {
                        let source = if config.enable_gedtm30 && gedtm::pixel_window(key).is_some()
                        {
                            Some(ElevationSource::Gedtm30)
                        } else if config.enable_glo30 {
                            Some(ElevationSource::Glo30)
                        } else if config.enable_legacy_skadi_fallback {
                            Some(ElevationSource::LegacyHgt)
                        } else {
                            None
                        };
                        if let Some(source) = source {
                            jobs.insert(CoverageTerrainJob::new(source, key, &config));
                        }
                    }
                }
                if !active() {
                    return Vec::new();
                }
                let mut jobs: Vec<_> = jobs.into_iter().collect();
                jobs.sort_unstable();
                jobs
            })
            .collect()
    }

    /// Conservative working set, including enabled fallbacks which a blank
    /// preferred tile could require. These are estimates, not acquisition requests.
    pub(crate) fn coverage_job_footprint(
        &self,
        job: CoverageTerrainJob,
    ) -> Vec<CoverageTerrainJob> {
        let config = self.config_snapshot();
        let bounds = if job.source == ElevationSource::Us3dep {
            self.inner.us3dep.three_dep_bounds_for_key(job.key, &config)
        } else {
            coverage_unit_bounds(job.key)
        };
        let mut footprint = vec![job];
        for source in [
            ElevationSource::Us3depS3,
            ElevationSource::Gedtm30,
            ElevationSource::Glo30,
            ElevationSource::LegacyHgt,
        ] {
            if source <= job.source || !coverage_source_enabled(source, &config) {
                continue;
            }
            for lon in bounds.west.floor() as i32..bounds.east.ceil() as i32 {
                for lat in bounds.south.floor() as i32..bounds.north.ceil() as i32 {
                    if source == ElevationSource::Gedtm30
                        && gedtm::pixel_window((lon, lat)).is_none()
                    {
                        continue;
                    }
                    footprint.push(CoverageTerrainJob::new(source, (lon, lat), &config));
                }
            }
        }
        footprint
    }

    /// Resident metadata only. In particular, a tile on disk is not a RAM hit.
    pub(crate) fn coverage_resident_jobs(&self) -> std::collections::HashSet<CoverageTerrainJob> {
        let config = self.config_snapshot();
        let mut jobs = std::collections::HashSet::new();
        for (source, statuses) in [
            (
                ElevationSource::Us3dep,
                self.inner.us3dep.tile_statuses(&config),
            ),
            (
                ElevationSource::Us3depS3,
                self.inner.us3dep_s3.tile_statuses(),
            ),
            (ElevationSource::Gedtm30, self.inner.gedtm30.tile_statuses()),
            (ElevationSource::Glo30, self.inner.glo30.tile_statuses()),
            (
                ElevationSource::LegacyHgt,
                self.inner.legacy_hgt.tile_statuses(),
            ),
        ] {
            for (bounds, status) in statuses {
                if !matches!(status, TileStatusKind::Ready | TileStatusKind::NoData) {
                    continue;
                }
                let key = if source == ElevationSource::Us3dep {
                    self.inner.us3dep.three_dep_key(
                        (bounds.south + bounds.north) * 0.5,
                        (bounds.west + bounds.east) * 0.5,
                        &config,
                    )
                } else {
                    (bounds.west.floor() as i32, bounds.south.floor() as i32)
                };
                jobs.insert(CoverageTerrainJob::new(source, key, &config));
            }
        }
        jobs
    }

    pub(crate) fn coverage_cache_limits(&self) -> ([u64; 5], bool) {
        let config = self.config_snapshot();
        let automatic = config.automatic_tile_cache();
        let mut limits = [config.manual_cache_bytes() as u64; 5];
        if automatic {
            limits[0] = crate::engine::decoded_memory::target_bytes();
        }
        // NLCD has a separate, count-limited LRU, not a terrain byte allowance.
        limits[4] = 32;
        (limits, automatic)
    }

    /// Validate only an admitted dependency, retaining corrupt-cache repair.
    #[cfg(test)]
    pub(crate) fn prepare_coverage_dependency(&self, job: CoverageTerrainJob) {
        let config = self.config_snapshot();
        let active = || crate::engine::download_tracker::current_task_active();
        if !self.coverage_job_cached_complete(job, &config, &active) {
            self.prepare_coverage_job(job);
        }
    }

    /// Shape-aware preparation for the admitted node. Shared source acquisition
    /// remains deduplicated; requested blocks are retained in the bounded cache.
    pub(crate) fn prepare_coverage_dependency_for_disc(
        &self,
        job: CoverageTerrainJob,
        disc: (f64, f64, f64),
        coarse_obstruction: bool,
    ) {
        let footprint = TerrainFootprint::Circle {
            center: GeoPoint {
                lat: disc.0,
                lon: disc.1,
            },
            radius_m: disc.2,
        };
        let config = self.config_snapshot();
        let active = || crate::engine::download_tracker::current_task_active();
        if !self.coverage_job_cached_complete_for_footprint(
            job,
            &config,
            &active,
            Some(&footprint),
            coarse_obstruction,
        ) {
            self.prepare_coverage_job_with_footprint(job, Some(&footprint), coarse_obstruction);
        }
    }

    /// True when `job` needs no acquisition: its tile, plus any lower-priority sources
    /// that could fill its NoData pixels, are already decoded or confirmed absent.
    /// False also on cancel or on the main thread (this decodes tiles).
    #[cfg(test)]
    fn coverage_job_cached_complete(
        &self,
        job: CoverageTerrainJob,
        config: &Arc<TerrainManagerConfig>,
        active: &impl Fn() -> bool,
    ) -> bool {
        self.coverage_job_cached_complete_for_footprint(job, config, active, None, false)
    }

    fn coverage_job_cached_complete_for_footprint(
        &self,
        job: CoverageTerrainJob,
        config: &Arc<TerrainManagerConfig>,
        active: &impl Fn() -> bool,
        footprint: Option<&TerrainFootprint>,
        coarse_obstruction: bool,
    ) -> bool {
        if !active() || is_main_thread() {
            return false;
        }
        let bounds = if job.source == ElevationSource::Us3dep {
            self.inner.us3dep.three_dep_bounds_for_key(job.key, config)
        } else {
            coverage_unit_bounds(job.key)
        };
        let paired_surface_ready = |source, key| {
            source != ElevationSource::Gedtm30
                || !coarse_obstruction
                || !config.enable_glo30
                || !matches!(
                    self.load_cached_coverage_tile(ElevationSource::Glo30, key, config),
                    CoverageCachedTile::NeedsPreparation
                )
        };
        let mut prepared = Vec::new();
        match self.load_cached_coverage_tile(job.source, job.key, config) {
            CoverageCachedTile::Ready(tile) => {
                if !paired_surface_ready(job.source, job.key) {
                    return false;
                }
                if coverage_tile_has_complete_footprint_data(&tile, bounds, footprint, active) {
                    return true;
                }
                prepared.push(tile);
            }
            CoverageCachedTile::NoData => {}
            CoverageCachedTile::NeedsPreparation => return false,
        }
        for source in [
            ElevationSource::Us3depS3,
            ElevationSource::Gedtm30,
            ElevationSource::Glo30,
            ElevationSource::LegacyHgt,
        ] {
            if source <= job.source || !coverage_source_enabled(source, config) {
                continue;
            }
            for x in bounds.west.floor() as i32..bounds.east.ceil() as i32 {
                for y in bounds.south.floor() as i32..bounds.north.ceil() as i32 {
                    if !active() {
                        return false;
                    }
                    let key = (x, y);
                    let Some(region) =
                        coverage_bounds_intersection(bounds, coverage_unit_bounds(key))
                    else {
                        continue;
                    };
                    if (source == ElevationSource::Us3depS3
                        && !coverage_3dep_regions().iter().any(|&covered| {
                            coverage_bounds_intersection(region, covered).is_some()
                        }))
                        || prepared.iter().any(|tile| {
                            coverage_tile_has_complete_footprint_data(
                                tile, region, footprint, active,
                            )
                        })
                        || (config.local_dem_first
                            && self.local_covers_coverage_region(region, config, active))
                    {
                        continue;
                    }
                    match self.load_cached_coverage_tile(source, key, config) {
                        CoverageCachedTile::Ready(tile) => {
                            if !paired_surface_ready(source, key) {
                                return false;
                            }
                            prepared.push(tile);
                        }
                        CoverageCachedTile::NoData => {}
                        CoverageCachedTile::NeedsPreparation => return false,
                    }
                }
            }
        }
        // Every applicable source is decoded or confirmed NoData. No further
        // acquisition can improve these missing pixels during this run.
        active()
    }

    /// Disk-only probe of one source tile. Legacy HGT and confirmed-ocean GLO-30
    /// tiles are returned as 1x1 stand-ins (0 m placeholder) since only their
    /// presence matters to the caller, not their pixels.
    fn load_cached_coverage_tile(
        &self,
        source: ElevationSource,
        key: (i32, i32),
        config: &Arc<TerrainManagerConfig>,
    ) -> CoverageCachedTile {
        if source == ElevationSource::Gedtm30 && gedtm::pixel_window(key).is_none() {
            return CoverageCachedTile::NoData;
        }
        let bounds = if source == ElevationSource::Us3dep {
            self.inner.us3dep.three_dep_bounds_for_key(key, config)
        } else {
            coverage_unit_bounds(key)
        };
        let lat = (bounds.south + bounds.north) * 0.5;
        let lon = (bounds.west + bounds.east) * 0.5;
        let was_on_disk = self.coverage_source_tile_on_disk(source, key, config);
        match source {
            ElevationSource::Us3dep => {
                let _ = self
                    .inner
                    .us3dep
                    .load_tile_cached_worker_snapshot(
                        self.inner.us3dep.three_dep_key(lat, lon, config),
                        config,
                    )
                    .and_then(|tile| tile.sample(lat, lon));
            }
            ElevationSource::Us3depS3 => {
                let _ = self.inner.us3dep_s3.get_elevation_cached_worker(lat, lon);
            }
            ElevationSource::Gedtm30 => {
                let _ = self.inner.gedtm30.load_tile_cached_worker(key);
            }
            ElevationSource::Glo30 => {
                let _ = self.inner.glo30.get_elevation_cached_worker(lat, lon);
            }
            ElevationSource::LegacyHgt => {
                if self
                    .inner
                    .legacy_hgt
                    .get_elevation_cached_worker(lat, lon)
                    .is_some()
                {
                    // Legacy HGT is the final source, and its existing sampler
                    // returns an elevation for the entire decoded tile.
                    return CoverageCachedTile::Ready(Arc::new(TerrainTile {
                        bounds,
                        width: 1,
                        height: 1,
                        storage: crate::engine::terrain::TerrainStorage::Dense(vec![0.0]),
                    }));
                }
            }
            _ => return CoverageCachedTile::NeedsPreparation,
        }
        if was_on_disk && !self.coverage_source_tile_on_disk(source, key, config) {
            // Disk-only loaders discard corrupt files and leave a short retry
            // failure. Forget that inspection failure so the download worker
            // can repair the tile immediately.
            match source {
                ElevationSource::Us3dep => self.inner.us3dep.forget_tile(bounds, config),
                ElevationSource::Us3depS3 => self.inner.us3dep_s3.forget_tile(bounds),
                ElevationSource::Gedtm30 => self.inner.gedtm30.forget_tile(bounds),
                ElevationSource::Glo30 => self.inner.glo30.forget_tile(bounds),
                ElevationSource::LegacyHgt => self.inner.legacy_hgt.forget_tile(bounds),
                _ => {}
            }
            return CoverageCachedTile::NeedsPreparation;
        }
        let statuses = match source {
            ElevationSource::Us3dep => self.inner.us3dep.tile_statuses(config),
            ElevationSource::Us3depS3 => self.inner.us3dep_s3.tile_statuses(),
            ElevationSource::Gedtm30 => self.inner.gedtm30.tile_statuses(),
            ElevationSource::Glo30 => self.inner.glo30.tile_statuses(),
            ElevationSource::LegacyHgt => self.inner.legacy_hgt.tile_statuses(),
            _ => return CoverageCachedTile::NeedsPreparation,
        };
        let kind = statuses
            .into_iter()
            .find_map(|(tile_bounds, kind)| (tile_bounds == bounds).then_some(kind));
        match kind {
            Some(TileStatusKind::Ready) => {
                // The disk-only warmup populated the slot. A private canceled
                // scope also refuses network if eviction races this lookup.
                crate::engine::download_tracker::with_task_cancellation(
                    Arc::new(AtomicU64::new(0)),
                    || match self.load_coverage_preparation_tile(source, key, config) {
                        Some(tile) => CoverageCachedTile::Ready(tile),
                        None => CoverageCachedTile::NeedsPreparation,
                    },
                )
            }
            Some(TileStatusKind::NoData) => {
                if source == ElevationSource::Glo30 && config.assume_missing_glo30_tiles_are_ocean {
                    CoverageCachedTile::Ready(Arc::new(TerrainTile {
                        bounds,
                        width: 1,
                        height: 1,
                        storage: crate::engine::terrain::TerrainStorage::Dense(vec![0.0]),
                    }))
                } else {
                    CoverageCachedTile::NoData
                }
            }
            _ => CoverageCachedTile::NeedsPreparation,
        }
    }

    /// `key` is always (lon, lat); legacy HGT's own key order is (lat, lon), hence the swap.
    fn coverage_source_tile_on_disk(
        &self,
        source: ElevationSource,
        key: (i32, i32),
        config: &TerrainManagerConfig,
    ) -> bool {
        match source {
            ElevationSource::Us3dep => self.inner.us3dep.is_tile_on_disk(key, config),
            ElevationSource::Us3depS3 => self.inner.us3dep_s3.is_tile_on_disk(key),
            ElevationSource::Gedtm30 => self.inner.gedtm30.is_tile_on_disk(key),
            ElevationSource::Glo30 => self.inner.glo30.is_tile_on_disk(key),
            ElevationSource::LegacyHgt => self.inner.legacy_hgt.is_tile_on_disk((key.1, key.0)),
            _ => false,
        }
    }

    /// Releases the active-working-set grace period on a tile whose coverage
    /// node has finished solving and is not reserved by any active node.
    pub(crate) fn release_coverage_job_grace(&self, job: CoverageTerrainJob) {
        let config = self.config_snapshot();
        match job.source {
            ElevationSource::Us3dep => self.inner.us3dep.release_tile_grace(job.key, &config),
            ElevationSource::Us3depS3 => self.inner.us3dep_s3.release_tile_grace(job.key),
            ElevationSource::Gedtm30 => self.inner.gedtm30.release_tile_grace(job.key),
            ElevationSource::Glo30 => self.inner.glo30.release_tile_grace(job.key),
            ElevationSource::LegacyHgt => {
                self.inner
                    .legacy_hgt
                    .release_tile_grace((job.key.1, job.key.0));
            }
            _ => {}
        }
    }

    /// Acquire and decode a dependency, including missing-pixel fallbacks, on
    /// a download worker. Provider fetch state deduplicates shared fallback
    /// tiles. Caller-installed download context and cancellation scopes apply.
    #[cfg(test)]
    pub(crate) fn prepare_coverage_job(&self, job: CoverageTerrainJob) {
        self.prepare_coverage_job_with_footprint(job, None, false);
    }

    fn prepare_coverage_job_with_footprint(
        &self,
        job: CoverageTerrainJob,
        footprint: Option<&TerrainFootprint>,
        coarse_obstruction: bool,
    ) {
        self.prepare_terrain_job(
            job,
            footprint,
            coarse_obstruction,
            &self.config_snapshot(),
            crate::engine::download_tracker::cancel_all_generation(),
            true,
        );
    }

    pub(super) fn prepare_terrain_job(
        &self,
        job: CoverageTerrainJob,
        footprint: Option<&TerrainFootprint>,
        coarse_obstruction: bool,
        config: &Arc<TerrainManagerConfig>,
        generation: u64,
        require_complete: bool,
    ) {
        use crate::engine::download_tracker;

        if is_main_thread() {
            return;
        }
        let active = || {
            download_tracker::current_task_active()
                && download_tracker::is_cancel_generation_current(generation)
        };
        if !active()
            || !coverage_source_enabled(job.source, config)
            || (job.source == ElevationSource::Us3dep
                && job.resolution_bits != config.three_dep_target_resolution_m.to_bits())
        {
            return;
        }
        let bounds = if job.source == ElevationSource::Us3dep {
            self.inner.us3dep.three_dep_bounds_for_key(job.key, config)
        } else {
            coverage_unit_bounds(job.key)
        };
        if require_complete
            && config.local_dem_first
            && self.local_covers_coverage_region(bounds, config, &active)
        {
            return;
        }
        // A GEDTM crop that supplies ground also needs the corresponding
        // GLO surface. Higher-priority complete ground returns before this
        // source is reached, so it has no auxiliary download dependency.
        let prepare_paired_surface = |source, key| {
            if coarse_obstruction
                && source == ElevationSource::Gedtm30
                && config.enable_glo30
                && active()
            {
                let _ = self.inner.glo30.load_tile_by_key(key, true);
            }
        };
        let mut prepared = Vec::new();
        if let Some(tile) = self.load_coverage_preparation_tile(job.source, job.key, config) {
            prepare_paired_surface(job.source, job.key);
            if !require_complete
                || coverage_tile_has_complete_footprint_data(&tile, bounds, footprint, &active)
            {
                return;
            }
            prepared.push(tile);
        }
        if job.source == ElevationSource::LegacyHgt || !active() {
            return;
        }

        for source in [
            ElevationSource::Us3depS3,
            ElevationSource::Gedtm30,
            ElevationSource::Glo30,
            ElevationSource::LegacyHgt,
        ] {
            if source <= job.source || !coverage_source_enabled(source, config) {
                continue;
            }
            let west = bounds.west.floor() as i32;
            let east = bounds.east.ceil() as i32 - 1;
            let south = bounds.south.floor() as i32;
            let north = bounds.north.ceil() as i32 - 1;
            for x in west..=east {
                for y in south..=north {
                    if !active() {
                        return;
                    }
                    let key = (x, y);
                    let Some(region) =
                        coverage_bounds_intersection(bounds, coverage_unit_bounds(key))
                    else {
                        continue;
                    };
                    if (source == ElevationSource::Us3depS3
                        && !coverage_3dep_regions().iter().any(|&covered| {
                            coverage_bounds_intersection(region, covered).is_some()
                        }))
                        || prepared.iter().any(|tile| {
                            coverage_tile_has_complete_footprint_data(
                                tile, region, footprint, &active,
                            )
                        })
                        || (config.local_dem_first
                            && self.local_covers_coverage_region(region, config, &active))
                    {
                        continue;
                    }
                    if !active() {
                        return;
                    }
                    if let Some(tile) = self.load_coverage_preparation_tile(source, key, config) {
                        prepare_paired_surface(source, key);
                        prepared.push(tile);
                    }
                }
            }
        }
    }

    /// Blocking load (download allowed unless the task scope is canceled) of one tile,
    /// or `None` if it is not available. Legacy HGT is loaded for its cache side
    /// effect only and always returns `None`; confirmed-ocean GLO-30 becomes a 1x1
    /// zero-metre stand-in.
    fn load_coverage_preparation_tile(
        &self,
        source: ElevationSource,
        key: (i32, i32),
        config: &Arc<TerrainManagerConfig>,
    ) -> Option<Arc<TerrainTile>> {
        let result = match source {
            ElevationSource::Us3dep => self
                .inner
                .us3dep
                .load_tile_by_key_snapshot(key, config, true),
            ElevationSource::Us3depS3 => self.inner.us3dep_s3.load_tile_by_key(key, true),
            ElevationSource::Gedtm30 => self.inner.gedtm30.load_tile_by_key(key, true),
            ElevationSource::Glo30 => self.inner.glo30.load_tile_by_key(key, true),
            ElevationSource::LegacyHgt => {
                let _ = self.inner.legacy_hgt.get_tile(
                    key.1 as f64 + 0.5,
                    key.0 as f64 + 0.5,
                    config,
                    true,
                );
                return None;
            }
            _ => return None,
        };
        match result {
            TileFetchResult::Ready(tile) => Some(tile),
            TileFetchResult::NoData
                if source == ElevationSource::Glo30
                    && config.assume_missing_glo30_tiles_are_ocean =>
            {
                // This is the same configured ocean fallback the solver uses.
                Some(Arc::new(TerrainTile {
                    bounds: coverage_unit_bounds(key),
                    width: 1,
                    height: 1,
                    storage: crate::engine::terrain::TerrainStorage::Dense(vec![0.0]),
                }))
            }
            _ => None,
        }
    }

    /// Whether one enabled bare-earth local raster has valid data across all of `region`.
    fn local_covers_coverage_region(
        &self,
        region: RasterBounds,
        config: &TerrainManagerConfig,
        active: &impl Fn() -> bool,
    ) -> bool {
        config.local_dem_sources.iter().any(|source| {
            source.enabled
                && source.role == crate::engine::local_raster::RasterRole::BareEarthDem
                && self.inner.local.get(source).is_some_and(|raster| {
                    coverage_tile_has_complete_data(&raster.tile, region, active)
                })
        })
    }

    /// Terrain tiles that a set of `(lat, lon, radius_m)` coverage discs
    /// touches, as `(bulk 10m, dynamic 3DEP, GLO-30)` key sets.
    ///
    /// Shared by the prefetcher and the pre-flight cache estimate so the two
    /// can never disagree about what a coverage run will need.
    pub(super) fn coverage_tile_keys(
        &self,
        points: &[(f64, f64, f64)],
        config: &TerrainManagerConfig,
    ) -> CoverageTileKeys {
        use std::collections::HashSet;

        let mut bulk_keys: HashSet<(i32, i32)> = HashSet::new();
        let mut dep_keys: HashSet<(i32, i32)> = HashSet::new();
        let mut gedtm_keys: HashSet<(i32, i32)> = HashSet::new();
        let mut glo_keys: HashSet<(i32, i32)> = HashSet::new();

        for &(lat, lon, radius_m) in points {
            let dlat = radius_m / 111_320.0;
            let dlon = radius_m / (111_320.0 * lat.to_radians().cos().abs().max(0.1));

            // 1° cells the disc touches: the S3 bulk mirror for US cells,
            // GLO-30 for the rest (or for US too when both 3DEP sources are
            // disabled).
            {
                let kx0 = (lon - dlon).floor() as i32;
                let kx1 = (lon + dlon).floor() as i32;
                let ky0 = (lat - dlat).floor() as i32;
                let ky1 = (lat + dlat).floor() as i32;
                for kx in kx0..=kx1 {
                    for ky in ky0..=ky1 {
                        let nearest_lat = lat.clamp(ky as f64, (ky + 1) as f64);
                        let nearest_lon = lon.clamp(kx as f64, (kx + 1) as f64);
                        if haversine_distance_m(lat, lon, nearest_lat, nearest_lon) > radius_m {
                            continue;
                        }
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
            }

            // Fine-grained exportImage tiles over the same disc.
            if config.enable_3dep {
                let deg = us3dep::Us3depProvider::effective_tile_degrees(
                    config.three_dep_target_resolution_m,
                );
                let kx0 = ((lon - dlon) / deg).floor() as i32;
                let kx1 = ((lon + dlon) / deg).floor() as i32;
                let ky0 = ((lat - dlat) / deg).floor() as i32;
                let ky1 = ((lat + dlat) / deg).floor() as i32;
                for kx in kx0..=kx1 {
                    for ky in ky0..=ky1 {
                        let b = self.inner.us3dep.three_dep_bounds_for_key((kx, ky), config);
                        let nearest_lat = lat.clamp(b.south, b.north);
                        let nearest_lon = lon.clamp(b.west, b.east);
                        if haversine_distance_m(lat, lon, nearest_lat, nearest_lon) > radius_m {
                            continue;
                        }
                        let center_lat = (b.south + b.north) * 0.5;
                        let center_lon = (b.west + b.east) * 0.5;
                        if us3dep::Us3depProvider::is_probably_3dep_coverage(center_lat, center_lon)
                        {
                            dep_keys.insert((kx, ky));
                        }
                    }
                }
            }
        }

        CoverageTileKeys {
            bulk: bulk_keys,
            dep: dep_keys,
            gedtm: gedtm_keys,
            glo: glo_keys,
        }
    }

    /// How much decoded terrain a coverage run must hold at once, against the
    /// per-source cache budget it will be held in.
    ///
    /// Sizes are nominal per-tile figures rather than measurements: the point
    /// is to catch a request that cannot fit before it starts, not to predict
    /// bytes exactly.
    pub fn coverage_cache_estimate(
        &self,
        points: &[(f64, f64, f64)],
        coarse_obstruction: bool,
    ) -> CoverageCacheEstimate {
        let config = self.config_snapshot();
        let budget_bytes = if config.automatic_tile_cache() {
            crate::engine::decoded_memory::target_bytes().min(usize::MAX as u64) as usize
        } else {
            config.manual_cache_bytes()
        };
        let required_bytes = self.coverage_required_bytes(points, &config, coarse_obstruction);

        // Largest uniform radius that fits, found by bisection. Only meaningful
        // when the request is actually over budget.
        let fitted_radius_m = if required_bytes > budget_bytes {
            let mut low = 0.0f64;
            let mut high = points
                .iter()
                .map(|&(_, _, r)| r)
                .fold(0.0f64, f64::max)
                .max(0.0);
            // Clamp rather than assign: a node whose range is already below the
            // candidate must not be widened by "shrink to fit".
            let fits = |radius: f64, this: &Self| {
                let clamped: Vec<(f64, f64, f64)> = points
                    .iter()
                    .map(|&(lat, lon, r)| (lat, lon, r.min(radius)))
                    .collect();
                this.coverage_required_bytes(&clamped, &config, coarse_obstruction) <= budget_bytes
            };
            for _ in 0..24 {
                let mid = (low + high) * 0.5;
                if fits(mid, self) {
                    low = mid;
                } else {
                    high = mid;
                }
            }
            // `low` is the largest probed radius known to fit; zero means even
            // a single tile is bigger than the budget.
            if low > 0.0 { Some(low) } else { None }
        } else {
            None
        };

        CoverageCacheEstimate {
            required_bytes,
            budget_bytes,
            fitted_radius_m,
        }
    }

    /// Nominal size of the preferred terrain and any paired global surface.
    fn coverage_required_bytes(
        &self,
        points: &[(f64, f64, f64)],
        config: &TerrainManagerConfig,
        coarse_obstruction: bool,
    ) -> usize {
        let keys = self.coverage_tile_keys(points, config);
        let glo_tiles = if coarse_obstruction && config.enable_glo30 {
            keys.glo.union(&keys.gedtm).count()
        } else {
            keys.glo.len()
        };
        keys.bulk.len() * us3dep_s3::NOMINAL_TILE_DECODED_BYTES
            + keys.dep.len() * us3dep::nominal_tile_decoded_bytes()
            + keys.gedtm.len() * 4000 * 4000 * 4
            + glo_tiles * glo30::NOMINAL_TILE_DECODED_BYTES
    }
}
