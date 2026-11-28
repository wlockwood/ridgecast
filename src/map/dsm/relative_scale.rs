//! One cancellable, bounded height-range reduction for the visible LiDAR view.
use super::*;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ClutterRange {
    pub low: f64,
    pub high: f64,
}

impl Default for ClutterRange {
    fn default() -> Self {
        Self {
            low: 0.0,
            high: CLUTTER_SCALE_TOP_M,
        }
    }
}

impl ClutterRange {
    pub fn empty() -> Self {
        Self {
            low: f64::INFINITY,
            high: f64::NEG_INFINITY,
        }
    }

    pub fn include(&mut self, value: f64) {
        if value.is_finite() {
            self.low = self.low.min(value);
            self.high = self.high.max(value);
        }
    }

    pub fn normalized(self) -> Self {
        if self.low.is_finite() && self.high.is_finite() && self.high - self.low >= 1.0 {
            self
        } else {
            Self::default()
        }
    }
}

struct RangeJob {
    revision: usize,
    cancel: Arc<AtomicUsize>,
    rx: Receiver<Option<ClutterRange>>,
}

pub(super) struct RelativeScale {
    ctx: Context,
    visible: HashSet<TileId>,
    bounds: Option<GeoBounds>,
    revision: usize,
    ready: Option<ClutterRange>,
    painted: Option<ClutterRange>,
    job: Option<RangeJob>,
    /// When the visible bounds or tile set last changed. A pan changes them every frame, and
    /// starting a reduction that the next frame cancels only wastes sampling work.
    view_changed: Option<std::time::Instant>,
}

/// How long the view must hold still before a new range reduction starts.
const VIEW_SETTLE: std::time::Duration = std::time::Duration::from_millis(150);

impl RelativeScale {
    pub fn new(ctx: Context) -> Self {
        Self {
            ctx,
            visible: HashSet::new(),
            bounds: None,
            revision: 0,
            ready: None,
            painted: None,
            job: None,
            view_changed: None,
        }
    }

    pub fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.ready = None;
        if let Some(job) = &self.job {
            job.cancel.store(1, Ordering::Relaxed);
        }
    }

    pub fn set_bounds(&mut self, bounds: GeoBounds) {
        let key = |b: GeoBounds| {
            [
                b.west.to_bits(),
                b.south.to_bits(),
                b.east.to_bits(),
                b.north.to_bits(),
            ]
        };
        if self.bounds.map(key) != Some(key(bounds)) {
            self.bounds = Some(bounds);
            self.view_changed = Some(std::time::Instant::now());
            self.invalidate();
        }
    }

    pub fn set_visible(&mut self, visible: &HashSet<TileId>) {
        if self.visible != *visible {
            self.visible.clone_from(visible);
            self.view_changed = Some(std::time::Instant::now());
            self.invalidate();
        }
    }

    pub fn range(&self) -> Option<ClutterRange> {
        self.ready
    }

    /// Metadata and nonblocking channel reads only. At most one reduction is
    /// admitted; rapid viewport changes coalesce while its cancellation finishes.
    /// Returns true when old painted pixels use a different scale.
    pub fn update(
        &mut self,
        mode: DsmDrawMode,
        settings: &Arc<crate::engine::propagation::PropagationSettings>,
        pool: Option<&Arc<rayon::ThreadPool>>,
    ) -> bool {
        let mut changed = false;
        if let Some(job) = &self.job {
            let reply = match job.rx.try_recv() {
                Ok(range) => Some(range),
                Err(TryRecvError::Disconnected) => Some(Some(ClutterRange::default())),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(range) = reply {
                if job.revision == self.revision
                    && mode.uses_relative_scale()
                    && let Some(range) = range
                {
                    changed = self.painted != Some(range);
                    self.painted = Some(range);
                    self.ready = Some(range);
                }
                self.job = None;
            }
        }
        if mode.uses_relative_scale()
            && !self.visible.is_empty()
            && self.ready.is_none()
            && self.job.is_none()
        {
            if let Some(remaining) = self
                .view_changed
                .and_then(|at| VIEW_SETTLE.checked_sub(at.elapsed()))
            {
                self.ctx.request_repaint_after(remaining);
                return changed;
            }
            let mut visible: Vec<_> = self.visible.iter().copied().collect();
            visible.sort_by_key(|id| (id.zoom, id.y, id.x));
            let bounds = self.bounds;
            let settings = settings.clone();
            let cancel = Arc::new(AtomicUsize::new(0));
            let version = cancel.clone();
            let (tx, rx) = channel();
            let ctx = self.ctx.clone();
            let work = move || {
                let range = visible_range(&visible, bounds, mode, &settings, version);
                // Enqueue before waking the UI; do not keep completed work
                // admitted merely because a repaint callback is busy.
                let _ = tx.send(range);
                ctx.request_repaint();
            };
            if let Some(pool) = pool {
                pool.spawn(work);
            } else {
                rayon::spawn(work);
            }
            self.job = Some(RangeJob {
                revision: self.revision,
                cancel,
                rx,
            });
        }
        changed
    }
}

impl Drop for RelativeScale {
    fn drop(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(1, Ordering::Relaxed);
        }
    }
}

fn visible_range(
    visible: &[TileId],
    bounds: Option<GeoBounds>,
    mode: DsmDrawMode,
    settings: &crate::engine::propagation::PropagationSettings,
    version: Arc<AtomicUsize>,
) -> Option<ClutterRange> {
    let mut range = ClutterRange::empty();
    for &tile in visible {
        if version.load(Ordering::Relaxed) != 0 {
            return None;
        }
        // Only one tile's sample field is retained at a time. Rendering uses
        // the same smoothed, composited heights as this reduction.
        let samples = DsmTiles::sample_tile(tile, mode, version.clone(), 0, settings)?;
        let tile_range = samples.visible_range(tile, bounds);
        range.include(tile_range.low);
        range.include(tile_range.high);
    }
    (version.load(Ordering::Relaxed) == 0).then(|| range.normalized())
}
