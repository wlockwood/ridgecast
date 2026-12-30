use super::*;

impl TerrainManager {
    /// Cache-only exact minimum bare-earth elevation inside `bounds` (zero downloads or full
    /// tile decodes). Returns `None` if any active higher-priority source lacks complete coverage
    /// or has NoData holes in `bounds`.
    #[cfg(test)]
    pub(crate) fn cached_min_elevation_in_bounds(&self, bounds: RasterBounds) -> Option<f64> {
        if !bounds.west.is_finite()
            || !bounds.east.is_finite()
            || !bounds.south.is_finite()
            || !bounds.north.is_finite()
            || !(bounds.width_degrees() > 0.0 && bounds.width_degrees() <= 10.0)
            || !(bounds.height_degrees() > 0.0 && bounds.height_degrees() <= 10.0)
            || bounds.south < -75.0
            || bounds.north > 75.0
            || bounds.west < -180.0
            || bounds.east > 180.0
        {
            return None;
        }
        let config = self.config_snapshot();
        if config.local_dem_first {
            let mut local_min = f64::INFINITY;
            let mut any_intersecting = false;
            for s in config.local_dem_sources.iter().filter(|s| {
                s.enabled
                    && s.role == crate::engine::local_raster::RasterRole::BareEarthDem
                    && s.bounds.intersects_bounds(bounds)
            }) {
                any_intersecting = true;
                let raster = self.inner.local.get(s)?;
                if raster.tile.bounds.contains_bounds(bounds) {
                    let z = raster.tile.complete_min_elevation_in_bounds(bounds)?;
                    let adjusted = z - raster.source.vertical_offset_m + s.vertical_offset_m;
                    return adjusted.is_finite().then(|| local_min.min(adjusted));
                }
                let sub = RasterBounds {
                    west: bounds.west.max(raster.tile.bounds.west),
                    east: bounds.east.min(raster.tile.bounds.east),
                    south: bounds.south.max(raster.tile.bounds.south),
                    north: bounds.north.min(raster.tile.bounds.north),
                };
                if sub.width_degrees() > 0.0 && sub.height_degrees() > 0.0 {
                    let z = raster.tile.complete_min_elevation_in_bounds(sub)?;
                    let adjusted = z - raster.source.vertical_offset_m + s.vertical_offset_m;
                    local_min = local_min.min(adjusted);
                }
            }
            if any_intersecting {
                // Partial local DEM intersection without a full-covering local DEM cannot
                // certify the remainder without also checking its fallback cleanly.
                return None;
            }
        }

        let x0 = bounds.west.floor() as i32;
        let x1 = (bounds.east - 1e-12).floor().max(bounds.west.floor()) as i32;
        let y0 = bounds.south.floor() as i32;
        let y1 = (bounds.north - 1e-12).floor().max(bounds.south.floor()) as i32;
        if (x1 - x0 + 1) > 11 || (y1 - y0 + 1) > 11 {
            return None;
        }

        let all_in_3dep = (x0..=x1).all(|x| {
            (y0..=y1).all(|y| {
                let wf = f64::from(x);
                let ef = f64::from(x + 1);
                let sf = f64::from(y);
                let nf = f64::from(y + 1);
                us3dep::Us3depProvider::is_probably_3dep_coverage(sf, wf)
                    && us3dep::Us3depProvider::is_probably_3dep_coverage(sf, ef)
                    && us3dep::Us3depProvider::is_probably_3dep_coverage(nf, wf)
                    && us3dep::Us3depProvider::is_probably_3dep_coverage(nf, ef)
            })
        });

        if config.enable_3dep_s3_mirror && all_in_3dep {
            let mut min_z = f64::INFINITY;
            for x in x0..=x1 {
                for y in y0..=y1 {
                    let z = self.inner.us3dep_s3.cached_tile_exact_min((x, y))?;
                    min_z = min_z.min(z);
                }
            }
            if min_z.is_finite() {
                let mut floor = min_z + config.three_dep_vertical_offset_m;
                if config.enable_3dep {
                    floor -= 15.0;
                }
                return floor.is_finite().then_some(floor);
            }
            return None;
        }

        if !config.enable_3dep && !config.enable_3dep_s3_mirror {
            if config.enable_gedtm30 {
                let mut min_z = f64::INFINITY;
                for x in x0..=x1 {
                    for y in y0..=y1 {
                        let tile = self.inner.gedtm30.resident_tile((x, y))?;
                        let sub = RasterBounds {
                            west: bounds.west.max(f64::from(x)),
                            east: bounds.east.min(f64::from(x + 1)),
                            south: bounds.south.max(f64::from(y)),
                            north: bounds.north.min(f64::from(y + 1)),
                        };
                        min_z = min_z.min(tile.complete_min_elevation_in_bounds(sub)?);
                    }
                }
                let floor = min_z + config.gedtm30_vertical_offset_m;
                return floor.is_finite().then_some(floor);
            }
            if config.enable_glo30 {
                let mut min_z = f64::INFINITY;
                for x in x0..=x1 {
                    for y in y0..=y1 {
                        let tile = self.inner.glo30.resident_tile((x, y))?;
                        let sub = RasterBounds {
                            west: bounds.west.max(f64::from(x)),
                            east: bounds.east.min(f64::from(x + 1)),
                            south: bounds.south.max(f64::from(y)),
                            north: bounds.north.min(f64::from(y + 1)),
                        };
                        min_z = min_z.min(tile.complete_min_elevation_in_bounds(sub)?);
                    }
                }
                let floor = min_z + config.glo30_vertical_offset_m;
                return floor.is_finite().then_some(floor);
            }
        }
        None
    }

