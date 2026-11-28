//! Immutable amateur publication and worker-prepared palette inputs.
use super::amateur_ui::{HamCandidateLink, HamColorMode};
use super::node_list::PreparedCache;
use crate::amateur::HamMarker;
use crate::analysis::jobs::CancellationToken;
#[cfg(test)]
use crate::jobs::SiteFinderResult;
use eframe::egui;
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

/// A marker position keyed by the raw bits of `(lat, lon)`, so lookups are exact and hashable.
type Location = (u64, u64);

/// One published buffer, one disposal worker, and at most one cleared buffer
/// awaiting disposal. New publications wait for disposal; clearing stays instant.
///
/// Dropping a large `Arc<Vec<T>>` can take noticeable time, so it is always done on a
/// worker thread and never on the UI thread that owns this value.
pub struct Published<T: Send + Sync + 'static> {
    current: Arc<Vec<T>>,
    retiring: Option<mpsc::Receiver<()>>,
    cleared: Option<Arc<Vec<T>>>,
    wake: Option<egui::Context>,
}
impl<T: Send + Sync + 'static> Default for Published<T> {
    fn default() -> Self {
        Self {
            current: Arc::new(Vec::new()),
            retiring: None,
            cleared: None,
            wake: None,
        }
    }
}
impl<T: Send + Sync + 'static> std::ops::Deref for Published<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Self::Target {
        &self.current
    }
}
impl<T: std::fmt::Debug + Send + Sync + 'static> std::fmt::Debug for Published<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.current.fmt(f)
    }
}
/// Waits (on a worker thread) until readers release `value`, then drops it there. Spins with a
/// 1 ms sleep so the final drop never lands on a UI or render thread holding the last clone.
fn dispose<T>(value: Arc<T>) {
    while Arc::strong_count(&value) > 1 {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    drop(value);
}
impl<T: Send + Sync + 'static> Published<T> {
    /// Cheap clone of the current buffer for handing to a worker or a render pass.
    pub(crate) fn snapshot(&self) -> Arc<Vec<T>> {
        self.current.clone()
    }
    /// Called each UI frame: remembers the repaint context, notices a finished disposal, and
    /// starts disposing any buffer that `clear` had to defer.
    pub(crate) fn tick(&mut self, ctx: &egui::Context) {
        self.wake = Some(ctx.clone());
        if self
            .retiring
            .as_ref()
            .is_some_and(|rx| !matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)))
        {
            self.retiring = None;
        }
        if self.retiring.is_none()
            && let Some(value) = self.cleared.take()
        {
            self.retire(value);
        }
    }
    /// True when no disposal is outstanding, i.e. `publish` is allowed.
    pub(crate) fn can_publish(&self) -> bool {
        self.retiring.is_none() && self.cleared.is_none()
    }
    /// Swaps in `value` and retires the old buffer. Panics unless `can_publish()`.
    pub(crate) fn publish(&mut self, value: Arc<Vec<T>>) {
        assert!(
            self.can_publish(),
            "publication must wait for retirement acknowledgement"
        );
        let old = std::mem::replace(&mut self.current, value);
        if !old.is_empty() {
            self.retire(old);
        }
    }
    /// Empties the published view immediately; the old buffer is disposed now, or after the
    /// in-flight disposal finishes (at most one buffer is held back).
    pub(crate) fn clear(&mut self) {
        if self.current.is_empty() {
            return;
        }
        let old = std::mem::replace(&mut self.current, Arc::new(Vec::new()));
        if self.retiring.is_none() {
            self.retire(old);
        } else {
            debug_assert!(self.cleared.is_none());
            self.cleared = Some(old);
        }
    }
    /// Disposes a buffer that was prepared but never published.
    pub(crate) fn discard(&mut self, value: Arc<Vec<T>>) {
        debug_assert!(self.can_publish());
        if !value.is_empty() {
            self.retire(value);
        }
    }
    /// Hands `value` to a disposal thread; `retiring` resolves when it is gone, and the thread
    /// requests a repaint so `tick` runs promptly.
    fn retire(&mut self, value: Arc<Vec<T>>) {
        let (tx, rx) = mpsc::channel();
        let wake = self.wake.clone();
        std::thread::spawn(move || {
            dispose(value);
            let _ = tx.send(());
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
        });
        self.retiring = Some(rx);
    }
}
impl<T: Send + Sync + 'static> Drop for Published<T> {
    fn drop(&mut self) {
        let current = std::mem::replace(&mut self.current, Arc::new(Vec::new()));
        let cleared = self.cleared.take();
        if !current.is_empty() || cleared.is_some() {
            std::thread::spawn(move || {
                dispose(current);
                if let Some(value) = cleared {
                    dispose(value);
                }
            });
        }
    }
}

