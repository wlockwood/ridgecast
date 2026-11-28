//! Exact completed-window leaders, keyed separately from render-only settings.
use crate::analysis::jobs::CancellationToken;
use crate::jobs::{SiteFinderResult, Wake};
use std::sync::{Arc, Weak, mpsc};

struct RankedSites {
    rows: Arc<[SiteFinderResult]>,
    #[cfg(test)]
    visits: usize,
    #[cfg(test)]
    thread: std::thread::ThreadId,
}

/// Ranks `rows` by score and keeps the top ten. Stops early and returns `None`
/// if `cancel` fires; the unused `visits`/`thread` fields exist for tests only.
fn rank_rows<'a>(
    rows: impl IntoIterator<Item = &'a SiteFinderResult>,
    cancel: &CancellationToken,
) -> Option<RankedSites> {
    #[cfg(test)]
    let mut visits = 0;
    let rows = crate::engine::site_finder::top_site_results(
        rows.into_iter()
            .take_while(|_| !cancel.is_canceled())
            .inspect(|_| {
                #[cfg(test)]
                {
                    visits += 1;
                }
            }),
        10,
    );
    (!cancel.is_canceled()).then(|| RankedSites {
        rows: rows.into(),
        #[cfg(test)]
        visits,
        #[cfg(test)]
        thread: std::thread::current().id(),
    })
}

/// Map centering uses the evaluated radio origin when one was retained.
pub(crate) fn candidate_position(site: &SiteFinderResult) -> (f64, f64) {
    site.evaluated_origin
        .map(|origin| (origin.lat, origin.lon))
        .unwrap_or((site.lat, site.lon))
}

/// Identity of a result set: its revision plus the exact `Arc`s, held weakly.
#[derive(Clone)]
struct ResultsKey {
    revision: u64,
    base: Weak<crate::site_results::SiteResults>,
    overlays: Weak<crate::site_results::SiteResults>,
}

impl ResultsKey {
    fn new(
        revision: u64,
        base: &Arc<crate::site_results::SiteResults>,
        overlays: &Arc<crate::site_results::SiteResults>,
    ) -> Self {
        Self {
            revision,
            base: Arc::downgrade(base),
            overlays: Arc::downgrade(overlays),
        }
    }
}

impl PartialEq for ResultsKey {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision
            && self.base.ptr_eq(&other.base)
            && self.overlays.ptr_eq(&other.overlays)
    }
}
impl Eq for ResultsKey {}

/// The one in-flight ranking; dropping it cancels the worker.
struct ActiveRanking {
    key: ResultsKey,
    generation: u64,
    cancel: CancellationToken,
    receiver: mpsc::Receiver<Option<RankedSites>>,
}

impl Drop for ActiveRanking {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// One completed ten-row result, one active worker and one latest requested key.
/// Weak identities prevent address reuse without pinning raw completed results.
#[derive(Default)]
pub(crate) struct TopSitesCache {
    requested: Option<ResultsKey>,
    generation: u64,
    ready: Option<RankedSites>,
    active: Option<ActiveRanking>,
    #[cfg(test)]
    row_visits: usize,
}

impl TopSitesCache {
    /// Call before publishing any in-place result edit, including streaming.
    pub(crate) fn invalidate(&mut self) {
        self.requested = None;
        self.generation = self.generation.wrapping_add(1);
        self.ready = None;
        if let Some(active) = &self.active {
            active.cancel.cancel();
        }
    }

    /// Per-frame: returns the top sites for the current results once the worker
    /// has finished, else `None` (never blocks). `revision` must change whenever
    /// the rows change; ranking runs on the rayon pool and `wake` repaints.
    pub(crate) fn frame(
        &mut self,
        revision: u64,
        base: &Arc<crate::site_results::SiteResults>,
        overlays: &Arc<crate::site_results::SiteResults>,
        wake: impl FnOnce() -> Wake,
    ) -> Option<Arc<[SiteFinderResult]>> {
        let key = ResultsKey::new(revision, base, overlays);
        self.update_with(key, |cancel| {
            // Capture only after the previous worker has acknowledged completion.
            // Pending requests hold weak keys, never additional raw snapshots.
            let base = base.clone();
            let overlays = overlays.clone();
            let wake = wake();
            let (sender, receiver) = mpsc::channel();
            rayon::spawn(move || {
                let result = rank_rows(base.iter().chain(overlays.iter()), &cancel);
                // Release captures on the worker before making its reply visible.
                drop(base);
                drop(overlays);
                let _ = sender.send(result);
                wake.notify();
            });
            receiver
        })
    }

    /// `frame` with the worker launch injected so tests can run it synchronously.
    fn update_with(
        &mut self,
        key: ResultsKey,
        launch: impl FnOnce(CancellationToken) -> mpsc::Receiver<Option<RankedSites>>,
    ) -> Option<Arc<[SiteFinderResult]>> {
        if self.requested.as_ref() != Some(&key) {
            self.requested = Some(key);
            self.generation = self.generation.wrapping_add(1);
            self.ready = None;
            if let Some(active) = &self.active {
                active.cancel.cancel();
            }
        }
        let completed = self
            .active
            .as_ref()
            .and_then(|active| match active.receiver.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(None),
                Err(mpsc::TryRecvError::Empty) => None,
            });
        if let Some(result) = completed {
            let active = self
                .active
                .take()
                .expect("completion has an active ranking");
            if self.requested.as_ref() == Some(&active.key)
                && self.generation == active.generation
                && !active.cancel.is_canceled()
            {
                #[cfg(test)]
                if let Some(result) = &result {
                    self.row_visits += result.visits;
                }
                self.ready = result;
            }
        }
        if self.ready.is_none()
            && self.active.is_none()
            && let Some(key) = &self.requested
        {
            let cancel = CancellationToken::new();
            self.active = Some(ActiveRanking {
                key: key.clone(),
                generation: self.generation,
                receiver: launch(cancel.clone()),
                cancel,
            });
        }
        self.ready.as_ref().map(|ready| ready.rows.clone())
    }
}

impl super::RidgeCastApp {
    /// Data/ranking identity is independent of opacity and other render settings.
    pub(crate) fn invalidate_site_rankings(&mut self) {
        self.site_finder_results_revision = self.site_finder_results_revision.wrapping_add(1);
        self.site_finder_top_sites.invalidate();
        self.site_finder_hover_index.invalidate();
        super::site_hover::Hover::Pending.capture_menu(
            &mut self.context_menu_target_result,
            &mut self.context_menu_site_pending,
        );
    }
}

#[cfg(test)]
#[path = "site_rankings/tests.rs"]
mod tests;
