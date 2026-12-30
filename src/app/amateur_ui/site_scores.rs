#[cfg(test)]
use super::render_tests;
use super::{AmateurUiState, HamColorMode, HamEvent};
use crate::app::RidgeCastApp;
use eframe::egui;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Cap on cached Site Finder scores; past it the cache keeps only on-screen locations.
pub(super) const MAX_SITE_SCORE_CACHE_ENTRIES: usize = 20_000;
/// Locations handed to one scoring worker, so a stale view abandons work quickly.
const MAX_SITE_SCORE_BATCH_SIZE: usize = 16;
/// Concurrent scoring batches; also the number of two-thread rayon pools built.
pub(super) const MAX_SITE_SCORE_WORKERS: usize = 2;

/// Returns one of the dedicated scoring pools, round-robin, or `None` if none could be built.
///
/// Separate small pools keep scoring from starving the global rayon pool that propagation uses.
fn ham_site_score_pool() -> Option<Arc<rayon::ThreadPool>> {
    static POOLS: std::sync::OnceLock<Vec<Arc<rayon::ThreadPool>>> = std::sync::OnceLock::new();
    static NEXT_POOL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let pools = POOLS.get_or_init(|| {
        (0..MAX_SITE_SCORE_WORKERS)
            .filter_map(|pool_index| {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(2)
                    .thread_name(move |thread_index| {
                        format!("ham-site-score-{pool_index}-{thread_index}")
                    })
                    .build()
                    .ok()
                    .map(Arc::new)
            })
            .collect()
    });
    if pools.is_empty() {
        None
    } else {
        let index = NEXT_POOL.fetch_add(1, Ordering::Relaxed) % pools.len();
        Some(pools[index].clone())
    }
}

/// Picks up to `MAX_SITE_SCORE_BATCH_SIZE` desired locations that are not cached, in flight, or
/// already failed. Locations are keyed by the bit patterns of their (lat, lon) so floats hash exactly.
pub(super) fn next_site_score_batch(
    desired: &[(f64, f64)],
    cache: &HashMap<(u64, u64), crate::engine::site_finder::SiteScoreBreakdown>,
    pending: &std::collections::HashSet<(u64, u64)>,
    failed: &std::collections::HashSet<(u64, u64)>,
) -> Vec<(f64, f64)> {
    desired
        .iter()
        .copied()
        .filter(|(lat, lon)| {
            #[cfg(test)]
            render_tests::record_score_visit();
            let location = (lat.to_bits(), lon.to_bits());
            !cache.contains_key(&location)
                && !pending.contains(&location)
                && !failed.contains(&location)
        })
        .take(MAX_SITE_SCORE_BATCH_SIZE)
        .collect()
}

impl AmateurUiState {
    /// Starts a new scoring revision when the scoring context or the on-screen view changed, and
    /// does nothing otherwise. A changed context also drops every cached score; a changed view
    /// only forgets pending and failed locations. Bumping the generation cancels running workers.
    pub(super) fn prepare_site_score_request(
        &mut self,
        context_key: crate::app::amateur_render::ScoreContext,
        view: Option<(
            crate::app::amateur_render::ViewKey,
            Arc<crate::app::amateur_render::View>,
        )>,
    ) {
        let context_changed = self.site_score_context_key.as_ref().is_none_or(|previous| {
            !previous.same_settings(&context_key)
                || (self.site_score_workers_in_flight == 0 && previous.data != context_key.data)
        });
        // Solves read live managers and can themselves load/evict decoded tiles.
        // Their completion acknowledges those revisions before publishing scores.
        // Idle data changes invalidate; authored settings/identity changes always
        // cancel immediately. Concurrent external loads during a solve are part
        // of that same live-source interval, not an immutable source snapshot.
        let view_key = view.as_ref().map(|(key, _)| key.clone());
        let view_changed = self.site_score_view_key != view_key;
        if !context_changed && !view_changed {
            return;
        }
        if context_changed {
            self.site_score_context_key = Some(context_key);
            self.site_score_cache.clear();
        }
        self.site_score_view_key = view_key;
        self.site_score_view = view.map(|(_, view)| view);
        self.site_score_pending.clear();
        self.site_score_failed.clear();
        self.site_score_revision = self.site_score_revision.wrapping_add(1);
        self.site_score_work_revision = self.site_score_work_revision.wrapping_add(1);
        self.site_score_generation
            .store(self.site_score_revision, Ordering::Release);
    }