/// Pointer identity of an `Arc` without keeping it alive: equal only if both are the same
/// allocation. Lets a cache key detect "same published buffer" without holding the buffer.
#[derive(Clone)]
struct Identity<T>(Weak<T>);
impl<T> Identity<T> {
    fn new(value: &Arc<T>) -> Self {
        Self(Arc::downgrade(value))
    }
}
impl<T> PartialEq for Identity<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}
impl<T> Eq for Identity<T> {}
/// Everything a prepared `View` depends on. Fields that a mode does not read are zeroed or
/// `None` in `ViewCache::update` so unrelated changes do not invalidate the cache.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ViewKey {
    root_epoch: u64,
    markers: Identity<Vec<HamMarker>>,
    links: Option<Identity<Vec<HamCandidateLink>>>,
    base: Option<Identity<crate::site_results::SiteResults>>,
    overlays: Option<Identity<crate::site_results::SiteResults>>,
    loaded_revision: u64,
    query_revision: u64,
    mode: HamColorMode,
}
/// Worker-prepared palette inputs for one `ViewKey`; the UI only reads it.
pub(crate) struct View {
    pub(crate) loaded: HashMap<Location, f32>,
    /// Single-site marker positions with no loaded score yet, deduplicated, in marker order.
    pub(crate) desired: Vec<(f64, f64)>,
    pub(crate) desired_set: HashSet<Location>,
    /// Link-count mode only: per-location link counts plus the min and max over all markers.
    pub(crate) links: Option<(HashMap<Location, usize>, f32, f32)>,
    #[cfg(test)]
    pub(crate) marker_visits: usize,
    #[cfg(test)]
    pub(crate) link_visits: usize,
    #[cfg(test)]
    on_drop: Option<mpsc::Sender<std::thread::ThreadId>>,
}
#[cfg(test)]
impl Drop for View {
    fn drop(&mut self) {
        if let Some(tx) = &self.on_drop {
            let _ = tx.send(std::thread::current().id());
        }
    }
}
/// Builds a `View` on a worker thread. Returns `None` if `cancel` fires at any point, so a
/// stale result is never published.
fn prepare(
    markers: &[HamMarker],
    links: &[HamCandidateLink],
    mode: HamColorMode,
    lookup: Option<&super::ui::map::HamSiteScoreLookup>,
    cancel: &CancellationToken,
) -> Option<View> {
    let mut result = View {
        loaded: HashMap::new(),
        desired: Vec::new(),
        desired_set: HashSet::new(),
        links: None,
        #[cfg(test)]
        marker_visits: 0,
        #[cfg(test)]
        link_visits: 0,
        #[cfg(test)]
        on_drop: None,
    };
    match mode {
        HamColorMode::SiteFinderScore => {
            let mut desired = Vec::new();
            let mut seen = HashSet::new();
            for marker in markers {
                if cancel.is_canceled() {
                    return None;
                }
                #[cfg(test)]
                {
                    result.marker_visits += 1;
                }
                if marker.location_count != 1 {
                    continue;
                }
                let location = (marker.lat.to_bits(), marker.lon.to_bits());
                if let Some(score) = lookup
                    .and_then(|lookup| lookup.score_cancellable(marker.lat, marker.lon, cancel))
                {
                    result.loaded.insert(location, score);
                } else if seen.insert(location) {
                    desired.push((marker.lat, marker.lon));
                }
            }
            result.desired = desired;
            result.desired_set = seen;
        }
        HamColorMode::LinkCount => {
            let mut counts = HashMap::new();
            for link in links {
                if cancel.is_canceled() {
                    return None;
                }
                #[cfg(test)]
                {
                    result.link_visits += 1;
                }
                *counts
                    .entry((link.source_lat.to_bits(), link.source_lon.to_bits()))
                    .or_insert(0usize) += 1;
                *counts
                    .entry((link.target_lat.to_bits(), link.target_lon.to_bits()))
                    .or_insert(0usize) += 1;
            }
            let mut min = usize::MAX;
            let mut max = 0;
            for marker in markers {
                if cancel.is_canceled() {
                    return None;
                }
                #[cfg(test)]
                {
                    result.marker_visits += 1;
                }
                let count = *counts
                    .get(&(marker.lat.to_bits(), marker.lon.to_bits()))
                    .unwrap_or(&0);
                min = min.min(count);
                max = max.max(count);
            }
            if min == usize::MAX {
                min = 0;
            }
            result.links = Some((counts, min as f32, max as f32));
        }
        HamColorMode::LicenseClass => {}
    }
    (!cancel.is_canceled()).then_some(result)
}
/// Caches the latest `View`, building it off the UI thread and cancelling superseded builds.
#[derive(Default)]
pub(crate) struct ViewCache {
    cache: PreparedCache<ViewKey, View>,
    root_epoch: u64,
    context: Option<egui::Context>,
    /// True while a worker still holds the site-result buffers (see `ReadingGuard`).
    reading: Arc<AtomicBool>,
    #[cfg(test)]
    before_read: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) on_view_drop: Option<mpsc::Sender<std::thread::ThreadId>>,
}
impl ViewCache {
    /// Invalidates every cached and in-flight view after the data root changed.
    pub(crate) fn rebind(&mut self) {
        self.root_epoch = self.root_epoch.wrapping_add(1);
        if let Some(ctx) = &self.context {
            // Keep the admission/retirement slot and read guard until the old
            // worker acknowledges cancellation; root changes capture nothing.
            self.cache.update_with(None, ctx, |_, _| {
                unreachable!("clearing a request cannot launch work")
            });
        }
    }
    pub(crate) fn take_site_update<T>(
        &self,
        receiver: &crate::site_results::LatestReceiver<T>,
    ) -> Option<T> {
        receiver.try_recv().ok()
    }
    #[cfg(test)]
    pub(crate) fn reading_site_results(&self) -> bool {
        self.reading.load(Ordering::Acquire)
    }
    /// Requests a view for `inputs` and returns the matching key and view once a worker has
    /// finished it. Returns `None` while it is still building, or when inactive or in license
    /// class mode (which needs no prepared data). Call every frame from the UI thread.
    pub(crate) fn update(
        &mut self,
        inputs: ViewInputs<'_>,
        ctx: &egui::Context,
    ) -> Option<(ViewKey, Arc<View>)> {
        self.context = Some(ctx.clone());
        let ViewInputs {
            active,
            mode,
            markers,
            links,
            base,
            overlays,
            loaded_revision,
            complete,
            query_revision,
        } = inputs;
        let score = mode == HamColorMode::SiteFinderScore;
        let key = (active && mode != HamColorMode::LicenseClass).then(|| ViewKey {
            root_epoch: self.root_epoch,
            markers: Identity::new(markers),
            links: (!score).then(|| Identity::new(links)),
            base: (score && complete).then(|| Identity::new(base)),
            overlays: (score && complete).then(|| Identity::new(overlays)),
            loaded_revision: if score { loaded_revision } else { 0 },
            query_revision: if score { query_revision } else { 0 },
            mode,
        });
        let reading = self.reading.clone();
        #[cfg(test)]
        let before_read = self.before_read.clone();
        #[cfg(test)]
        let on_view_drop = self.on_view_drop.clone();
        let result = self.cache.update_with(key.clone(), ctx, |key, cancel| {
            let markers = markers.clone();
            let links = (!score).then(|| links.clone());
            let source = (score && complete).then(|| (base.clone(), overlays.clone()));
            reading.store(source.is_some(), Ordering::Release);
            let ctx = ctx.clone();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let read_guard = ReadingGuard {
                    reading,
                    ctx: ctx.clone(),
                };
                #[cfg(test)]
                if let Some(before_read) = before_read {
                    before_read();
                }
                let lookup = source.as_ref().and_then(|(base, overlays)| {
                    super::ui::map::HamSiteScoreLookup::new_cancellable(base, overlays, &cancel)
                });
                drop(source);
                drop(read_guard);
                let result = prepare(
                    &markers,
                    links.as_deref().map_or(&[], Vec::as_slice),
                    key.mode,
                    lookup.as_ref(),
                    &cancel,
                );
                #[cfg(test)]
                let result = result.map(|mut view| {
                    view.on_drop = on_view_drop;
                    view
                });
                drop(lookup);
                drop(markers);
                drop(links);
                drop(key);
                let _ = tx.send(result);
                ctx.request_repaint();
            });
            rx
        });
        key.zip(result)
    }
}
/// Clears `reading` and wakes the UI when the worker releases the site-result buffers, which
/// can be well before the whole `View` is finished.
struct ReadingGuard {
    reading: Arc<AtomicBool>,
    ctx: egui::Context,
}
impl Drop for ReadingGuard {
    fn drop(&mut self) {
        self.reading.store(false, Ordering::Release);
        self.ctx.request_repaint();
    }
}