    /// Creates a run-scoped, cache-only index of coarse exact-minimum grids for
    /// O(1) corridor-floor and mid-path lower-bound queries.
    pub(crate) fn cached_min_elevation_index(&self) -> CachedMinElevationIndex<'_> {
        const LOCAL_MIN_GRID_SIDE: usize = 64;
        let config = self.config_snapshot();
        let local_grids = config
            .local_dem_sources
            .iter()
            .filter(|s| {
                s.enabled && s.role == crate::engine::local_raster::RasterRole::BareEarthDem
            })
            .map(|s| {
                let grid = self.inner.local.get(s).and_then(|raster| {
                    let grid =
                        MinElevationGrid::from_dense_tile(&raster.tile, LOCAL_MIN_GRID_SIDE)?;
                    let offset = s.vertical_offset_m - raster.source.vertical_offset_m;
                    offset.is_finite().then(|| (offset, Arc::new(grid)))
                });
                (s.bounds, grid)
            })
            .collect();
        CachedMinElevationIndex {
            terrain: self,
            config,
            local_grids,
            tile_grids: std::sync::RwLock::new(std::collections::HashMap::new()),
        }
    }

    /// Elevation from the first enabled bare-earth local raster covering the point.
    /// The raster's own vertical offset is removed and the user's configured one
    /// applied, so editing the offset takes effect without reloading.
    pub(super) fn local_elevation(
        &self,
        lat: f64,
        lon: f64,
        config: &TerrainManagerConfig,
    ) -> Option<f64> {
        config
            .local_dem_sources
            .iter()
            .filter(|s| {
                s.enabled && s.role == crate::engine::local_raster::RasterRole::BareEarthDem
            })
            .find_map(|s| {
                let raster = self.inner.local.get(s)?;
                raster
                    .elevation(lat, lon)
                    .map(|z| z - raster.source.vertical_offset_m + s.vertical_offset_m)
            })
    }
    pub fn import_legacy_bil(&self, bil_path: &PathBuf) -> bool {
        self.inner.legacy_hgt.import_legacy_bil(bil_path)
    }

    /// Worker disk/cache inspection with downloads forbidden, independent of global online state.
    /// Same source order as the blocking cascade, but local rasters are tried last when
    /// `local_dem_first` is off, and unfound points yield the fallback elevation.
    pub fn get_elevation_sample_cached_worker(&self, lat: f64, lon: f64) -> ElevationSample {
        self.cached_worker_sampler().sample(lat, lon)
    }

    pub(crate) fn cached_worker_sampler(&self) -> CachedWorkerTerrainSampler<'_> {
        CachedWorkerTerrainSampler {
            terrain: self,
            configuration_revision: self.configuration_revision(),
            config: self.config_snapshot(),
            us3dep: None,
            us3dep_s3: None,
            gedtm30: None,
            glo30: None,
        }
    }
    /// Elevation through the full source cascade, downloading inline if needed. Blocks
    /// on a worker; on the registered main thread it degrades to cache-only. Always
    /// returns a sample: the configured fallback elevation when nothing answers.
    pub fn get_elevation_sample_blocking(&self, lat: f64, lon: f64) -> ElevationSample {
        self.get_elevation_sample_impl(lat, lon, true)
    }

    // Only the blocking variant remains: calculations download inline, the
    // prefetcher downloads in the background, and map rendering uses the
    // cache-only path. There is deliberately no non-blocking cascade that
    // spawns downloads for arbitrary display queries — that would let the
    // visible viewport, rather than node coverage, drive downloads.
    fn get_elevation_sample_impl(
        &self,
        lat: f64,
        lon: f64,
        allow_blocking_download: bool,
    ) -> ElevationSample {
        let config = self.config_snapshot();
        // Registered rasters are warmed by restore_local_sources on a cancelable
        // worker. A missing/corrupt copy must fall through here, rather than be
        // decoded repeatedly for every profile point or Rayon coverage probe.
        if config.local_dem_first
            && let Some(z) = self.local_elevation(lat, lon, &config)
        {
            return ElevationSample {
                elevation_m: z,
                source: ElevationSource::LocalDem,
            };
        }

        let in_3dep_coverage = us3dep::Us3depProvider::is_probably_3dep_coverage(lat, lon);

        // May the S3 mirror start a (~400 MB) download for this point? Only
        // when the primary source can't produce data — never while the
        // primary is merely still downloading its own (much smaller) tile.
        let mut mirror_may_download = !config.enable_3dep;

        if config.enable_3dep && in_3dep_coverage {
            match self.inner.us3dep.load_tile_for_point_snapshot(
                lat,
                lon,
                &config,
                allow_blocking_download,
            ) {
                TileFetchResult::Ready(tile) => {
                    if let Some(z) = tile.sample(lat, lon) {
                        return ElevationSample {
                            elevation_m: z + config.three_dep_vertical_offset_m,
                            source: ElevationSource::Us3dep,
                        };
                    }
                    // NoData hole at a coverage edge.
                    mirror_may_download = true;
                }
                TileFetchResult::NoData | TileFetchResult::Failed => {
                    mirror_may_download = true;
                }
                TileFetchResult::Pending => {}
            }
        }

        if config.enable_3dep_s3_mirror && in_3dep_coverage {
            let z = if mirror_may_download {
                self.inner
                    .us3dep_s3
                    .get_elevation(lat, lon, allow_blocking_download)
            } else {
                self.inner.us3dep_s3.get_elevation_cached(lat, lon)
            };
            if let Some(z) = z {
                return ElevationSample {
                    elevation_m: z + config.three_dep_vertical_offset_m,
                    source: ElevationSource::Us3depS3,
                };
            }
        }

        if config.enable_gedtm30
            && let Some(z) = self
                .inner
                .gedtm30
                .get_elevation(lat, lon, allow_blocking_download)
        {
            return ElevationSample {
                elevation_m: z + config.gedtm30_vertical_offset_m,
                source: ElevationSource::Gedtm30,
            };
        }
        if config.enable_glo30
            && let Some(z) =
                self.inner
                    .glo30
                    .get_elevation(lat, lon, &config, allow_blocking_download)
        {
            return ElevationSample {
                elevation_m: z + config.glo30_vertical_offset_m,
                source: ElevationSource::Glo30,
            };
        }

        if config.enable_legacy_skadi_fallback
            && let Some(z) =
                self.inner
                    .legacy_hgt
                    .get_elevation(lat, lon, &config, allow_blocking_download)
        {
            return ElevationSample {
                elevation_m: z,
                source: ElevationSource::LegacyHgt,
            };
        }

        if let Some(z) = self.local_elevation(lat, lon, &config) {
            return ElevationSample {
                elevation_m: z,
                source: ElevationSource::LocalDem,
            };
        }
        ElevationSample {
            elevation_m: config.fallback_elevation_m,
            source: ElevationSource::Fallback,
        }
    }

    /// Metres only; see `get_elevation_sample_blocking`.
    pub fn get_elevation_blocking(&self, lat: f64, lon: f64) -> f64 {
        self.get_elevation_sample_blocking(lat, lon).elevation_m
    }

    /// Elevation from locally available data only — RAM or on-disk tiles,
    /// never a network download. This is what map rendering (the SRTM overlay,
    /// hover readouts, node labels) uses so that panning/zooming never queues
    /// downloads for the visible area: terrain downloads are driven solely by
    /// the coverage prefetcher and explicit calculations. Missing areas read
    /// as the fallback elevation until the prefetcher fills them in.
    pub fn get_elevation_cached_only(&self, lat: f64, lon: f64) -> f64 {
        self.get_elevation_sample_cached_only(lat, lon).elevation_m
    }

    pub fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn has_elevation_sources(&self) -> bool {
        let config = self.config_snapshot();
        config.enable_3dep
            || config.enable_3dep_s3_mirror
            || config.enable_gedtm30
            || config.enable_glo30
            || config.enable_legacy_skadi_fallback
            || config.local_dem_sources.iter().any(|source| {
                source.enabled
                    && source.role == crate::engine::local_raster::RasterRole::BareEarthDem
            })
    }

    pub fn get_elevation_sample_cached_only(&self, lat: f64, lon: f64) -> ElevationSample {
        let config = self.config_snapshot();
        self.get_elevation_cached_with(lat, lon, &config, None, || {
            self.local_elevation(lat, lon, &config)
        })
    }

    /// Capture on a rendering worker, once per tile. The renderer must cancel this
    /// job when source/configuration revisions change before publishing its pixels.
    #[cfg(any(test, feature = "test-support"))]
    pub fn cached_sampler(&self) -> CachedTerrainSampler<'_> {
        self.cached_sampler_for_pixels(0.0)
    }

    /// Capture a sampler for a render whose pixels are `pixel_metres` across. Coarse
    /// renders read ~100 m overviews of 10 m tiles instead of decoding them: the overlay
    /// would otherwise hold tens of GiB of 10 m terrain, and wait for it, to draw a regional
    /// view.
    pub fn cached_sampler_for_pixels(&self, pixel_metres: f64) -> CachedTerrainSampler<'_> {
        let config = self.config_snapshot();
        let local = config
            .local_dem_sources
            .iter()
            .filter(|s| {
                s.enabled && s.role == crate::engine::local_raster::RasterRole::BareEarthDem
            })
            .filter_map(|s| {
                let raster = self.inner.local.get(s)?;
                Some((raster, s.vertical_offset_m))
            })
            .collect();
        CachedTerrainSampler {
            manager: self,
            config,
            local,
            overview: (pixel_metres >= OVERVIEW_MIN_PIXEL_METRES).then(OverviewCursor::default),
        }
    }

    pub(super) fn get_elevation_cached_with(
        &self,
        lat: f64,
        lon: f64,
        config: &Arc<TerrainManagerConfig>,
        overview: Option<&OverviewCursor>,
        local_elevation: impl Fn() -> Option<f64>,
    ) -> ElevationSample {
        let sample = |elevation_m, source| ElevationSample {
            elevation_m,
            source,
        };
        if config.local_dem_first
            && let Some(z) = local_elevation()
        {
            return sample(z, ElevationSource::LocalDem);
        }

        let in_3dep_coverage = us3dep::Us3depProvider::is_probably_3dep_coverage(lat, lon);

        // Coarse renders prefer the 10 m source's overview. While it is being built, or where
        // it has no data, the chain below still runs but skips the full-resolution decode,
        // which would defeat the point.
        let mut overview_covers_tile = false;
        if let Some(cursor) = overview
            && config.enable_3dep_s3_mirror
            && in_3dep_coverage
        {
            let key = (lon.floor() as i32, lat.floor() as i32);
            let mut last = cursor.last.borrow_mut();
            if last.as_ref().is_none_or(|(cached, _)| *cached != key) {
                *last = Some((key, self.inner.us3dep_s3.overview(key)));
            }
            match last.as_ref().map(|(_, lookup)| lookup) {
                Some(overview::OverviewLookup::Ready(tile)) => {
                    overview_covers_tile = true;
                    if let Some(z) = tile.sample(lat, lon) {
                        return sample(
                            z + config.three_dep_vertical_offset_m,
                            ElevationSource::Us3depS3,
                        );
                    }
                }
                Some(overview::OverviewLookup::Pending) => overview_covers_tile = true,
                _ => {}
            }
        }

        if config.enable_3dep
            && in_3dep_coverage
            && let Some(z) = self
                .inner
                .us3dep
                .get_elevation_cached_snapshot(lat, lon, config)
        {
            return sample(
                z + config.three_dep_vertical_offset_m,
                ElevationSource::Us3dep,
            );
        }
        if config.enable_3dep_s3_mirror
            && in_3dep_coverage
            && !overview_covers_tile
            && let Some(z) = self.inner.us3dep_s3.get_elevation_cached(lat, lon)
        {
            return sample(
                z + config.three_dep_vertical_offset_m,
                ElevationSource::Us3depS3,
            );
        }
        if config.enable_gedtm30
            && let Some(z) = self.inner.gedtm30.get_elevation_cached(lat, lon)
        {
            return sample(
                z + config.gedtm30_vertical_offset_m,
                ElevationSource::Gedtm30,
            );
        }
        if config.enable_glo30
            && let Some(z) = self.inner.glo30.get_elevation_cached(lat, lon, config)
        {
            return sample(z + config.glo30_vertical_offset_m, ElevationSource::Glo30);
        }
        if config.enable_legacy_skadi_fallback
            && let Some(z) = self.inner.legacy_hgt.get_elevation_cached(lat, lon)
        {
            return sample(z, ElevationSource::LegacyHgt);
        }
        if let Some(z) = local_elevation() {
            return sample(z, ElevationSource::LocalDem);
        }
        sample(config.fallback_elevation_m, ElevationSource::Fallback)
    }
}