    /// Abandons the current scoring view (e.g. Site Finder scoring turned off) and cancels workers.
    pub(super) fn cancel_site_score_request(&mut self) {
        if self.site_score_view_key.is_none() && self.site_score_view.is_none() {
            return;
        }
        self.site_score_view = None;
        self.site_score_view_key = None;
        self.site_score_pending.clear();
        self.site_score_failed.clear();
        self.site_score_revision = self.site_score_revision.wrapping_add(1);
        self.site_score_work_revision = self.site_score_work_revision.wrapping_add(1);
        self.site_score_generation
            .store(self.site_score_revision, Ordering::Release);
    }

    /// Reserves the next batch of unscored locations for a worker, or `None` when workers are
    /// saturated, nothing is left, or nothing changed since the last empty attempt.
    ///
    /// Returns the revision the results must carry so stale replies can be ignored.
    pub(super) fn begin_site_score_batch(&mut self) -> Option<(u64, Vec<(f64, f64)>)> {
        if self.site_score_workers_in_flight >= MAX_SITE_SCORE_WORKERS
            || self.site_score_attempt == Some(self.site_score_work_revision)
        {
            return None;
        }
        self.site_score_attempt = Some(self.site_score_work_revision);
        let view = self.site_score_view.as_ref()?;
        let batch = next_site_score_batch(
            &view.desired,
            &self.site_score_cache,
            &self.site_score_pending,
            &self.site_score_failed,
        );
        if batch.is_empty() {
            return None;
        }
        self.site_score_pending.extend(
            batch
                .iter()
                .map(|(lat, lon)| (lat.to_bits(), lon.to_bits())),
        );
        self.site_score_workers_in_flight += 1;
        self.site_score_work_revision = self.site_score_work_revision.wrapping_add(1);
        Some((self.site_score_revision, batch))
    }

    pub(crate) fn failed_site_scores(&self) -> &std::collections::HashSet<(u64, u64)> {
        &self.site_score_failed
    }
}