/// Borrowed inputs for `ViewCache::update`. `complete` gates score-mode lookups on the site
/// results being fully loaded; the revisions change when decoded data or the query changes.
pub(crate) struct ViewInputs<'a> {
    pub(crate) active: bool,
    pub(crate) mode: HamColorMode,
    pub(crate) markers: &'a Arc<Vec<HamMarker>>,
    pub(crate) links: &'a Arc<Vec<HamCandidateLink>>,
    pub(crate) base: &'a Arc<crate::site_results::SiteResults>,
    pub(crate) overlays: &'a Arc<crate::site_results::SiteResults>,
    pub(crate) loaded_revision: u64,
    pub(crate) complete: bool,
    pub(crate) query_revision: u64,
}

/// Decoded-data arrivals are distinct from authored settings. A live score batch
/// acknowledges its own loads so an LRU decode cannot restart that same work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScoreDataRevision {
    pub(crate) terrain: u64,
    pub(crate) land_cover: Option<usize>,
}
impl ScoreDataRevision {
    /// Snapshots the managers' current monotonic data revisions.
    pub(crate) fn capture(
        terrain: &crate::engine::terrain::TerrainManager,
        land_cover: Option<&crate::engine::landcover::LandCoverManager>,
    ) -> Self {
        Self {
            terrain: terrain.terrain_data_version(),
            land_cover: land_cover.map(|manager| manager.data_revision()),
        }
    }
    /// Folds in a finished batch's revisions so its own loads do not look like fresh data.
    pub(crate) fn acknowledge(&mut self, completed: Self) {
        // Two workers can send completions in reverse order. Never roll a
        // manager's observed monotonic revision back to an older completion.
        self.terrain = self.terrain.max(completed.terrain);
        if let (Some(current), Some(completed)) = (&mut self.land_cover, completed.land_cover) {
            *current = (*current).max(completed);
        }
    }
}

