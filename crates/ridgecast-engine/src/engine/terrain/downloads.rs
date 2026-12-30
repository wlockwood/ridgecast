use super::*;

impl TerrainManager {
    /// Forget a failed tile and re-download it. Non-blocking: the work runs on
    /// a background thread.
    pub fn restart_download(&self, bounds: RasterBounds, download_type: &str) {
        let manager = self.clone();
        let download_type = download_type.to_string();
        std::thread::spawn(move || {
            crate::engine::download_tracker::with_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::Retry,
                || {
                    let center_lat = (bounds.south + bounds.north) * 0.5;
                    let center_lon = (bounds.west + bounds.east) * 0.5;
                    match download_type.as_str() {
                        "3DEP" => {
                            let config = manager.config_snapshot();
                            manager
                                .inner
                                .us3dep
                                .retry_tile_blocking_snapshot(center_lat, center_lon, &config);
                        }
                        "3DEP-10m" => manager
                            .inner
                            .us3dep_s3
                            .retry_tile_blocking(center_lat, center_lon),
                        "GEDTM-30" => {
                            manager.inner.gedtm30.forget_tile(bounds);
                            let _ = manager
                                .inner
                                .gedtm30
                                .get_elevation(center_lat, center_lon, true);
                        }
                        "GLO-30" => manager
                            .inner
                            .glo30
                            .retry_tile_blocking(center_lat, center_lon),
                        "SRTM" => {
                            let config = manager.config_snapshot();
                            manager
                                .inner
                                .legacy_hgt
                                .retry_tile_blocking(center_lat, center_lon, &config);
                        }
                        _ => {}
                    }
                },
            );
        });
    }

    /// Snapshot of every terrain tile this session knows about, for the map
    /// status overlay. Disabled sources are omitted.
    pub fn tile_statuses(&self) -> Vec<TerrainTileStatus> {
        let config = self.config_snapshot();
        let mut out = Vec::new();
        if config.enable_3dep {
            for (bounds, kind) in self.inner.us3dep.tile_statuses(&config) {
                out.push(TerrainTileStatus {
                    source: ElevationSource::Us3dep,
                    bounds,
                    kind,
                });
            }
        }
        if config.enable_3dep_s3_mirror {
            for (bounds, kind) in self.inner.us3dep_s3.tile_statuses() {
                out.push(TerrainTileStatus {
                    source: ElevationSource::Us3depS3,
                    bounds,
                    kind,
                });
            }
        }
        if config.enable_gedtm30 {
            for (bounds, kind) in self.inner.gedtm30.tile_statuses() {
                out.push(TerrainTileStatus {
                    source: ElevationSource::Gedtm30,
                    bounds,
                    kind,
                });
            }
        }
        if config.enable_glo30 {
            for (bounds, kind) in self.inner.glo30.tile_statuses() {
                out.push(TerrainTileStatus {
                    source: ElevationSource::Glo30,
                    bounds,
                    kind,
                });
            }
        }
        if config.enable_legacy_skadi_fallback {
            for (bounds, kind) in self.inner.legacy_hgt.tile_statuses() {
                out.push(TerrainTileStatus {
                    source: ElevationSource::LegacyHgt,
                    bounds,
                    kind,
                });
            }
        }
        out
    }

    /// Every terrain tile in the on-disk cache, including tiles from sources
    /// the user has since disabled. Walks the filesystem, so call it off the UI
    /// thread.
    pub fn cached_tiles(&self) -> Vec<inventory::CachedTile> {
        let config = self.config_snapshot();
        inventory::scan(
            &self.inner.cache_dir,
            &inventory::MirrorPreferences {
                us3dep_s3: &config.us3dep_s3_mirrors,
                glo30: &config.glo30_mirrors,
            },
        )
    }

    /// Deletes cached tile files and drops the decoded copies that back them,
    /// so a later sample re-downloads instead of serving data the user removed.
    ///
    /// Blocking; call off the UI thread. Errors are collected rather than
    /// aborting the batch: one undeletable file (Windows refuses to unlink a
    /// file another thread has open) must not strand the rest.
    pub fn delete_cached_tiles(&self, tiles: &[inventory::CachedTile]) -> TileDeletionReport {
        let config = self.config_snapshot();
        let mut report = TileDeletionReport::default();
        for tile in tiles {
            match inventory::delete_file(tile) {
                Ok(()) => {
                    report.deleted_files += 1;
                    report.freed_bytes += tile.file_bytes;
                    match tile.source {
                        ElevationSource::Us3dep => {
                            self.inner.us3dep.forget_tile(tile.bounds, &config);
                        }
                        ElevationSource::Us3depS3 => self.inner.us3dep_s3.forget_tile(tile.bounds),
                        ElevationSource::Gedtm30 => self.inner.gedtm30.forget_tile(tile.bounds),
                        ElevationSource::Glo30 => self.inner.glo30.forget_tile(tile.bounds),
                        ElevationSource::LegacyHgt => {
                            self.inner.legacy_hgt.forget_tile(tile.bounds);
                        }
                        ElevationSource::LocalDem | ElevationSource::Fallback => {}
                    }
                }
                Err(error) => report.errors.push(error),
            }
        }
        if report.deleted_files != 0 {
            self.inner
                .scene_deletion_revision
                .fetch_add(1, Ordering::Release);
            fetcher::wake_scenes();
        }
        report
    }

    pub fn scene_deletion_revision(&self) -> u64 {
        self.inner.scene_deletion_revision.load(Ordering::Acquire)
    }

    /// Monotonic counter that advances when a provider publishes usable data,
    /// confirms a tile has no data, or clears cached content. UI consumers
    /// (color overlays, link evaluations) compare this across frames to know
    /// when higher-detail data has arrived and a refresh is worthwhile.
    pub fn terrain_data_version(&self) -> u64 {
        self.inner.local.revision()
            + self.inner.us3dep.ready_generation()
            + self.inner.us3dep_s3.ready_generation()
            + self.inner.gedtm30.ready_generation()
            + self.inner.glo30.ready_generation()
            + self.inner.legacy_hgt.ready_generation()
    }

    /// Resume work paused by the user. Source cooldowns retain their deadlines.
    pub fn resume_downloads(&self) {
        if !self.config_snapshot().downloads_offline {
            crate::engine::download_tracker::resume_all();
        }
    }

    pub fn pause_downloads(&self) {
        crate::engine::download_tracker::pause_all();
    }

    pub fn cancel_downloads(&self) {
        crate::engine::download_tracker::cancel_all();
    }

    /// Flips offline mode in the stored config and the process-wide download state.
    /// Like `update_config`, it is serialized with other updates and bumps the configuration
    /// revision (odd while changing, even once settled), so caches keyed on the revision do not
    /// keep results computed under the other offline setting.
    pub fn set_downloads_offline(&self, offline: bool) {
        let _update = self
            .inner
            .configuration_update
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.inner
            .configuration_revision
            .fetch_add(1, Ordering::AcqRel);
        Arc::make_mut(&mut self.inner.config.write().unwrap()).downloads_offline = offline;
        crate::engine::download_tracker::set_offline(offline);
        self.inner
            .configuration_revision
            .fetch_add(1, Ordering::Release);
    }

    pub fn download_control_state(&self) -> crate::engine::download_tracker::DownloadControlState {
        crate::engine::download_tracker::control_state()
    }

    /// Ensure every terrain tile within the given coverage discs is cached on
    /// disk, downloading missing ones in the background.
    ///
    /// `points` are (lat, lon, radius_m) discs — typically one per node. Cheap
    /// to call repeatedly: it no-ops unless the disc set changed, a cooldown
    /// has elapsed, and no pass is already running.
    pub fn prefetch_coverage_tiles(&self, points: &[(f64, f64, f64)]) {
        if points.is_empty() {
            return;
        }
        if self.download_control_state()
            == crate::engine::download_tracker::DownloadControlState::Offline
        {
            return;
        }
        let config = self.config_snapshot();
        if !config.enable_3dep
            && !config.enable_3dep_s3_mirror
            && !config.enable_gedtm30
            && !config.enable_glo30
        {
            return;
        }

        // Signature over the (order-independent) disc set and the config knobs
        // that change which files a disc maps to.
        let signature = {
            use std::hash::{Hash, Hasher};
            let mut bits: Vec<(u64, u64, u64)> = points
                .iter()
                .map(|(lat, lon, r)| (lat.to_bits(), lon.to_bits(), r.to_bits()))
                .collect();
            bits.sort_unstable();
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            bits.hash(&mut hasher);
            config.enable_3dep.hash(&mut hasher);
            config.enable_3dep_s3_mirror.hash(&mut hasher);
            config.enable_gedtm30.hash(&mut hasher);
            config.enable_glo30.hash(&mut hasher);
            // Target resolution also determines the derived tile grid.
            config
                .three_dep_target_resolution_m
                .to_bits()
                .hash(&mut hasher);
            hasher.finish()
        };

        use std::sync::atomic::Ordering;
        let prefetch = &self.inner.prefetch;
        if prefetch.active.swap(true, Ordering::SeqCst) {
            return; // a pass is already running
        }
        let accepted = {
            let mut last = prefetch.last_run.lock().unwrap();
            let now = std::time::Instant::now();
            let changed = last.0 != signature;
            let cooled = last
                .1
                .is_none_or(|t| now.duration_since(t) >= PREFETCH_MIN_INTERVAL);
            if changed && cooled {
                *last = (signature, Some(now));
                true
            } else {
                false
            }
        };
        if !accepted {
            prefetch.active.store(false, Ordering::SeqCst);
            return;
        }

        prefetch.done.store(0, Ordering::Relaxed);
        prefetch.total.store(0, Ordering::Relaxed);

        let manager = self.clone();
        let points = points.to_vec();
        let cancel_generation = crate::engine::download_tracker::cancel_all_generation();
        std::thread::spawn(move || {
            manager.run_prefetch(&points, &config, cancel_generation);
            manager.inner.prefetch.active.store(false, Ordering::SeqCst);
        });
    }

    /// `(tiles_done, tiles_total)` while a prefetch pass is downloading, else
    /// `None`.
    pub fn prefetch_progress(&self) -> Option<(usize, usize)> {
        use std::sync::atomic::Ordering;
        let prefetch = &self.inner.prefetch;
        if !prefetch.active.load(Ordering::Relaxed) {
            return None;
        }
        let total = prefetch.total.load(Ordering::Relaxed);
        if total == 0 {
            return None; // still enumerating, or nothing to download
        }
        Some((prefetch.done.load(Ordering::Relaxed), total))
    }
}