impl RidgeCastApp {
    /// Starts at most one more Site Finder scoring batch for the visible hams when the color mode
    /// is `SiteFinderScore`; otherwise cancels any scoring. Called each frame on the UI thread.
    ///
    /// The batch itself runs on a worker using a dedicated rayon pool, and its results come back as
    /// `HamEvent`s tagged with the scoring revision. Scoring is also held off while the viewport
    /// query is moving or the coverage the score filters on is still being computed.
    pub(crate) fn maybe_start_visible_ham_site_scores(
        &mut self,
        view: Option<(
            crate::app::amateur_render::ViewKey,
            Arc<crate::app::amateur_render::View>,
        )>,
        ctx: egui::Context,
    ) {
        if !self.amateur.show_overlay
            || self.amateur.color_mode != HamColorMode::SiteFinderScore
            || self.amateur.query_in_flight
            || self.amateur.pending_query.is_some()
            || (self.site_finder_coverage_cutoff().is_some()
                && self.coverage_run.is_calculating_coverage)
        {
            self.amateur.cancel_site_score_request();
            return;
        }

        let reads_land_cover = crate::app::amateur_render::score_reads_land_cover(
            self.site_settings.use_land_cover,
            self.site_settings.sample_mode,
        );
        let context = crate::app::amateur_render::ScoreContext::new(
            [
                self.coverage_settings.range_m.to_bits(),
                self.mesh.frequency_mhz.to_bits(),
                self.mesh.config.snr_color_good.to_bits(),
                self.mesh.config.snr_color_fair.to_bits(),
                self.mesh.config.snr_color_marginal.to_bits(),
                self.site_scan.resolution_m.to_bits(),
                self.network_document.epoch,
                u64::from(self.site_settings.use_land_cover),
            ],
            self.site_finder_coverage_cutoff().map(|cutoff| {
                (
                    cutoff.to_bits(),
                    self.coverage_display.filter_points.len(),
                    self.coverage_display.filter_revision,
                    self.coverage_settings.hex_resolution_m.to_bits(),
                )
            }),
            &self.terrain_manager,
            reads_land_cover
                .then_some((&self.land_cover_manager, self.amateur.land_cover_revision)),
            self.site_settings.sample_mode,
        );
        // The terrain configuration revision is odd while settings are being swapped in, so
        // a snapshot taken now could mix old and new sampling. Retry shortly.
        if !context.terrain_revision.is_multiple_of(2) {
            self.amateur.cancel_site_score_request();
            ctx.request_repaint_after(Duration::from_millis(25));
            return;
        }
        self.amateur.prepare_site_score_request(context, view);

        let Some((revision, batch)) = self.amateur.begin_site_score_batch() else {
            return;
        };

        let terrain = self.terrain_manager.clone();
        let land_cover = self.land_cover_manager.clone();
        let source_terrain = terrain.clone();
        let source_land_cover = reads_land_cover.then(|| land_cover.clone());
        let mut land_cover_config = self.land_cover_config.clone();
        land_cover_config.enabled = true;
        let use_land_cover = self.site_settings.use_land_cover;
        let sample_mode = self.site_settings.sample_mode;
        let score_resolution_m = self.site_scan.resolution_m;
        let gpu = self.gpu_engine.clone();
        let range_m = self.coverage_settings.range_m;
        let frequency_mhz = self.mesh.frequency_mhz;
        let snr_good = self.mesh.config.snr_color_good;
        let snr_fair = self.mesh.config.snr_color_fair;
        let snr_marginal = self.mesh.config.snr_color_marginal;
        let tx = self.amateur.event_tx.clone();
        let generation = self.amateur.site_score_generation.clone();
        // Only clones the (potentially very large) coverage snapshot when the
        // filter will consume it. Holding an Arc clone forces Arc::make_mut in
        // the streaming coverage receiver to copy the entire accumulated point
        // set for every chunk, so the scan worker drops it after binning.
        let existing_coverage = self.site_finder_existing_coverage();
        let batch_locations = batch
            .iter()
            .map(|(lat, lon)| (lat.to_bits(), lon.to_bits()))
            .collect::<Vec<_>>();
        let batch_bounds = batch.iter().fold(
            (
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ),
            |(min_lon, min_lat, max_lon, max_lat), (lat, lon)| {
                (
                    min_lon.min(*lon),
                    min_lat.min(*lat),
                    max_lon.max(*lon),
                    max_lat.max(*lat),
                )
            },
        );
        std::thread::spawn(move || {
            let (site_tx, site_rx) = std::sync::mpsc::channel();
            crate::engine::site_finder::run_site_finder(
                batch_bounds,
                Some(batch),
                score_resolution_m,
                range_m,
                frequency_mhz,
                snr_good,
                snr_fair,
                snr_marginal,
                terrain,
                gpu,
                site_tx,
                generation.clone(),
                revision,
                existing_coverage,
                land_cover,
                land_cover_config,
                use_land_cover,
                sample_mode,
                None,
                None,
                crate::engine::site_finder::DEFAULT_WATER_WEIGHT,
                crate::engine::site_finder::DEFAULT_COASTLINE_ATTENUATION,
                crate::engine::site_finder::DEFAULT_COASTLINE_FALLOFF_M,
                crate::app::repaint_wake(&ctx),
                ham_site_score_pool(),
                Default::default(),
                crate::engine::propagation::settings(),
                None,
                None,
            );

            let mut completed = None;
            while let Ok(update) = site_rx.recv() {
                if update.is_finished {
                    completed = Some(update.results);
                    break;
                }
            }
            let failed = completed.is_none();
            if generation.load(Ordering::Acquire) == revision {
                let _ = tx.send(HamEvent::SiteScoreData {
                    revision,
                    data: crate::app::amateur_render::ScoreDataRevision::capture(
                        &source_terrain,
                        source_land_cover.as_deref(),
                    ),
                });
                for result in completed.into_iter().flatten() {
                    let _ = tx.send(HamEvent::SiteScore {
                        revision,
                        location: (result.lat.to_bits(), result.lon.to_bits()),
                        score: crate::engine::site_finder::SiteScoreBreakdown {
                            score: result.score,
                            count_good: result.count_good as i32,
                            count_fair: result.count_fair as i32,
                            count_marg: result.count_marg as i32,
                            count_none: result.count_none as i32,
                            ..Default::default()
                        },
                    });
                }
            }
            let _ = tx.send(HamEvent::SiteScoreBatchFinished {
                revision,
                locations: batch_locations,
                failed: failed && generation.load(Ordering::Acquire) == revision,
            });
            ctx.request_repaint();
        });
    }
}
