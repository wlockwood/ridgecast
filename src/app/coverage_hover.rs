//! Exact hover selection for the currently displayed coverage snapshot.
//!
//! Finding the hex under the cursor is a point-in-polygon scan over every cell, too slow for the
//! UI thread on large runs. `HoverCache` instead builds a bounding-box tree on a rayon worker and
//! queries it there, answering `Lookup::Pending` until a result for the current cursor position
//! arrives. Results match the original linear scan exactly (see `coverage_hover/oracle.rs`),
//! including its tie-breaking and NaN behavior.
//!
//! The cells are shared with the coverage producer, which mutates them in place while streaming.
//! `prepare_write` / `finish_write` hand the cells back and forth so a running hover job never
//! holds them while a writer needs exclusive access.
use crate::analysis::jobs::CancellationToken;
use crate::jobs::{HexCell, Wake};
use std::sync::{Arc, Weak, mpsc};
/// Which coverage cell list a hover lookup is against; the lists differ, so a result for one is
/// never reused for another.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    Raw,
    Processed,
    Impact,
    PacketDelivery,
}
/// Result of a hover query: still computing, or finished with the winning cell's index into the
/// cell list (`None` when the cursor is over no cell).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Lookup {
    Pending,
    Ready(Option<usize>),
}
impl Default for Lookup {
    fn default() -> Self {
        Self::Ready(None)
    }
}
impl Lookup {
    /// The hovered cell index, treating `Pending` as no cell.
    pub(crate) fn ordinal(self) -> Option<usize> {
        match self {
            Self::Ready(row) => row,
            Self::Pending => None,
        }
    }
}
/// Identity of a cell list: its source and the allocation. It holds a `Weak` so the cache never
/// keeps a superseded snapshot alive, and compares by pointer rather than contents.
#[derive(Clone)]
struct Key {
    kind: Source,
    cells: Weak<Vec<HexCell>>,
}
impl Key {
    fn new(kind: Source, cells: &Arc<Vec<HexCell>>) -> Self {
        Self {
            kind,
            cells: Arc::downgrade(cells),
        }
    }
}
impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.cells.ptr_eq(&other.cells)
    }
}
/// The hover result captured when a context menu opened, so the menu keeps acting on that cell
/// even if the cursor moves. It reports `Pending` once the underlying cell list is replaced.
#[derive(Default)]
pub(crate) struct MenuTarget {
    key: Option<Key>,
    lookup: Lookup,
}
impl MenuTarget {
    pub(crate) fn capture(&mut self, kind: Source, cells: &Arc<Vec<HexCell>>, lookup: Lookup) {
        self.key = Some(Key::new(kind, cells));
        self.lookup = lookup;
    }
    pub(crate) fn lookup(&self, kind: Source, cells: &Arc<Vec<HexCell>>) -> Lookup {
        if self
            .key
            .as_ref()
            .is_some_and(|key| *key != Key::new(kind, cells))
        {
            Lookup::Pending
        } else {
            self.lookup
        }
    }
}

/// The existing run identity and first-chunk state at the point of publication.
///
/// `started` is true once the first result chunk of run `version` has been shown, i.e. the cells
/// being hovered are the ones this run's later chunks will append to.
pub(crate) struct Publication {
    pub(crate) version: u64,
    pub(crate) started: bool,
}
/// At most one consumed message waits; later control/terminal messages stay in
/// the bounded receiver, preserving their original order and backpressure.
///
/// Returns the next coverage update to apply, or `None` if there is none or a hover job is still
/// reading `cells` (the update is then parked in `pending` and retried next frame). Only chunks
/// that will mutate the displayed cells need that handoff.
pub(crate) fn take_update(
    cache: &mut HoverCache,
    pending: &mut Option<crate::jobs::CoverageUpdate>,
    receiver: &mpsc::Receiver<crate::jobs::CoverageUpdate>,
    cells: &Arc<Vec<HexCell>>,
    run: Publication,
) -> Option<crate::jobs::CoverageUpdate> {
    let was_pending = pending.is_some();
    let update = pending.take().or_else(|| receiver.try_recv().ok())?;
    if update.version == run.version
        && run.started
        && !update.is_finished
        && !update.hexes.is_empty()
        && !cache.prepare_write(&[cells])
    {
        *pending = Some(update);
        return None;
    }
    if was_pending
        || (update.version == run.version
            && run.started
            && !update.is_finished
            && !update.hexes.is_empty())
    {
        cache.finish_write();
    }
    Some(update)
}

