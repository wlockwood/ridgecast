//! Exact Site Finder hit testing, with bounded background preparation.
use crate::analysis::jobs::CancellationToken;
use crate::engine::site_finder::latlon_to_hex_global;
use crate::jobs::{SiteFinderResult, Wake};
use std::sync::{Arc, Weak, mpsc};

// Requested index storage, including its Arc header. Oversized inputs are still
// accepted: their exact reverse lookup runs on a worker with no index allocation.
const INDEX_BYTES: usize = 32 * 1024 * 1024;
// Most distinct resolutions an index may have and still be queried on the UI
// thread: a lookup costs one hex conversion per resolution. Beyond this the
// query goes to a worker.
const INLINE_RESOLUTIONS: usize = 64;

/// Result of hit-testing the pointer against Site Finder cells. `Pending` means
/// a worker is still preparing or answering; `Ready(None)` means empty map.
#[derive(Clone, Debug)]
// One bounded candidate copy keeps pointer hit-testing allocation-free.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Hover {
    Pending,
    Ready(Option<SiteFinderResult>),
}
impl Hover {
    pub(crate) fn row(&self) -> Option<SiteFinderResult> {
        match self {
            Self::Ready(row) => row.clone(),
            Self::Pending => None,
        }
    }
    pub(crate) fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }
    /// Node/amateur widgets are handled first; links remain independently usable.
    pub(crate) fn apply_map_click(
        &self,
        over_link: bool,
        highlighted: &mut Option<SiteFinderResult>,
    ) -> bool {
        if let Self::Ready(row) = self {
            *highlighted = row.clone();
        }
        self.is_ready() || over_link
    }
    pub(crate) fn capture_menu(&self, target: &mut Option<SiteFinderResult>, pending: &mut bool) {
        *target = self.row();
        *pending = !self.is_ready();
    }
    pub(crate) fn is_empty_map(&self, over_link: bool) -> bool {
        matches!(self, Self::Ready(None)) && !over_link
    }
}

/// Pointer `(lat, lon)` held as bit patterns so it can be compared exactly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Pointer([u64; 2]);
impl Pointer {
    fn new(position: (f64, f64)) -> Self {
        Self([position.0.to_bits(), position.1.to_bits()])
    }
    fn position(self) -> (f64, f64) {
        (f64::from_bits(self.0[0]), f64::from_bits(self.0[1]))
    }
}

/// One result cell: its resolution (metres, as `f64` bits), global hex
/// coordinates, and position in the combined base-then-overlay row order.
#[derive(Clone, Copy)]
struct Entry {
    resolution: u64,
    q: i32,
    r: i32,
    ordinal: usize,
}
impl Entry {
    fn key(&self) -> (u64, i32, i32) {
        (self.resolution, self.q, self.r)
    }
}
/// Entries sorted by `Entry::key` with duplicates collapsed to the highest
/// ordinal, plus the distinct resolutions present. A higher ordinal is drawn
/// later, so it is the cell visibly under the pointer.
struct HoverIndex {
    entries: Vec<Entry>,
    resolutions: Vec<u64>,
}
impl HoverIndex {
    fn storage_bytes(&self) -> usize {
        Self::overhead()
            + self.entries.capacity() * size_of::<Entry>()
            + self.resolutions.capacity() * size_of::<u64>()
    }
    fn overhead() -> usize {
        size_of::<Self>() + 2 * size_of::<usize>()
    }
    /// Ordinal of the topmost cell under `pointer`, or `None` for no cell or if
    /// `cancel` fired. Costs one hex conversion per distinct resolution.
    fn lookup(
        &self,
        pointer: Pointer,
        cancel: Option<&CancellationToken>,
        work: &mut Work,
    ) -> Option<usize> {
        let (lat, lon) = pointer.position();
        let mut winner = None;
        for &resolution in &self.resolutions {
            if cancel.is_some_and(CancellationToken::is_canceled) {
                return None;
            }
            let (q, r) = latlon_to_hex_global(lat, lon, f64::from_bits(resolution));
            work.convert(1);
            if let Ok(i) = self
                .entries
                .binary_search_by_key(&(resolution, q, r), Entry::key)
            {
                winner = Some(winner.map_or(self.entries[i].ordinal, |old: usize| {
                    old.max(self.entries[i].ordinal)
                }));
            }
        }
        winner
    }
}

