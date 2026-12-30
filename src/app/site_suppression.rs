//! Background display scoring from retained raw site scores.
use crate::jobs::SiteFinderResult;
use crate::site_export::SiteScoreDisplay;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};

/// A re-suppression of the displayed scores for new `display` settings.
/// `selected` and `shortlist` are candidate keys of sites whose refreshed copies
/// the reply must return; `epoch` and `scan_version` let stale replies be dropped.
pub(crate) struct Request {
    pub epoch: u64,
    pub scan_version: u64,
    pub base: Arc<crate::site_results::SiteResults>,
    pub overlays: Arc<crate::site_results::SiteResults>,
    pub display: SiteScoreDisplay,
    pub selected: Option<[u64; 3]>,
    pub shortlist: Vec<[u64; 3]>,
}

/// Rescored result sets (shared with the request's when nothing needed to change)
/// and the refreshed selected and shortlisted sites.
pub(crate) struct Reply {
    pub base: Arc<crate::site_results::SiteResults>,
    pub overlays: Arc<crate::site_results::SiteResults>,
    pub display: SiteScoreDisplay,
    pub selected: Option<SiteFinderResult>,
    pub shortlist: Vec<SiteFinderResult>,
}

struct Completed {
    epoch: u64,
    scan_version: u64,
    revision: u64,
    reply: Reply,
}

/// At most one active worker and one latest pending request.
#[derive(Default)]
pub(crate) struct Work {
    revision: u64,
    cancel: Arc<AtomicU64>,
    receiver: Option<mpsc::Receiver<Completed>>,
    pending: Option<Request>,
}

impl Work {
    /// Whether a worker is running or a request is waiting for one.
    pub(crate) fn is_busy(&self) -> bool {
        self.receiver.is_some() || self.pending.is_some()
    }

    /// Queues `request`, superseding any earlier one and signalling a running
    /// worker to abandon its result (the shared flag no longer equals its revision).
    pub(crate) fn request(&mut self, request: Request) {
        self.revision = self.revision.wrapping_add(1);
        self.cancel.store(self.revision, Ordering::Relaxed);
        self.pending = Some(request);
    }

    /// Drops the pending request and abandons any running worker.
    pub(crate) fn cancel(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.cancel.store(self.revision, Ordering::Relaxed);
        self.pending = None;
    }