/// Memory budget for the hover index. Past it no index is built and hover falls back to the exact
/// linear scan, which is slower but always correct.
const INDEX_BYTES: usize = 32 * 1024 * 1024;
/// Entries per tree leaf; nodes at or below this size are scanned rather than split.
const LEAF_SIZE: usize = 8;
/// Cursor position stored as float bit patterns, so equality is exact and a NaN position compares
/// equal to itself (a plain `f64` pair would never match and would restart the query).
#[derive(Clone, Copy, Eq, PartialEq)]
struct Point([u64; 2]);
impl Point {
    fn new(p: (f64, f64)) -> Self {
        Self([p.0.to_bits(), p.1.to_bits()])
    }
    fn xy(self) -> (f64, f64) {
        (f64::from_bits(self.0[0]), f64::from_bits(self.0[1]))
    }
}
/// Test-only counters of the work a job performed (no-ops in release). Tests use them to prove
/// the index avoids scanning every edge, and `cancel_after` to cancel mid-job at a fixed point.
#[derive(Default)]
struct Work {
    #[cfg(test)]
    edges: usize,
    #[cfg(test)]
    bounds_edges: usize,
    #[cfg(test)]
    polygons: usize,
    #[cfg(test)]
    nodes: usize,
    #[cfg(test)]
    cancel_after: Option<(usize, CancellationToken)>,
}
impl Work {
    fn edge(&mut self, bounds: bool) {
        #[cfg(test)]
        {
            if bounds {
                self.bounds_edges += 1;
            } else {
                self.edges += 1;
            }
            if let Some((limit, cancel)) = &self.cancel_after
                && self.edges + self.bounds_edges >= *limit
            {
                cancel.cancel();
            }
        }
        #[cfg(not(test))]
        let _ = bounds;
    }
    fn polygon(&mut self) {
        #[cfg(test)]
        {
            self.polygons += 1;
        }
    }
    fn node(&mut self) {
        #[cfg(test)]
        {
            self.nodes += 1;
        }
    }
}
/// Linear point-in-polygon scan over `ordinals`, returning the containing cell with the highest
/// SNR (the first one wins ties), or `None` if none contain the point or `cancel` fired.
///
/// This is the reference behavior the index must reproduce, so callers pass candidates in
/// ascending ordinal order.
fn exact(
    cells: &[HexCell],
    ordinals: impl IntoIterator<Item = usize>,
    point: Point,
    cancel: &CancellationToken,
    work: &mut Work,
) -> Option<usize> {
    let point = point.xy();
    let mut hovered = None;
    for ordinal in ordinals {
        if cancel.is_canceled() {
            return None;
        }
        let hex = &cells[ordinal];
        let poly = &hex.polygon;
        if poly.is_empty() {
            continue;
        }
        work.polygon();
        let mut inside = false;
        let mut j = poly.len() - 1;
        for i in 0..poly.len() {
            if cancel.is_canceled() {
                return None;
            }
            work.edge(false);
            // Keep the baseline expression and axis use exactly, including its
            // floating-point evaluation order and strict comparisons.
            if (poly[i].1 > point.1) != (poly[j].1 > point.1)
                && point.0
                    < (poly[j].0 - poly[i].0) * (point.1 - poly[i].1) / (poly[j].1 - poly[i].1)
                        + poly[i].0
            {
                inside = !inside;
            }
            j = i;
        }
        if inside && hovered.is_none_or(|current: usize| hex.snr_db > cells[current].snr_db) {
            hovered = Some(ordinal);
        }
    }
    hovered
}
/// Axis-aligned box in the same coordinates as the cell polygons.
#[derive(Clone, Copy)]
struct Bounds {
    min_x: f64,
    max_x: f64,
    min_y: f64,
    max_y: f64,
}
impl Bounds {
    fn contains(self, (x, y): (f64, f64)) -> bool {
        x >= self.min_x && x <= self.max_x && y >= self.min_y && y <= self.max_y
    }
    fn union(self, b: Self) -> Self {
        Self {
            min_x: self.min_x.min(b.min_x),
            max_x: self.max_x.max(b.max_x),
            min_y: self.min_y.min(b.min_y),
            max_y: self.max_y.max(b.max_y),
        }
    }
}
/// Box that must contain every point for which the even-odd test in `exact` can report inside.
///
/// Returns `None` when that cannot be proven (non-finite coordinates, or arithmetic that
/// overflows); such cells go into the index's fallback list and are always tested.
fn bounds(poly: &[(f64, f64)], cancel: &CancellationToken, work: &mut Work) -> Option<Bounds> {
    let &(x, y) = poly.first()?;
    let mut b = Bounds {
        min_x: x,
        max_x: x,
        min_y: y,
        max_y: y,
    };
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        if cancel.is_canceled() {
            return None;
        }
        work.edge(true);
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        if !xi.is_finite() || !yi.is_finite() || !xj.is_finite() || !yj.is_finite() {
            return None;
        }
        b = b.union(Bounds {
            min_x: xi,
            max_x: xi,
            min_y: yi,
            max_y: yi,
        });
        if yi != yj {
            let dx = xj - xi;
            let dy = yj - yi;
            if !dx.is_finite() || !dy.is_finite() || dy == 0.0 {
                return None;
            }
            // For crossing y values, subtraction, fixed-sign multiplication,
            // division and addition are monotone, including IEEE rounding.
            // Evaluate both interval endpoints in the ORIGINAL expression's
            // order. Vertex extrema alone can miss overflow/rounding effects.
            for y in [yi.min(yj), yi.max(yj)] {
                let offset = y - yi;
                let product = dx * offset;
                let quotient = product / dy;
                let crossing = quotient + xi;
                if !offset.is_finite()
                    || !product.is_finite()
                    || !quotient.is_finite()
                    || !crossing.is_finite()
                {
                    return None;
                }
                b.min_x = b.min_x.min(crossing);
                b.max_x = b.max_x.max(crossing);
            }
        }
        j = i;
    }
    // Outside y bounds no edge crosses. To the right of all finite crossing
    // extrema none toggle; to their left every crossing toggles, an even count
    // for the closed sequence of finite vertex-side booleans. Unprovable cases
    // above remain unconditional candidates, never dropped.
    Some(b)
}
/// One indexed cell: its bounds and its position in the cell list.
struct Entry {
    bounds: Bounds,
    ordinal: usize,
}
/// Tree node over `entries[start..end]`. Nodes are stored in preorder; `after` is the index of
/// the next node past this subtree, so a failed bounds test skips the whole subtree.
struct Node {
    bounds: Bounds,
    start: usize,
    end: usize,
    after: usize,
}
/// Bounding-box tree over a cell list. Immutable once built and shared with query jobs.
///
/// `fallback` lists cells whose bounds could not be proven, and `rows` is the cell count at
/// build time (it sizes the candidate buffer).
struct Index {
    entries: Vec<Entry>,
    nodes: Vec<Node>,
    fallback: Vec<usize>,
    rows: usize,
}
impl Index {
    /// Fixed cost counted against the budget in addition to the per-entry arrays.
    fn overhead() -> usize {
        size_of::<Self>() + 2 * size_of::<usize>()
    }
    fn retained_bytes(&self) -> usize {
        Self::overhead()
            + self.entries.capacity() * size_of::<Entry>()
            + self.nodes.capacity() * size_of::<Node>()
            + self.fallback.capacity() * size_of::<usize>()
    }
    fn with_query_bytes(&self) -> usize {
        self.retained_bytes() + self.rows * size_of::<usize>()
    }
    /// Builds the index within `budget` bytes.
    ///
    /// The outer `None` means cancelled; `Some(None)` means no index (over budget or allocation
    /// failed) so the caller uses the exact scan. Memory is reserved up front with `try_reserve`
    /// and sizes use checked arithmetic, so a huge cell list degrades rather than aborting.
    fn build(
        cells: &[HexCell],
        budget: usize,
        cancel: &CancellationToken,
        work: &mut Work,
    ) -> Option<Option<Arc<Self>>> {
        if cancel.is_canceled() {
            return None;
        }
        let rows = cells.len();
        let node_capacity = rows / 2 + 3;
        let required = rows
            .checked_mul(size_of::<Entry>() + 2 * size_of::<usize>())
            .and_then(|bytes| {
                node_capacity
                    .checked_mul(size_of::<Node>())
                    .and_then(|nodes| bytes.checked_add(nodes))
            })
            .and_then(|bytes| bytes.checked_add(Self::overhead()));
        if required.is_none_or(|bytes| bytes > budget) {
            return Some(None);
        }
        let mut index = Self {
            entries: Vec::new(),
            nodes: Vec::new(),
            fallback: Vec::new(),
            rows,
        };
        if index.entries.try_reserve_exact(rows).is_err()
            || index.fallback.try_reserve_exact(rows).is_err()
            || index.nodes.try_reserve_exact(node_capacity).is_err()
        {
            return Some(None);
        }
        for (ordinal, cell) in cells.iter().enumerate() {
            if cancel.is_canceled() {
                return None;
            }
            if cell.polygon.is_empty() {
                continue;
            }
            match bounds(&cell.polygon, cancel, work) {
                Some(bounds) => index.entries.push(Entry { bounds, ordinal }),
                None => index.fallback.push(ordinal),
            }
        }
        if !index.entries.is_empty() {
            index.build_nodes(0, index.entries.len(), cancel)?;
        }
        if cancel.is_canceled() {
            return None;
        }
        if index.with_query_bytes() > budget {
            return Some(None);
        }
        Some(Some(Arc::new(index)))
    }
    /// Recursively splits `entries[start..end]` at the median along the longer axis of its
    /// bounds. Centers use halved terms (`a / 2 + b / 2`) to avoid overflow on extreme inputs.
    /// Ties break on ordinal so the tree is deterministic. Returns `None` if cancelled.
    fn build_nodes(&mut self, start: usize, end: usize, cancel: &CancellationToken) -> Option<()> {
        if cancel.is_canceled() {
            return None;
        }
        let mut bounds = self.entries[start].bounds;
        for entry in &self.entries[start + 1..end] {
            if cancel.is_canceled() {
                return None;
            }
            bounds = bounds.union(entry.bounds);
        }
        let node = self.nodes.len();
        self.nodes.push(Node {
            bounds,
            start,
            end,
            after: 0,
        });
        if end - start > LEAF_SIZE {
            let mid = start + (end - start) / 2;
            let use_x =
                bounds.max_x / 2.0 - bounds.min_x / 2.0 >= bounds.max_y / 2.0 - bounds.min_y / 2.0;
            self.entries[start..end].select_nth_unstable_by(mid - start, |a, b| {
                let center = |entry: &Entry| {
                    if use_x {
                        entry.bounds.min_x / 2.0 + entry.bounds.max_x / 2.0
                    } else {
                        entry.bounds.min_y / 2.0 + entry.bounds.max_y / 2.0
                    }
                };
                center(a)
                    .total_cmp(&center(b))
                    .then_with(|| a.ordinal.cmp(&b.ordinal))
            });
            self.build_nodes(start, mid, cancel)?;
            self.build_nodes(mid, end, cancel)?;
        }
        self.nodes[node].after = self.nodes.len();
        Some(())
    }
    /// Finds the hovered cell by collecting the ordinals whose bounds contain the point, then
    /// running the exact test on just those. Falls back to a full scan for a non-finite point or
    /// if the candidate buffer cannot be allocated. `None` is also returned when cancelled.
    fn query(
        &self,
        cells: &[HexCell],
        point: Point,
        cancel: &CancellationToken,
        work: &mut Work,
    ) -> Option<usize> {
        let xy = point.xy();
        if !xy.0.is_finite() || !xy.1.is_finite() {
            return exact(cells, 0..cells.len(), point, cancel, work);
        }
        let mut candidates = Vec::new();
        if candidates.try_reserve_exact(self.rows).is_err() || candidates.capacity() > self.rows {
            return exact(cells, 0..cells.len(), point, cancel, work);
        }
        for &ordinal in &self.fallback {
            if cancel.is_canceled() {
                return None;
            }
            candidates.push(ordinal);
        }
        let mut i = 0;
        while let Some(node) = self.nodes.get(i) {
            if cancel.is_canceled() {
                return None;
            }
            work.node();
            if !node.bounds.contains(xy) {
                i = node.after;
                continue;
            }
            if node.end - node.start <= LEAF_SIZE {
                for entry in &self.entries[node.start..node.end] {
                    if entry.bounds.contains(xy) {
                        candidates.push(entry.ordinal);
                    }
                }
            }
            i += 1;
        }
        // The strict SNR rule is order-dependent (especially its first NaN).
        candidates.sort_unstable();
        if cancel.is_canceled() {
            return None;
        }
        exact(cells, candidates, point, cancel, work)
    }
}
/// Work for a hover worker: build the index (then query it), or query an already built one.
/// `Query { index: None }` means the build was skipped, so the exact scan is used.
#[derive(Clone)]
enum Job {
    Build { budget: usize },
    Query { index: Option<Arc<Index>> },
}
/// A worker's answer. `prepared` carries a freshly built index (or the decision not to build
/// one) for the cache to keep; `point` lets the cache discard it if the cursor has moved on.
struct Reply {
    prepared: Option<Option<Arc<Index>>>,
    point: Point,
    ordinal: Option<usize>,
    #[cfg(test)]
    work: Work,
    #[cfg(test)]
    thread: std::thread::ThreadId,
}
impl Job {
    /// Runs on a worker thread. Returns `None` if cancelled, in which case nothing is cached.
    fn run(&self, cells: &[HexCell], point: Point, cancel: &CancellationToken) -> Option<Reply> {
        let mut work = Work::default();
        let prepared = match self {
            Self::Build { budget } => Some(Index::build(cells, *budget, cancel, &mut work)?),
            Self::Query { .. } => None,
        };
        let index = match self {
            Self::Build { .. } => prepared.as_ref().unwrap().as_ref(),
            Self::Query { index } => index.as_ref(),
        };
        let ordinal = match index {
            Some(index) => index.query(cells, point, cancel, &mut work),
            None => exact(cells, 0..cells.len(), point, cancel, &mut work),
        };
        (!cancel.is_canceled()).then_some(Reply {
            prepared,
            point,
            ordinal,
            #[cfg(test)]
            work,
            #[cfg(test)]
            thread: std::thread::current().id(),
        })
    }
}
/// The single in-flight hover job. Dropping it cancels the job. `building` marks an index build,
/// which survives cursor movement because its index is still useful for the next position.
struct Active {
    key: Key,
    generation: u64,
    building: bool,
    cancel: CancellationToken,
    receiver: mpsc::Receiver<Option<Reply>>,
}
impl Drop for Active {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
/// Per-view hover state: the index for the current cell list, the last answered cursor position,
/// and at most one running worker job. Driven once per frame from the UI thread by `frame`.
///
/// `generation` bumps whenever the cell list changes so late replies for an old list are dropped.
/// `writer_waiting` / `write_yield` implement the handoff described in `prepare_write`.
pub(crate) struct HoverCache {
    requested: Option<Key>,
    point: Option<Point>,
    generation: u64,
    ready: Option<Option<Arc<Index>>>,
    query: Option<(Point, Option<usize>)>,
    active: Option<Active>,
    budget: usize,
    writer_waiting: bool,
    write_yield: bool,
    #[cfg(test)]
    ui_edges: usize,
    #[cfg(test)]
    worker_edges: usize,
    #[cfg(test)]
    worker_bounds_edges: usize,
    #[cfg(test)]
    worker_polygons: usize,
    #[cfg(test)]
    worker_nodes: usize,
    #[cfg(test)]
    worker_thread: Option<std::thread::ThreadId>,
}
impl Default for HoverCache {
    fn default() -> Self {
        Self {
            requested: None,
            point: None,
            generation: 0,
            ready: None,
            query: None,
            active: None,
            budget: INDEX_BYTES,
            writer_waiting: false,
            write_yield: false,
            #[cfg(test)]
            ui_edges: 0,
            #[cfg(test)]
            worker_edges: 0,
            #[cfg(test)]
            worker_bounds_edges: 0,
            #[cfg(test)]
            worker_polygons: 0,
            #[cfg(test)]
            worker_nodes: 0,
            #[cfg(test)]
            worker_thread: None,
        }
    }
}
impl HoverCache {
    /// Clears the one-frame yield flag; call at the start of each frame.
    pub(crate) fn begin_frame(&mut self) {
        self.write_yield = false;
    }
    /// True if another frame must be drawn so a waiting coverage writer can proceed, even with
    /// no further user input.
    pub(crate) fn needs_publication_frame(&self) -> bool {
        self.write_yield || (self.writer_waiting && self.active.is_none())
    }
    /// Nonblocking writer handoff. A received completion gets one paint before
    /// mutation. No fresh readers may start while a producer holds its update.
    pub(crate) fn prepare_write(&mut self, cells: &[&Arc<Vec<HexCell>>]) -> bool {
        if self.write_yield {
            return false;
        }
        if self.active.as_ref().is_some_and(|active| {
            cells
                .iter()
                .any(|cells| active.key.cells.ptr_eq(&Arc::downgrade(cells)))
        }) {
            self.writer_waiting = true;
            if self.poll() {
                self.write_yield = true;
            }
            return false;
        }
        true
    }
    /// Releases the writer wait set by `prepare_write` once the update has been applied.
    pub(crate) fn finish_write(&mut self) {
        self.writer_waiting = false;
    }
    /// Collects a finished worker reply, if any, and keeps it only if it still matches the current
    /// cell list, generation, and cursor position. Returns whether a worker completed.
    fn poll(&mut self) -> bool {
        let completed = self
            .active
            .as_ref()
            .and_then(|active| match active.receiver.try_recv() {
                Ok(reply) => Some(reply),
                Err(mpsc::TryRecvError::Disconnected) => Some(None),
                Err(mpsc::TryRecvError::Empty) => None,
            });
        let Some(reply) = completed else {
            return false;
        };
        let active = self
            .active
            .take()
            .expect("received hover completion exists");
        if self.writer_waiting {
            self.write_yield = true;
        }
        if self.requested.as_ref() == Some(&active.key)
            && self.generation == active.generation
            && !active.cancel.is_canceled()
            && let Some(reply) = reply
        {
            #[cfg(test)]
            {
                self.worker_edges += reply.work.edges;
                self.worker_bounds_edges += reply.work.bounds_edges;
                self.worker_polygons += reply.work.polygons;
                self.worker_nodes += reply.work.nodes;
                self.worker_thread = Some(reply.thread);
            }
            if let Some(prepared) = reply.prepared {
                self.ready = Some(prepared);
            }
            if self.point == Some(reply.point) {
                self.query = Some((reply.point, reply.ordinal));
            }
        }
        true
    }
    /// Per-frame hover lookup for the cell under `point`. Never blocks: it returns `Pending` while
    /// a rayon worker builds or queries the index, and `wake` is used to repaint on completion.
    ///
    /// `wake` is only called when a worker is actually launched or a publication frame is needed.
    pub(crate) fn frame(
        &mut self,
        kind: Source,
        cells: &Arc<Vec<HexCell>>,
        point: (f64, f64),
        wake: impl FnOnce() -> Wake,
    ) -> Lookup {
        let mut wake = Some(wake);
        let result = self.frame_with(kind, cells, point, |job, point, cancel| {
            let cells = cells.clone();
            let wake = wake.take().expect("one hover worker launch")();
            let (sender, receiver) = mpsc::channel();
            rayon::spawn(move || {
                let reply = job.run(&cells, point, &cancel);
                // Both raw geometry and a query-owned index must be gone before
                // acknowledgement releases a waiting writer or new generation.
                drop(cells);
                drop(job);
                let _ = sender.send(reply);
                wake.notify();
            });
            receiver
        });
        // If completion is consumed during painting, the producer needs one
        // more frame after this visible result; no unrelated input is required.
        if self.needs_publication_frame()
            && let Some(wake) = wake
        {
            wake().notify();
        }
        result
    }
    /// `frame` with the worker launch injected so tests can run jobs synchronously or observe them.
    ///
    /// A new cell list invalidates everything and cancels the running job. A new cursor position
    /// cancels a running query but lets an index build finish. No job starts while a writer is
    /// waiting for the cells.
    fn frame_with(
        &mut self,
        kind: Source,
        cells: &Arc<Vec<HexCell>>,
        point: (f64, f64),
        launch: impl FnOnce(Job, Point, CancellationToken) -> mpsc::Receiver<Option<Reply>>,
    ) -> Lookup {
        let key = Key::new(kind, cells);
        let point = Point::new(point);
        if self.requested.as_ref() != Some(&key) {
            self.requested = Some(key.clone());
            self.generation = self.generation.wrapping_add(1);
            self.ready = None;
            self.query = None;
            if let Some(active) = &self.active {
                active.cancel.cancel();
            }
        }
        if self.point != Some(point) {
            self.point = Some(point);
            self.query = None;
            if let Some(active) = &self.active
                && !active.building
            {
                active.cancel.cancel();
            }
        }
        self.poll();
        if cells.is_empty() {
            return Lookup::Ready(None);
        }
        if let Some((position, row)) = self.query
            && position == point
        {
            return Lookup::Ready(row);
        }
        if !self.writer_waiting && !self.write_yield && self.active.is_none() {
            let job = match &self.ready {
                None => Job::Build {
                    budget: self.budget,
                },
                Some(index) => Job::Query {
                    index: index.clone(),
                },
            };
            let building = matches!(job, Job::Build { .. });
            let cancel = CancellationToken::new();
            self.active = Some(Active {
                key,
                generation: self.generation,
                building,
                receiver: launch(job, point, cancel.clone()),
                cancel,
            });
        }
        Lookup::Pending
    }
}
#[cfg(test)]
#[path = "coverage_hover/tests.rs"]
mod tests;