/// Test-only counters of conversions and rows touched (empty in release builds),
/// with a hook to cancel mid-run.
#[derive(Default)]
struct Work {
    #[cfg(test)]
    conversions: usize,
    #[cfg(test)]
    rows: usize,
    #[cfg(test)]
    cancel_after: Option<(usize, CancellationToken)>,
}
impl Work {
    fn convert(&mut self, _count: usize) {
        #[cfg(test)]
        {
            self.conversions += _count;
            if let Some((limit, cancel)) = &self.cancel_after
                && self.conversions >= *limit
            {
                cancel.cancel();
            }
        }
    }
    fn visit(&mut self) {
        #[cfg(test)]
        {
            self.rows += 1;
        }
    }
}
struct Prepared {
    index: Option<Arc<HoverIndex>>,
}

/// Builds the index over `base` then `overlays` rows. A prepared value with
/// `index: None` means the rows do not fit `budget` bytes (or allocation failed),
/// so queries fall back to `scan`. `None` if canceled.
fn prepare(
    base: &(impl crate::site_results::SiteResultSource + ?Sized),
    overlays: &(impl crate::site_results::SiteResultSource + ?Sized),
    budget: usize,
    cancel: &CancellationToken,
    work: &mut Work,
) -> Option<Prepared> {
    if cancel.is_canceled() {
        return None;
    }
    let count = base.len().checked_add(overlays.len())?;
    let required = count
        .checked_mul(size_of::<Entry>() + size_of::<u64>())
        .and_then(|bytes| bytes.checked_add(HoverIndex::overhead()));
    if required.is_none_or(|bytes| bytes > budget) {
        return Some(Prepared { index: None });
    }
    let mut entries = Vec::new();
    if entries.try_reserve_exact(count).is_err() {
        return Some(Prepared { index: None });
    }
    for (ordinal, row) in base.iter().chain(overlays.iter()).enumerate() {
        if cancel.is_canceled() {
            return None;
        }
        let (q, r) = latlon_to_hex_global(row.lat, row.lon, row.resolution_m);
        work.visit();
        work.convert(1);
        entries.push(Entry {
            resolution: row.resolution_m.to_bits(),
            q,
            r,
            ordinal,
        });
    }
    // Bounded by INDEX_BYTES; sorting uses no additional allocation. Cancellation
    // is checked before and after this finite sort, and in every collection row.
    if cancel.is_canceled() {
        return None;
    }
    entries.sort_unstable_by_key(|entry| (entry.key(), entry.ordinal));
    if cancel.is_canceled() {
        return None;
    }
    entries.dedup_by(|later, earlier| {
        if later.key() == earlier.key() {
            earlier.ordinal = earlier.ordinal.max(later.ordinal);
            true
        } else {
            false
        }
    });
    let mut distinct = 0;
    let mut previous = None;
    for entry in &entries {
        if cancel.is_canceled() {
            return None;
        }
        if previous != Some(entry.resolution) {
            distinct += 1;
            previous = Some(entry.resolution);
        }
    }
    let mut resolutions = Vec::new();
    if resolutions.try_reserve_exact(distinct).is_err() {
        return Some(Prepared { index: None });
    }
    for entry in &entries {
        if cancel.is_canceled() {
            return None;
        }
        if resolutions.last() != Some(&entry.resolution) {
            resolutions.push(entry.resolution);
        }
    }
    let index = HoverIndex {
        entries,
        resolutions,
    };
    // Check actual Vec capacities too; no allocator growth assumption is needed.
    if index.storage_bytes() > budget {
        return Some(Prepared { index: None });
    }
    Some(Prepared {
        index: Some(Arc::new(index)),
    })
}

/// Exact reverse lookup with no index: checks rows from topmost (last) down,
/// converting the pointer and each row to a hex at that row's resolution.
/// `None` if nothing matches or `cancel` fired.
fn scan(
    base: &(impl crate::site_results::SiteResultSource + ?Sized),
    overlays: &(impl crate::site_results::SiteResultSource + ?Sized),
    pointer: Pointer,
    cancel: &CancellationToken,
    work: &mut Work,
) -> Option<usize> {
    let (lat, lon) = pointer.position();
    for (ordinal, row) in base
        .iter()
        .enumerate()
        .chain(
            overlays
                .iter()
                .enumerate()
                .map(|(ordinal, row)| (base.len() + ordinal, row)),
        )
        .rev()
    {
        if cancel.is_canceled() {
            return None;
        }
        work.visit();
        work.convert(2);
        if latlon_to_hex_global(lat, lon, row.resolution_m)
            == latlon_to_hex_global(row.lat, row.lon, row.resolution_m)
        {
            return Some(ordinal);
        }
    }
    None
}