    /// Per-frame: returns a finished reply if it still matches `epoch`,
    /// `scan_version` and the latest request, and starts the pending request on
    /// a worker when `can_start` (e.g. no scan is streaming results in). Never blocks.
    pub(crate) fn poll(
        &mut self,
        epoch: u64,
        scan_version: u64,
        can_start: bool,
        context: &egui::Context,
    ) -> Option<Reply> {
        let mut reply = None;
        if let Some(receiver) = &self.receiver {
            match receiver.try_recv() {
                Ok(completed) => {
                    self.receiver = None;
                    if completed.epoch == epoch
                        && completed.scan_version == scan_version
                        && completed.revision == self.revision
                    {
                        reply = Some(completed.reply);
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => self.receiver = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.receiver.is_none()
            && can_start
            && let Some(request) = self.pending.take()
            && request.epoch == epoch
            && request.scan_version == scan_version
        {
            let revision = self.revision;
            let flag = self.cancel.clone();
            let context = context.clone();
            let (sender, receiver) = mpsc::sync_channel(1);
            self.receiver = Some(receiver);
            std::thread::spawn(move || {
                let base = update_scores(&request.base, request.display, &flag, revision);
                let overlays = update_scores(&request.overlays, request.display, &flag, revision);
                if flag.load(Ordering::Relaxed) == revision {
                    let key = super::ui::site_finder_window::candidate_key;
                    let pinned: std::collections::HashSet<_> =
                        request.shortlist.iter().copied().collect();
                    let mut selected = None;
                    let mut shortlist = Vec::new();
                    if request.selected.is_some() || !pinned.is_empty() {
                        for (index, site) in base.iter().chain(overlays.iter()).enumerate() {
                            if index % 256 == 0 && flag.load(Ordering::Relaxed) != revision {
                                break;
                            }
                            let candidate = key(site);
                            if selected.is_none() && request.selected == Some(candidate) {
                                selected = Some(site.clone());
                            }
                            if pinned.contains(&candidate) {
                                shortlist.push(site.clone());
                            }
                        }
                    }
                    if flag.load(Ordering::Relaxed) != revision {
                        drop(sender);
                        context.request_repaint();
                        return;
                    }
                    let _ = sender.send(Completed {
                        epoch: request.epoch,
                        scan_version: request.scan_version,
                        revision,
                        reply: Reply {
                            base,
                            overlays,
                            display: request.display,
                            selected,
                            shortlist,
                        },
                    });
                }
                drop(sender);
                context.request_repaint();
            });
        }
        reply
    }
}

/// Membership changes affect only the corresponding resolution tier. Retain
/// completed tiers and the whole base collection when their display is valid.
fn update_scores(
    source: &Arc<crate::site_results::SiteResults>,
    display: SiteScoreDisplay,
    flag: &AtomicU64,
    revision: u64,
) -> Arc<crate::site_results::SiteResults> {
    if source.suppression_display() == Some(display) || source.is_empty() {
        return source.clone();
    }
    let mut tiers = std::collections::HashMap::<u64, Vec<SiteFinderResult>>::new();
    for (index, site) in source.iter().enumerate() {
        if index % 256 == 0 && flag.load(Ordering::Relaxed) != revision {
            return source.clone();
        }
        if !source.suppression_valid(site.resolution_m, display) {
            tiers
                .entry(site.resolution_m.to_bits())
                .or_default()
                .push(site.clone());
        }
    }
    if tiers.is_empty() {
        return source.clone();
    }
    let mut results = (**source).clone();
    for (resolution_bits, mut tier) in tiers {
        if flag.load(Ordering::Relaxed) != revision {
            return source.clone();
        }
        crate::engine::site_finder::apply_cluster_suppression_cancellable(
            &mut tier,
            display.radius,
            display.jealousy,
            Some((flag, revision)),
        );
        if flag.load(Ordering::Relaxed) != revision {
            return source.clone();
        }
        let resolution_m = f64::from_bits(resolution_bits);
        results.update_tier(resolution_m, &tier);
        results.mark_tier_suppressed(resolution_m, display);
    }
    Arc::new(results)
}

impl Drop for Work {
    fn drop(&mut self) {
        self.cancel
            .store(self.revision.wrapping_add(1), Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn site(q: i32, resolution_m: f64, score: f32) -> SiteFinderResult {
        SiteFinderResult {
            explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                calculation: None,
                target_points: None,
                diversity: None,
                evaluated_origin: None,
            }),
            lat: 0.0,
            lon: resolution_m * 3.0f64.sqrt() * f64::from(q) / 111320.0,
            resolution_m,
            score: 1.0, // An earlier display score must never become the input.
            base_score: score,
            count_good: 7,
            count_fair: 3,
            count_marg: 2,
            count_none: 1,
            count_unavailable: 0,
        }
    }

    fn request(radius: u32, jealousy: f32) -> Request {
        Request {
            epoch: 1,
            selected: None,
            shortlist: Vec::new(),
            scan_version: 2,
            base: Arc::new(
                vec![
                    site(0, 100.0, 100.0),
                    site(1, 100.0, 98.0),
                    site(4, 100.0, 75.0),
                ]
                .into(),
            ),
            overlays: Arc::new(
                vec![
                    site(0, 50.0, 90.0),
                    site(1, 50.0, 80.0),
                    site(0, 25.0, 60.0),
                ]
                .into(),
            ),
            display: SiteScoreDisplay { radius, jealousy },
        }
    }

    fn finish(work: &mut Work, context: &egui::Context) -> Reply {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(reply) = work.poll(1, 2, true, context) {
                return reply;
            }
            assert!(Instant::now() < deadline, "suppression did not finish");
            std::thread::yield_now();
        }
    }

    #[test]
    fn changing_jealousy_during_an_update_publishes_only_the_latest_scores() {
        let context = egui::Context::default();
        let mut work = Work::default();
        work.request(request(1, 0.0));
        assert!(work.poll(1, 2, true, &context).is_none());
        for jealousy in [0.25, 0.5, 0.75, 1.0] {
            work.request(request(1, jealousy));
        }
        let reply = finish(&mut work, &context);
        assert_eq!(
            reply.display,
            SiteScoreDisplay {
                radius: 1,
                jealousy: 1.0
            }
        );
        assert_eq!(reply.base[0].score, 100.0);
        assert_eq!(reply.base[1].score, 49.0);
        assert_eq!(reply.base[1].base_score, 98.0);
        assert_eq!(reply.base[1].count_good, 7);
        assert_eq!(reply.overlays[0].score, 90.0);
        assert_eq!(reply.overlays[1].score, 40.0);
        assert_eq!(reply.overlays[2].score, 60.0);
        let leaders = crate::engine::site_finder::top_site_results(reply.base.iter(), 3);
        assert_eq!(leaders[1].base_score, 75.0);
        assert!(!work.is_busy());
    }

    #[test]
    fn disabling_radius_restores_raw_scores_from_adjusted_results() {
        let context = egui::Context::default();
        let mut work = Work::default();
        work.request(request(1, 1.0));
        let adjusted = finish(&mut work, &context);
        assert_eq!(adjusted.base[1].score, 49.0);
        work.request(Request {
            base: adjusted.base,
            overlays: adjusted.overlays,
            ..request(0, 1.0)
        });
        let raw = finish(&mut work, &context);
        assert_eq!(raw.base[1].score, 98.0);
        assert_eq!(raw.overlays[1].score, 80.0);
    }

    #[test]
    fn reducing_jealousy_restores_near_equal_sites_in_the_rankings() {
        let context = egui::Context::default();
        let mut work = Work::default();
        work.request(request(1, 1.0));
        let adjusted = finish(&mut work, &context);
        work.request(Request {
            base: adjusted.base,
            overlays: adjusted.overlays,
            ..request(1, 0.0)
        });
        let gentle = finish(&mut work, &context);
        assert!((gentle.base[1].score - 97.02).abs() < 0.001);
        let leaders = crate::engine::site_finder::top_site_results(gentle.base.iter(), 3);
        assert_eq!(leaders[1].base_score, 98.0);
    }

    #[test]
    fn cancel_discards_active_and_pending_updates_before_reuse() {
        let context = egui::Context::default();
        let mut work = Work::default();
        work.request(request(1, 1.0));
        assert!(work.poll(1, 2, true, &context).is_none());
        work.request(request(1, 0.5));
        work.cancel();
        let deadline = Instant::now() + Duration::from_secs(5);
        while work.is_busy() {
            assert!(work.poll(1, 2, true, &context).is_none());
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        work.request(request(0, 0.0));
        assert_eq!(finish(&mut work, &context).base[1].score, 98.0);
    }

    #[test]
    fn pending_changes_wait_for_the_scan_or_export_and_reject_replaced_results() {
        let context = egui::Context::default();
        let mut work = Work::default();
        work.request(request(1, 1.0));
        assert!(work.poll(1, 2, false, &context).is_none());
        assert!(work.receiver.is_none());
        assert!(work.is_busy());
        assert!(work.poll(1, 3, true, &context).is_none());
        assert!(!work.is_busy());

        work.request(request(1, 1.0));
        assert!(work.poll(1, 2, true, &context).is_none());
        let deadline = Instant::now() + Duration::from_secs(5);
        while work.is_busy() {
            assert!(work.poll(2, 2, true, &context).is_none());
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }
}