/// Whether scoring consults land cover, either for clutter loss or hex-highest-land-cover
/// sampling.
pub(crate) fn score_reads_land_cover(
    clutter: bool,
    sample: crate::engine::site_finder::SiteSampleMode,
) -> bool {
    clutter || sample == crate::engine::site_finder::SiteSampleMode::HexHighestLandCover
}

/// Identity of the settings and data a score batch was computed under. Managers are held
/// weakly so a retained context never keeps terrain or land-cover data alive.
#[derive(Clone)]
pub(crate) struct ScoreContext {
    /// Raw bits of the authored score settings (floats compared exactly).
    pub(crate) bits: [u64; 8],
    pub(crate) coverage: Option<(u64, usize, u64, u64)>,
    pub(crate) terrain: Weak<crate::engine::terrain::TerrainManager>,
    pub(crate) terrain_revision: u64,
    pub(crate) land_cover: Option<Weak<crate::engine::landcover::LandCoverManager>>,
    pub(crate) land_cover_revision: Option<u64>,
    pub(crate) data: ScoreDataRevision,
    pub(crate) sample: crate::engine::site_finder::SiteSampleMode,
}
impl ScoreContext {
    pub(crate) fn new(
        bits: [u64; 8],
        coverage: Option<(u64, usize, u64, u64)>,
        terrain: &Arc<crate::engine::terrain::TerrainManager>,
        land_cover: Option<(&Arc<crate::engine::landcover::LandCoverManager>, u64)>,
        sample: crate::engine::site_finder::SiteSampleMode,
    ) -> Self {
        Self {
            bits,
            coverage,
            terrain: Arc::downgrade(terrain),
            terrain_revision: terrain.configuration_revision(),
            land_cover: land_cover.map(|(manager, _)| Arc::downgrade(manager)),
            land_cover_revision: land_cover.map(|(_, revision)| revision),
            data: ScoreDataRevision::capture(
                terrain,
                land_cover.map(|(manager, _)| manager.as_ref()),
            ),
            sample,
        }
    }
    /// Equality ignoring decoded-data revisions: true when only streamed-in data differs.
    pub(crate) fn same_settings(&self, other: &Self) -> bool {
        self.bits == other.bits
            && self.coverage == other.coverage
            && self.terrain.ptr_eq(&other.terrain)
            && self.terrain_revision == other.terrain_revision
            && match (&self.land_cover, &other.land_cover) {
                (Some(a), Some(b)) => a.ptr_eq(b),
                (None, None) => true,
                _ => false,
            }
            && self.land_cover_revision == other.land_cover_revision
            && self.sample == other.sample
    }
}
impl PartialEq for ScoreContext {
    fn eq(&self, other: &Self) -> bool {
        self.same_settings(other) && self.data == other.data
    }
}
impl Eq for ScoreContext {}

#[cfg(test)]
#[path = "amateur_render/tests.rs"]
mod tests;