/// Identity of a result set: its revision plus the exact `Arc`s (held weakly so
/// the cache never keeps old results alive).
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

/// Work for the background pool: build the index, or answer one pointer query
/// (using the index if one was small enough to build).
#[derive(Clone)]
enum Job {
    Build {
        budget: usize,
    },
    Query {
        pointer: Pointer,
        index: Option<Arc<HoverIndex>>,
    },
}
impl Job {
    fn pointer(&self) -> Option<Pointer> {
        match self {
            Self::Build { .. } => None,
            Self::Query { pointer, .. } => Some(*pointer),
        }
    }
    fn run(
        &self,
        base: &(impl crate::site_results::SiteResultSource + ?Sized),
        overlays: &(impl crate::site_results::SiteResultSource + ?Sized),
        cancel: &CancellationToken,
    ) -> Option<Reply> {
        let mut work = Work::default();
        let value = match self {
            Self::Build { budget } => {
                ReplyValue::Built(prepare(base, overlays, *budget, cancel, &mut work)?)
            }
            Self::Query { pointer, index } => ReplyValue::Queried(match index {
                Some(index) => index.lookup(*pointer, Some(cancel), &mut work),
                None => scan(base, overlays, *pointer, cancel, &mut work),
            }),
        };
        (!cancel.is_canceled()).then_some(Reply {
            value,
            #[cfg(test)]
            work,
            #[cfg(test)]
            thread: std::thread::current().id(),
        })
    }
}
enum ReplyValue {
    Built(Prepared),
    Queried(Option<usize>),
}
struct Reply {
    value: ReplyValue,
    #[cfg(test)]
    work: Work,
    #[cfg(test)]
    thread: std::thread::ThreadId,
}
/// The one in-flight job; dropping it cancels the worker. `pointer` is `Some`
/// only for queries.
struct Active {
    key: ResultsKey,
    generation: u64,
    pointer: Option<Pointer>,
    cancel: CancellationToken,
    receiver: mpsc::Receiver<Option<Reply>>,
}
impl Drop for Active {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// One bounded index, one active worker, one latest weak content/pointer request.
/// Completed indexes contain ordinals only, so warm frames never pin raw Arcs.
pub(crate) struct HoverCache {
    requested: Option<ResultsKey>,
    pointer: Option<Pointer>,
    generation: u64,
    ready: Option<Prepared>,
    query: Option<(Pointer, Option<usize>)>,
    active: Option<Active>,
    budget: usize,
    #[cfg(test)]
    pub(crate) conversions: usize,
    #[cfg(test)]
    worker_conversions: usize,
    #[cfg(test)]
    worker_rows: usize,
    #[cfg(test)]
    worker_thread: Option<std::thread::ThreadId>,
}
impl Default for HoverCache {
    fn default() -> Self {
        Self {
            requested: None,
            pointer: None,
            generation: 0,
            ready: None,
            query: None,
            active: None,
            budget: INDEX_BYTES,
            #[cfg(test)]
            conversions: 0,
            #[cfg(test)]
            worker_conversions: 0,
            #[cfg(test)]
            worker_rows: 0,
            #[cfg(test)]
            worker_thread: None,
        }
    }
}
impl HoverCache {
    /// Drops the index and any answer, and cancels the running job.
    pub(crate) fn invalidate(&mut self) {
        self.requested = None;
        self.ready = None;
        self.query = None;
        self.generation = self.generation.wrapping_add(1);
        if let Some(active) = &self.active {
            active.cancel.cancel();
        }
    }
    /// Per-frame hit test at `pointer` (`(lat, lon)`). Never blocks: heavy work
    /// runs on the rayon pool and `wake` repaints when it finishes. `revision`
    /// must change whenever the rows change.
    pub(crate) fn frame(
        &mut self,
        revision: u64,
        base: &Arc<crate::site_results::SiteResults>,
        overlays: &Arc<crate::site_results::SiteResults>,
        pointer: (f64, f64),
        wake: impl FnOnce() -> Wake,
    ) -> Hover {
        self.frame_with(revision, base, overlays, pointer, |job, cancel| {
            let sources = (!matches!(&job, Job::Query { index: Some(_), .. }))
                .then(|| (base.clone(), overlays.clone()));
            let wake = wake();
            let (sender, receiver) = mpsc::channel();
            rayon::spawn(move || {
                let empty = crate::site_results::SiteResults::new();
                let (base, overlays) = sources
                    .as_ref()
                    .map(|(base, overlays)| (base.as_ref(), overlays.as_ref()))
                    .unwrap_or((&empty, &empty));
                let result = job.run(base, overlays, &cancel);
                // Release raw captures and the query's index before completion
                // admits a replacement, even if the repaint callback blocks.
                drop(sources);
                drop(job);
                let _ = sender.send(result);
                wake.notify();
            });
            receiver
        })
    }
    /// `frame` with the worker launch injected so tests can run jobs synchronously.
    fn frame_with(
        &mut self,
        revision: u64,
        base: &Arc<crate::site_results::SiteResults>,
        overlays: &Arc<crate::site_results::SiteResults>,
        pointer: (f64, f64),
        launch: impl FnOnce(Job, CancellationToken) -> mpsc::Receiver<Option<Reply>>,
    ) -> Hover {
        let key = ResultsKey::new(revision, base, overlays);
        let pointer = Pointer::new(pointer);
        if self.requested.as_ref() != Some(&key) {
            self.invalidate();
            self.requested = Some(key.clone());
        }
        if self.pointer != Some(pointer) {
            self.pointer = Some(pointer);
            self.query = None;
            if let Some(active) = &self.active
                && active.pointer.is_some()
            {
                active.cancel.cancel();
            }
        }
        let completed = self
            .active
            .as_ref()
            .and_then(|active| match active.receiver.try_recv() {
                Ok(reply) => Some(reply),
                Err(mpsc::TryRecvError::Disconnected) => Some(None),
                Err(mpsc::TryRecvError::Empty) => None,
            });
        if let Some(reply) = completed {
            let active = self.active.take().expect("completed hover job exists");
            if self.requested.as_ref() == Some(&active.key)
                && self.generation == active.generation
                && !active.cancel.is_canceled()
                && let Some(reply) = reply
            {
                #[cfg(test)]
                {
                    self.worker_conversions += reply.work.conversions;
                    self.worker_rows += reply.work.rows;
                    self.worker_thread = Some(reply.thread);
                }
                match reply.value {
                    ReplyValue::Built(prepared) => self.ready = Some(prepared),
                    ReplyValue::Queried(ordinal) if active.pointer == self.pointer => {
                        self.query = Some((pointer, ordinal))
                    }
                    ReplyValue::Queried(_) => {}
                }
            }
        }
        let row = |ordinal: usize| {
            if ordinal < base.len() {
                base.get(ordinal).cloned()
            } else {
                overlays.get(ordinal - base.len()).cloned()
            }
        };
        if let Some(index) = self
            .ready
            .as_ref()
            .and_then(|prepared| prepared.index.as_ref())
            && index.resolutions.len() <= INLINE_RESOLUTIONS
        {
            let mut work = Work::default();
            let ordinal = index.lookup(pointer, None, &mut work);
            #[cfg(test)]
            {
                self.conversions += work.conversions;
            }
            return Hover::Ready(ordinal.and_then(row));
        }
        if let Some((position, ordinal)) = self.query
            && position == pointer
        {
            return Hover::Ready(ordinal.and_then(row));
        }
        if self.active.is_none() {
            let job = match &self.ready {
                None => Job::Build {
                    budget: self.budget,
                },
                Some(prepared) => Job::Query {
                    pointer,
                    index: prepared.index.clone(),
                },
            };
            let cancel = CancellationToken::new();
            self.active = Some(Active {
                key,
                generation: self.generation,
                pointer: job.pointer(),
                receiver: launch(job, cancel.clone()),
                cancel,
            });
        }
        Hover::Pending
    }
}

#[cfg(test)]
#[path = "site_hover/tests.rs"]
mod tests;
