use super::*;

impl TerrainManager {
    /// Prepare only the GLO tiles corresponding to actual GEDTM profile
    /// samples. A locally canceled caller drops its download ticket rather
    /// than waiting for a paused or slow transfer.
    pub(crate) fn prepare_coarse_obstruction_profile(
        &self,
        samples: &[ElevationSample],
        start: (f64, f64),
        end: (f64, f64),
        active: &dyn Fn() -> bool,
    ) {
        if is_main_thread() {
            return;
        }
        let config = self.config_snapshot();
        if !config.enable_gedtm30 || !config.enable_glo30 {
            return;
        }
        let mut keys = std::collections::BTreeSet::new();
        let denominator = samples.len().saturating_sub(1).max(1) as f64;
        for (index, sample) in samples.iter().enumerate() {
            if sample.source != ElevationSource::Gedtm30 {
                continue;
            }
            let fraction = index as f64 / denominator;
            let (lat, lon) = profile_point(start, end, fraction);
            if lat.is_finite() && lon.is_finite() {
                keys.insert((lon.floor() as i32, lat.floor() as i32));
            }
        }
        let policy = crate::engine::download_tracker::current_download_policy();
        let request_context = crate::engine::download_tracker::current_request_context();
        let generation = crate::engine::download_tracker::current_download_generation();
        for key in keys {
            if !active()
                || !crate::engine::download_tracker::current_task_active()
                || !crate::engine::download_tracker::is_cancel_generation_current(generation)
            {
                return;
            }
            if self.inner.glo30.load_tile_cached_worker(key).is_some() {
                continue;
            }
            if policy.cached_only {
                continue;
            }
            let provider = self.inner.glo30.fork_for_site_scan();
            let request_context = request_context.clone();
            let ticket = Arc::new(AtomicU64::new(1));
            let worker_ticket = ticket.clone();
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            if std::thread::Builder::new()
                .name("coarse-glo-prefetch".into())
                .spawn(move || {
                    let _context =
                        request_context.map(crate::engine::download_tracker::set_download_context);
                    crate::engine::download_tracker::with_download_policy(policy, || {
                        crate::engine::download_tracker::with_download_generation(
                            generation,
                            || {
                                crate::engine::download_tracker::with_task_cancellation(
                                    worker_ticket,
                                    || {
                                        let _ = provider.load_tile_by_key(key, true);
                                    },
                                );
                            },
                        );
                    });
                    let _ = sender.send(());
                })
                .is_err()
            {
                return;
            }
            loop {
                if !active()
                    || !crate::engine::download_tracker::current_task_active()
                    || !crate::engine::download_tracker::is_cancel_generation_current(generation)
                {
                    ticket.store(0, Ordering::Relaxed);
                    return;
                }
                match receiver.recv_timeout(Duration::from_millis(50)) {
                    Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        }
    }

    /// Worker-only estimate of global surface height above the exact terrain
    /// sample used by this calculation. Missing GLO data never means ocean here.
    pub(crate) fn coarse_obstruction_height(
        &self,
        lat: f64,
        lon: f64,
        ground: ElevationSample,
        allow_download: bool,
    ) -> Option<f64> {
        if is_main_thread() || ground.source != ElevationSource::Gedtm30 {
            return None;
        }
        let config = self.config_snapshot();
        if !config.enable_gedtm30 || !config.enable_glo30 {
            return None;
        }
        let key = (lon.floor() as i32, lat.floor() as i32);
        let surface = if allow_download {
            match self.inner.glo30.load_tile_by_key(key, true) {
                TileFetchResult::Ready(tile) => tile.sample(lat, lon),
                _ => None,
            }
        } else {
            self.inner.glo30.get_elevation_cached_worker(lat, lon)
        };
        coarse_obstruction::estimated_height(ground, surface, config.glo30_vertical_offset_m)
    }
}
