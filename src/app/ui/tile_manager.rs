//! Tile Manager mode: see what terrain the app has downloaded, select it on
//! the map, and delete what is not worth keeping.
//!
//! The map normally treats terrain tiles as invisible plumbing — the status
//! overlay hints at their state, but they cannot be picked up and examined.
//! This mode inverts that: tiles become the only selectable thing on the map,
//! drawn opaquely enough to read at a glance, and the window reports where each
//! one came from and what it costs on disk.
//!
//! Inventory scans and deletions both walk the filesystem, so both run on a
//! background thread and report back through `messages`.

use super::window_layout;
use crate::analysis::jobs::CancellationToken;
use eframe::egui;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use walkers::{Position, Projector};

use crate::app::RidgeCastApp;
use crate::engine::terrain::{
    ElevationSource, RasterBounds, TerrainManager, TerrainTileStatus, TileDeletionReport,
    TileStatusKind, inventory::CachedTile,
};

/// What the mode does, shown when hovering the viewport header.
pub(crate) const MODE_HELP: &str = "\
Tile Manager mode shows every terrain tile RidgeCast has downloaded, outlined \
and colored by state.

Click a tile to select it, Ctrl+drag to lasso several at once, and hold Shift \
to add to the selection. The Tile Manager window lists what each selected tile \
covers, where it came from, and what it costs on disk, and can delete them.

Nodes, links and markers are not selectable while this mode is active, so a \
click always lands on a tile.";

/// Below this on-screen size a tile is too small to read or click reliably, so
/// it is not drawn. Matches the terrain status overlay's own legibility floor.
const MIN_DRAWN_TILE_PX: f32 = 4.0;
/// A tile needs at least this much room before its label is worth drawing.
const MIN_LABELLED_TILE_PX: f32 = 90.0;
const STATUS_REFRESH: Duration = Duration::from_millis(500);
const DETAILS_PER_PAGE: usize = 25;
const MAX_VISIBLE_TILES: usize = 4096;

/// Identity of a tile on the map, stable across inventory refreshes.
///
/// Bounds are held as hundred-thousandths of a degree: the dynamic 3DEP tiles
/// are named from `{:.5}`-formatted edges, so that is exactly the precision at
/// which two references to one tile are guaranteed to agree.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TileKey {
    source: ElevationSource,
    west: i64,
    south: i64,
    east: i64,
    north: i64,
}

impl TileKey {
    fn new(source: ElevationSource, bounds: RasterBounds) -> Self {
        let quantize = |degrees: f64| (degrees * 100_000.0).round() as i64;
        Self {
            source,
            west: quantize(bounds.west),
            south: quantize(bounds.south),
            east: quantize(bounds.east),
            north: quantize(bounds.north),
        }
    }
}

/// A tile as the manager sees it: what is on disk, plus this session's state.
pub struct ManagedTile {
    pub key: TileKey,
    pub source: ElevationSource,
    pub bounds: RasterBounds,
    /// The file backing this tile, absent for one that is still downloading or
    /// whose fetch failed.
    pub cached: Option<Arc<CachedTile>>,
    /// This session's fetch state, absent for a tile that is on disk but has
    /// not been touched since the app started.
    pub status: Option<TileStatusKind>,
}

impl ManagedTile {
    /// How this tile reads on the map and in the list.
    fn appearance(&self) -> (&'static str, egui::Color32) {
        match self.status {
            Some(TileStatusKind::Downloading) => {
                ("downloading", egui::Color32::from_rgb(240, 170, 40))
            }
            Some(TileStatusKind::Failed { .. }) => ("failed", egui::Color32::from_rgb(220, 60, 50)),
            Some(TileStatusKind::NoData) => ("no data upstream", egui::Color32::from_gray(140)),
            Some(TileStatusKind::Ready) => ("loaded", egui::Color32::from_rgb(60, 190, 95)),
            // On disk but untouched this session: usable without a download,
            // which is a different thing from already being decoded in memory.
            None if self.cached.is_some() => {
                ("cached on disk", egui::Color32::from_rgb(70, 160, 220))
            }
            None => ("known", egui::Color32::from_gray(140)),
        }
    }

    fn state_detail(&self) -> String {
        match self.status {
            Some(TileStatusKind::Failed { retry_in_secs }) => {
                format!("failed (auto-retry in {retry_in_secs}s)")
            }
            _ => self.appearance().0.to_string(),
        }
    }

    pub fn file_bytes(&self) -> u64 {
        self.cached.as_ref().map_or(0, |cached| cached.file_bytes)
    }
}

/// Results from the background scan/delete worker.
enum Message {
    Inventory(Arc<Vec<Arc<CachedTile>>>, String),
    Deleted(TileDeletionReport, Arc<Vec<Arc<CachedTile>>>),
}

/// The sources the manager treats as separate layers, in the order the layer
/// list shows them: finest ground resolution first.
pub(crate) const LAYERS: [ElevationSource; 5] = [
    ElevationSource::Us3dep,
    ElevationSource::Us3depS3,
    ElevationSource::Gedtm30,
    ElevationSource::Glo30,
    ElevationSource::LegacyHgt,
];

fn layer_index(source: ElevationSource) -> Option<usize> {
    LAYERS.iter().position(|candidate| *candidate == source)
}

/// What one layer holds, for the layer list's labels.
#[derive(Clone, Copy, Default)]
pub struct LayerTotals {
    pub tiles: usize,
    pub bytes: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SyncKey {
    inventory: u64,
    hidden: u8,
    selection: u64,
    statuses: u64,
}

struct SyncInput {
    disk: Arc<Vec<Arc<CachedTile>>>,
    hidden_layers: HashSet<ElevationSource>,
    selected: Arc<HashSet<TileKey>>,
}

struct PendingSync {
    key: Option<SyncKey>,
    cancel: CancellationToken,
    rx: Receiver<Option<TileSnapshot>>,
}

enum SelectionIntent {
    Clear,
    All,
    Key {
        key: Option<TileKey>,
        toggle: bool,
    },
    Click {
        position: egui::Pos2,
        toggle: bool,
        projector: Projector,
    },
    Polygon {
        points: Vec<egui::Pos2>,
        append: bool,
        projector: Projector,
    },
}

struct PendingSelection {
    rx: Receiver<HashSet<TileKey>>,
    cancel: CancellationToken,
}
impl Drop for PendingSelection {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct ViewKey {
    snapshot: Weak<TileSnapshot>,
    coordinates: [u64; 4],
    rect: [u32; 4],
}

impl PartialEq for ViewKey {
    fn eq(&self, other: &Self) -> bool {
        self.snapshot.ptr_eq(&other.snapshot)
            && self.coordinates == other.coordinates
            && self.rect == other.rect
    }
}

struct VisibleTiles {
    snapshot: Arc<TileSnapshot>,
    entries: Vec<(usize, egui::Rect)>,
    limited: bool,
}

struct PendingView {
    key: ViewKey,
    cancel: CancellationToken,
    rx: Receiver<Option<VisibleTiles>>,
}

impl Drop for PendingSync {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Default)]
struct TileSnapshot {
    tiles: Vec<ManagedTile>,
    layer_totals: [LayerTotals; LAYERS.len()],
    selected: Arc<HashSet<TileKey>>,
    _source_selection: Arc<HashSet<TileKey>>,
    selected_rows: Vec<usize>,
    selected_files: Arc<Vec<Arc<CachedTile>>>,
    selected_bytes: u64,
    deletable: usize,
}

/// Runs only on a worker: index every source before filtering hidden layers, so a cached
/// tile's live status never causes it to be counted twice in the layer totals.
fn build_snapshot(
    input: SyncInput,
    statuses: &[TerrainTileStatus],
    cancel: &CancellationToken,
) -> Option<TileSnapshot> {
    if cancel.is_canceled() {
        return None;
    }
    let mut tiles = Vec::with_capacity(input.disk.len());
    let mut index = HashMap::with_capacity(input.disk.len());
    for (position, cached) in input.disk.iter().enumerate() {
        if position % 128 == 0 && cancel.is_canceled() {
            return None;
        }
        let key = TileKey::new(cached.source, cached.bounds);
        index.insert(key, tiles.len());
        tiles.push(ManagedTile {
            key,
            source: cached.source,
            bounds: cached.bounds,
            cached: Some(Arc::clone(cached)),
            status: None,
        });
    }
    for (position, status) in statuses.iter().enumerate() {
        if position % 128 == 0 && cancel.is_canceled() {
            return None;
        }
        let key = TileKey::new(status.source, status.bounds);
        if let Some(&position) = index.get(&key) {
            tiles[position].status = Some(status.kind);
        } else {
            index.insert(key, tiles.len());
            tiles.push(ManagedTile {
                key,
                source: status.source,
                bounds: status.bounds,
                cached: None,
                status: Some(status.kind),
            });
        }
    }
    let mut result = TileSnapshot::default();
    let mut selected = HashSet::new();
    let mut selected_files = Vec::new();
    for (position, tile) in tiles.into_iter().enumerate() {
        if position % 128 == 0 && cancel.is_canceled() {
            return None;
        }
        if let Some(layer) = layer_index(tile.source) {
            result.layer_totals[layer].tiles += 1;
            result.layer_totals[layer].bytes += tile.file_bytes();
        }
        if input.hidden_layers.contains(&tile.source) {
            continue;
        }
        if input.selected.contains(&tile.key) {
            selected.insert(tile.key);
            result.selected_rows.push(result.tiles.len());
            result.selected_bytes += tile.file_bytes();
            result.deletable += usize::from(tile.cached.is_some());
            if let Some(cached) = &tile.cached {
                selected_files.push(Arc::clone(cached));
            }
        }
        result.tiles.push(tile);
    }
    result.selected = Arc::new(selected);
    result.selected_files = Arc::new(selected_files);
    result._source_selection = input.selected;
    (!cancel.is_canceled()).then_some(result)
}

fn detail_range(page: usize, count: usize) -> std::ops::Range<usize> {
    let last_page = count.saturating_sub(1) / DETAILS_PER_PAGE;
    let start = page.min(last_page) * DETAILS_PER_PAGE;
    start..(start + DETAILS_PER_PAGE).min(count)
}

fn polygon_touches_rect(
    points: &[egui::Pos2],
    rect: egui::Rect,
    cancel: &CancellationToken,
) -> Option<bool> {
    if points.len() < 3 {
        return Some(false);
    }
    let center = rect.center();
    let mut inside = false;
    let mut previous = points[points.len() - 1];
    for (index, &point) in points.iter().enumerate() {
        if index % 128 == 0 && cancel.is_canceled() {
            return None;
        }
        if rect.contains(point) {
            return Some(true);
        }
        if (point.y > center.y) != (previous.y > center.y)
            && center.x
                < (previous.x - point.x) * (center.y - point.y) / (previous.y - point.y) + point.x
        {
            inside = !inside;
        }
        previous = point;
    }
    Some(inside)
}

#[derive(Default)]
pub struct TileManagerState {
    pub active: bool,
    /// The last completed on-disk scan.
    disk: Arc<Vec<Arc<CachedTile>>>,
    disk_revision: u64,
    snapshot: Option<Arc<TileSnapshot>>,
    snapshot_key: Option<SyncKey>,
    pending_sync: Option<PendingSync>,
    status_generation: u64,
    refreshed_at: Option<Instant>,
    selection_revision: u64,
    selection_intents: VecDeque<SelectionIntent>,
    pending_selection: Option<PendingSelection>,
    view_key: Option<ViewKey>,
    visible: Option<Arc<VisibleTiles>>,
    pending_view: Option<PendingView>,
    detail_page: usize,
    /// Layers switched off in the layer list. Held as the hidden set rather
    /// than the shown one so the default — everything visible — needs no
    /// initialization.
    ///
    /// Three of the four sources publish 1° tiles on the same grid, so with all
    /// of them shown a click has several equally good answers. Switching the
    /// others off is what makes a click mean one particular tile.
    hidden_layers: HashSet<ElevationSource>,
    selected: Arc<HashSet<TileKey>>,
    messages: Option<Receiver<Message>>,
    /// A scan or deletion is running; further requests are refused until it
    /// finishes so two workers cannot publish conflicting inventories.
    busy: bool,
    /// Outcome of the last scan or deletion, for the window.
    report: Option<String>,
    /// Set while the delete confirmation is open, holding what it will remove.
    pending_delete: Option<PendingDelete>,
}

/// A deletion waiting on the user's confirmation.
pub struct PendingDelete {
    tiles: Arc<Vec<Arc<CachedTile>>>,
    bytes: u64,
    key: SyncKey,
}

impl Drop for TileManagerState {
    fn drop(&mut self) {
        let pending = self.pending_sync.take();
        if let Some(pending) = &pending {
            pending.cancel.cancel();
        }
        let snapshot = self.snapshot.take();
        let disk = std::mem::take(&mut self.disk);
        let selected = std::mem::take(&mut self.selected);
        let messages = self.messages.take();
        let deletion = self.pending_delete.take();
        let intents = std::mem::take(&mut self.selection_intents);
        let pending_selection = self.pending_selection.take();
        let pending_view = self.pending_view.take();
        if let Some(pending) = &pending_view {
            pending.cancel.cancel();
        }
        let visible = self.visible.take();
        rayon::spawn(move || {
            drop((
                pending,
                snapshot,
                disk,
                selected,
                messages,
                deletion,
                intents,
                pending_selection,
                pending_view,
                visible,
            ))
        });
    }
}

impl TileManagerState {
    pub fn is_selected(&self, key: TileKey) -> bool {
        self.selected.contains(&key)
    }

    pub fn selection_count(&self) -> usize {
        self.selected.len()
    }

    /// Enters or leaves the mode. Leaving drops the selection, so re-entering
    /// never starts with a stale one highlighted.
    pub fn set_active(&mut self, active: bool) {
        self.active = active;
        if !active {
            if let Some(pending) = &self.pending_sync {
                pending.cancel.cancel();
            }
            let pending_view = self.pending_view.take();
            if let Some(pending) = &pending_view {
                pending.cancel.cancel();
            }
            let visible = self.visible.take();
            self.view_key = None;
            rayon::spawn(move || drop((pending_view, visible)));
            self.enqueue_selection(SelectionIntent::Clear);
            if let Some(pending) = self.pending_delete.take() {
                rayon::spawn(move || drop(pending));
            }
        }
    }

    /// Polls prepared inventory without locking terrain or rebuilding it on the UI thread.
    /// Live status reads and the complete merge run at most twice a second on a worker.
    pub fn sync(&mut self, terrain: &Arc<TerrainManager>, ctx: &egui::Context) {
        self.poll_selection(ctx);
        self.sync_with(Instant::now(), ctx, |input, cancel| {
            let terrain = Arc::clone(terrain);
            let ctx = ctx.clone();
            let (tx, rx) = channel();
            rayon::spawn(move || {
                let result = if cancel.is_canceled() {
                    None
                } else {
                    let statuses = terrain.tile_statuses();
                    build_snapshot(input, &statuses, &cancel)
                };
                let _ = tx.send(result);
                ctx.request_repaint();
            });
            rx
        });
    }

    fn sync_with(
        &mut self,
        now: Instant,
        ctx: &egui::Context,
        launch: impl FnOnce(SyncInput, CancellationToken) -> Receiver<Option<TileSnapshot>>,
    ) {
        if self.pending_sync.is_none()
            && self
                .refreshed_at
                .is_none_or(|at| now.duration_since(at) >= STATUS_REFRESH)
        {
            self.status_generation = self.status_generation.wrapping_add(1);
            self.refreshed_at = Some(now);
        }
        let key = self.current_key();
        if let Some(pending) = &self.pending_sync
            && pending.key != Some(key)
        {
            pending.cancel.cancel();
        }
        let completed =
            self.pending_sync
                .as_ref()
                .and_then(|pending| match pending.rx.try_recv() {
                    Ok(result) => Some(result),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(None),
                    Err(std::sync::mpsc::TryRecvError::Empty) => None,
                });
        if let Some(result) = completed {
            let pending = self
                .pending_sync
                .take()
                .expect("a completed sync has a worker");
            if pending.key == Some(key)
                && !pending.cancel.is_canceled()
                && self.pending_selection.is_none()
                && self.selection_intents.is_empty()
            {
                if let Some(result) = result {
                    let snapshot = Arc::new(result);
                    let old_selection =
                        std::mem::replace(&mut self.selected, Arc::clone(&snapshot.selected));
                    rayon::spawn(move || drop(old_selection));
                    let old = self.snapshot.replace(snapshot);
                    self.snapshot_key = Some(key);
                    if let Some(old) = old {
                        self.retire_snapshot(old, ctx);
                    }
                }
            } else if let Some(result) = result {
                self.retire_snapshot(Arc::new(result), ctx);
            }
        }
        if self.snapshot_key != Some(key)
            && self.pending_sync.is_none()
            && self.pending_selection.is_none()
            && self.selection_intents.is_empty()
        {
            let cancel = CancellationToken::new();
            let input = SyncInput {
                disk: Arc::clone(&self.disk),
                selected: Arc::clone(&self.selected),
                hidden_layers: self.hidden_layers.clone(),
            };
            self.pending_sync = Some(PendingSync {
                key: Some(key),
                rx: launch(input, cancel.clone()),
                cancel,
            });
        }
        ctx.request_repaint_after(STATUS_REFRESH);
    }

    fn retire_snapshot(&mut self, old: Arc<TileSnapshot>, ctx: &egui::Context) {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        rayon::spawn(move || {
            drop(old);
            let _ = tx.send(None);
            ctx.request_repaint();
        });
        self.pending_sync = Some(PendingSync {
            key: None,
            rx,
            cancel: CancellationToken::new(),
        });
    }

    fn current_key(&self) -> SyncKey {
        SyncKey {
            inventory: self.disk_revision,
            hidden: LAYERS.iter().enumerate().fold(0, |mask, (index, source)| {
                mask | (u8::from(self.hidden_layers.contains(source)) << index)
            }),
            selection: self.selection_revision,
            statuses: self.status_generation,
        }
    }

    fn same_selection_inputs(a: SyncKey, b: SyncKey) -> bool {
        a.inventory == b.inventory && a.hidden == b.hidden && a.selection == b.selection
    }

    fn details_current(&self) -> bool {
        self.pending_selection.is_none()
            && self.selection_intents.is_empty()
            && self
                .snapshot_key
                .is_some_and(|key| Self::same_selection_inputs(key, self.current_key()))
    }

    fn confirmation_current(&self, key: SyncKey) -> bool {
        self.details_current() && Self::same_selection_inputs(key, self.current_key())
    }

    fn tiles(&self) -> &[ManagedTile] {
        self.snapshot
            .as_ref()
            .map_or(&[], |snapshot| &snapshot.tiles)
    }

    fn visible_tiles(
        &mut self,
        projector: &Projector,
        rect: egui::Rect,
        ctx: &egui::Context,
    ) -> Option<Arc<VisibleTiles>> {
        let snapshot = self.snapshot.as_ref()?.clone();
        let center = projector.unproject(rect.center().to_vec2());
        let corner = projector.unproject(rect.left_top().to_vec2());
        let key = ViewKey {
            snapshot: Arc::downgrade(&snapshot),
            coordinates: [
                center.x().to_bits(),
                center.y().to_bits(),
                corner.x().to_bits(),
                corner.y().to_bits(),
            ],
            rect: [
                rect.min.x.to_bits(),
                rect.min.y.to_bits(),
                rect.max.x.to_bits(),
                rect.max.y.to_bits(),
            ],
        };
        if self.view_key.as_ref() != Some(&key) {
            self.view_key = Some(ViewKey {
                snapshot: key.snapshot.clone(),
                coordinates: key.coordinates,
                rect: key.rect,
            });
            if let Some(old) = self.visible.take() {
                rayon::spawn(move || drop(old));
            }
            if let Some(pending) = &self.pending_view {
                pending.cancel.cancel();
            }
        }
        let finished = self
            .pending_view
            .as_ref()
            .and_then(|pending| match pending.rx.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(None),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
            });
        if let Some(result) = finished {
            let pending = self.pending_view.take().expect("completed view has worker");
            if pending.key == key && !pending.cancel.is_canceled() {
                self.visible = result.map(Arc::new);
            } else if let Some(result) = result {
                rayon::spawn(move || drop(result));
            }
        }
        if self.visible.is_none() && self.pending_view.is_none() {
            let cancel = CancellationToken::new();
            let worker_cancel = cancel.clone();
            let projector = projector.clone();
            let ctx = ctx.clone();
            let (tx, rx) = channel();
            rayon::spawn(move || {
                let mut entries = Vec::new();
                let mut limited = false;
                for (index, tile) in snapshot.tiles.iter().enumerate() {
                    if index % 128 == 0 && worker_cancel.is_canceled() {
                        let _ = tx.send(None);
                        ctx.request_repaint();
                        return;
                    }
                    let tile_rect = tile_rect(tile.bounds, &projector);
                    if !tile_rect.intersects(rect)
                        || tile_rect.width() < MIN_DRAWN_TILE_PX
                        || tile_rect.height() < MIN_DRAWN_TILE_PX
                    {
                        continue;
                    }
                    if entries.len() == MAX_VISIBLE_TILES {
                        limited = true;
                        break;
                    }
                    entries.push((index, tile_rect));
                }
                let _ = tx.send(Some(VisibleTiles {
                    snapshot,
                    entries,
                    limited,
                }));
                ctx.request_repaint();
            });
            self.pending_view = Some(PendingView { key, cancel, rx });
        }
        self.visible.clone()
    }

    pub fn layer_totals(&self, source: ElevationSource) -> LayerTotals {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| layer_index(source).map(|index| snapshot.layer_totals[index]))
            .unwrap_or_default()
    }

    fn selection_changed(&mut self) {
        self.selection_revision = self.selection_revision.wrapping_add(1);
        self.detail_page = 0;
    }

    fn enqueue_selection(&mut self, intent: SelectionIntent) {
        self.selection_changed();
        self.selection_intents.push_back(intent);
    }

    fn poll_selection(&mut self, ctx: &egui::Context) {
        if let Some(pending) = &self.pending_selection {
            match pending.rx.try_recv() {
                Ok(selected) => {
                    self.pending_selection = None;
                    let old = std::mem::replace(&mut self.selected, Arc::new(selected));
                    rayon::spawn(move || drop(old));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.pending_selection = None;
                    self.report =
                        Some("Tile selection stopped unexpectedly. Please select again.".into());
                }
            }
        }
        if self.selection_intents.is_empty() {
            return;
        }
        // Bound the amount of work and ownership transferred by one UI frame.
        let mut intents = Vec::new();
        for _ in 0..256 {
            if let Some(intent) = self.selection_intents.pop_front() {
                intents.push(intent);
            } else {
                break;
            }
        }
        let snapshot = self.snapshot.clone();
        let selected = Arc::clone(&self.selected);
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        rayon::spawn(move || {
            let mut updated = HashSet::with_capacity(selected.len());
            for (index, key) in selected.iter().enumerate() {
                if index % 128 == 0 && worker_cancel.is_canceled() {
                    return;
                }
                updated.insert(*key);
            }
            let mut selected = updated;
            let tiles = snapshot
                .as_ref()
                .map_or(&[][..], |snapshot| snapshot.tiles.as_slice());
            for intent in intents {
                if worker_cancel.is_canceled() {
                    return;
                }
                match intent {
                    SelectionIntent::Clear => selected.clear(),
                    SelectionIntent::All => {
                        selected.clear();
                        for (index, tile) in tiles.iter().enumerate() {
                            if index % 128 == 0 && worker_cancel.is_canceled() {
                                return;
                            }
                            selected.insert(tile.key);
                        }
                    }
                    SelectionIntent::Click {
                        position,
                        toggle,
                        projector,
                    } => {
                        let mut hit: Option<(TileKey, f32)> = None;
                        for (index, tile) in tiles.iter().enumerate() {
                            if index % 128 == 0 && worker_cancel.is_canceled() {
                                return;
                            }
                            let rect = tile_rect(tile.bounds, &projector);
                            let area = rect.width() * rect.height();
                            if rect.contains(position)
                                && hit
                                    .as_ref()
                                    .is_none_or(|(_, previous)| area.total_cmp(previous).is_lt())
                            {
                                hit = Some((tile.key, area));
                            }
                        }
                        let hit = hit.map(|(key, _)| key);
                        match (hit, toggle) {
                            (Some(key), true) => {
                                if !selected.remove(&key) {
                                    selected.insert(key);
                                }
                            }
                            (Some(key), false) => {
                                selected.clear();
                                selected.insert(key);
                            }
                            (None, false) => selected.clear(),
                            (None, true) => {}
                        }
                    }
                    SelectionIntent::Key { key, toggle } => match (key, toggle) {
                        (Some(key), true) => {
                            if !selected.remove(&key) {
                                selected.insert(key);
                            }
                        }
                        (Some(key), false) => {
                            selected.clear();
                            selected.insert(key);
                        }
                        (None, false) => selected.clear(),
                        (None, true) => {}
                    },
                    SelectionIntent::Polygon {
                        points,
                        append,
                        projector,
                    } => {
                        if !append {
                            selected.clear();
                        }
                        for (index, tile) in tiles.iter().enumerate() {
                            if index % 128 == 0 && worker_cancel.is_canceled() {
                                return;
                            }
                            let rect = tile_rect(tile.bounds, &projector);
                            match polygon_touches_rect(&points, rect, &worker_cancel) {
                                Some(true) => {
                                    selected.insert(tile.key);
                                }
                                Some(false) => {}
                                None => return,
                            }
                        }
                    }
                }
            }
            let _ = tx.send(selected);
            ctx.request_repaint();
        });
        self.pending_selection = Some(PendingSelection { rx, cancel });
    }

    pub fn is_layer_shown(&self, source: ElevationSource) -> bool {
        !self.hidden_layers.contains(&source)
    }

    pub fn set_layer_shown(&mut self, source: ElevationSource, shown: bool) {
        if shown {
            self.hidden_layers.remove(&source);
        } else {
            self.hidden_layers.insert(source);
        }
    }

    /// Shows `source` alone, which is how a click gets an unambiguous answer
    /// where several sources tile the same ground.
    pub fn solo_layer(&mut self, source: ElevationSource) {
        self.hidden_layers = LAYERS
            .into_iter()
            .filter(|candidate| *candidate != source)
            .collect();
    }

    pub fn show_all_layers(&mut self) {
        self.hidden_layers.clear();
    }

    pub fn clear_selection(&mut self) {
        self.enqueue_selection(SelectionIntent::Clear);
    }

    /// Selects every tile in the shown layers, on screen or not. A hidden
    /// layer's tiles are not in `tiles`, so they are left alone.
    pub fn select_all_shown(&mut self) {
        self.enqueue_selection(SelectionIntent::All);
    }

    /// Selects (or with `append`, adds) every tile the lasso touches.
    ///
    /// A tile counts as touched when its center falls inside the polygon or the
    /// polygon passes through it, so both gestures work: circling a group of
    /// small tiles, and scribbling inside one tile far larger than the viewport.
    pub fn select_in_polygon(
        &mut self,
        polygon: Vec<egui::Pos2>,
        append: bool,
        projector: &Projector,
    ) {
        self.enqueue_selection(SelectionIntent::Polygon {
            points: polygon,
            append,
            projector: projector.clone(),
        });
    }

    /// Applies a click at `position`. Returns whether anything changed.
    ///
    /// Ctrl toggles one tile in or out of the selection, matching how the map
    /// already treats a Ctrl+click on a node. A plain click replaces it, and a
    /// click on bare map clears it.
    pub fn click(&mut self, position: egui::Pos2, toggle: bool, projector: &Projector) -> bool {
        self.enqueue_selection(SelectionIntent::Click {
            position,
            toggle,
            projector: projector.clone(),
        });
        true
    }

    /// The tile under `position`, preferring the smallest one when several
    /// overlap — sources cover the same ground at different tile sizes, and the
    /// finer tile is the one the user is pointing at.
    pub fn tile_at(&self, position: egui::Pos2, projector: &Projector) -> Option<TileKey> {
        self.tiles()
            .iter()
            .map(|tile| (tile.key, tile_rect(tile.bounds, projector)))
            .filter(|(_, rect)| rect.contains(position))
            .min_by(|(_, a), (_, b)| (a.width() * a.height()).total_cmp(&(b.width() * b.height())))
            .map(|(key, _)| key)
    }

    /// Kicks off an inventory scan on a background thread; ignored while another is running.
    pub fn request_scan(&mut self, terrain: Arc<TerrainManager>, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        self.busy = true;
        let (sender, receiver) = channel();
        self.messages = Some(receiver);
        let ctx = ctx.clone();
        spawn_worker("tile-manager-scan", move || {
            let tiles = Arc::new(arc_tiles(terrain.cached_tiles()));
            let report = describe_inventory(&tiles);
            (Message::Inventory(tiles, report), sender, ctx)
        });
    }

    /// Deletes `tiles` on a worker, then rescans. No-op while busy or with nothing to delete.
    fn start_delete(
        &mut self,
        tiles: Arc<Vec<Arc<CachedTile>>>,
        terrain: Arc<TerrainManager>,
        ctx: &egui::Context,
    ) {
        if self.busy || tiles.is_empty() {
            return;
        }
        self.busy = true;
        let (sender, receiver) = channel();
        self.messages = Some(receiver);
        let ctx = ctx.clone();
        spawn_worker("tile-manager-delete", move || {
            let owned: Vec<CachedTile> = tiles.iter().map(|tile| (**tile).clone()).collect();
            let report = terrain.delete_cached_tiles(&owned);
            // Rescan rather than subtract the deleted files: another part of
            // the app may have downloaded or evicted tiles meanwhile, and the
            // walk is what makes the readout true rather than merely plausible.
            let remaining = Arc::new(arc_tiles(terrain.cached_tiles()));
            (Message::Deleted(report, remaining), sender, ctx)
        });
    }

    /// Drains whatever the worker has finished. Returns whether the UI needs a
    /// repaint because something arrived.
    fn poll(&mut self) -> bool {
        let Some(receiver) = self.messages.as_ref() else {
            return false;
        };
        let message = match receiver.try_recv() {
            Ok(message) => message,
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
            // The worker never started or died without answering; free the buttons again.
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.messages = None;
                self.busy = false;
                self.report = Some("The tile scan stopped unexpectedly. Try Rescan.".to_string());
                return true;
            }
        };
        self.messages = None;
        self.busy = false;
        match message {
            Message::Inventory(tiles, report) => {
                self.report = Some(report);
                self.replace_inventory(tiles);
            }
            Message::Deleted(report, remaining) => {
                self.report = Some(describe_deletion(&report));
                self.replace_inventory(remaining);
            }
        }
        true
    }

    fn replace_inventory(&mut self, tiles: Arc<Vec<Arc<CachedTile>>>) {
        let old = std::mem::replace(&mut self.disk, tiles);
        self.disk_revision = self.disk_revision.wrapping_add(1);
        rayon::spawn(move || drop(old));
    }
}

/// Runs `work` on a named thread, sends its message, and wakes the UI. If the thread cannot be
/// spawned the sender is dropped with it, and `poll` sees the disconnect and clears `busy`.
fn spawn_worker(
    name: &str,
    work: impl FnOnce() -> (Message, Sender<Message>, egui::Context) + Send + 'static,
) {
    let spawned = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let (message, sender, ctx) = work();
            let _ = sender.send(message);
            ctx.request_repaint();
        });
    if let Err(error) = spawned {
        eprintln!("[TileManager] Could not start the {name} thread: {error}");
    }
}

fn arc_tiles(tiles: Vec<CachedTile>) -> Vec<Arc<CachedTile>> {
    tiles.into_iter().map(Arc::new).collect()
}

fn describe_inventory(tiles: &[Arc<CachedTile>]) -> String {
    let bytes: u64 = tiles.iter().map(|tile| tile.file_bytes).sum();
    format!(
        "{} tile{} on disk, {}.",
        tiles.len(),
        if tiles.len() == 1 { "" } else { "s" },
        crate::engine::disk_cache::format_bytes(bytes)
    )
}

fn describe_deletion(report: &TileDeletionReport) -> String {
    let mut text = format!(
        "Deleted {} tile{}, freeing {}.",
        report.deleted_files,
        if report.deleted_files == 1 { "" } else { "s" },
        crate::engine::disk_cache::format_bytes(report.freed_bytes)
    );
    if !report.errors.is_empty() {
        text.push_str(&format!(
            " {} could not be removed: {}",
            report.errors.len(),
            report.errors.join("; ")
        ));
    }
    text
}

/// Screen rectangle covered by a tile's geographic bounds.
fn tile_rect(bounds: RasterBounds, projector: &Projector) -> egui::Rect {
    let north_west = projector
        .project(Position::new(bounds.west, bounds.north))
        .to_pos2();
    let south_east = projector
        .project(Position::new(bounds.east, bounds.south))
        .to_pos2();
    egui::Rect::from_min_max(north_west, south_east)
}

/// Draws every tile that intersects the viewport, and handles clicks on them.
///
/// Runs before the lasso so the lasso outline stays on top of the tiles it is
/// gathering.
pub(crate) fn draw_and_handle_clicks(
    state: &mut TileManagerState,
    ui: &egui::Ui,
    response: &egui::Response,
    projector: &Projector,
) {
    let viewport = response.rect;
    let Some(visible_tiles) = state.visible_tiles(projector, viewport, ui.ctx()) else {
        return;
    };
    let hovered = response.hover_pos().and_then(|position| {
        visible_tiles
            .entries
            .iter()
            .filter(|(_, rect)| rect.contains(position))
            .min_by(|(_, a), (_, b)| (a.width() * a.height()).total_cmp(&(b.width() * b.height())))
            .map(|(index, _)| visible_tiles.snapshot.tiles[*index].key)
    });
    if response.clicked() {
        state.enqueue_selection(SelectionIntent::Key {
            key: hovered,
            toggle: ui.input(|i| i.modifiers.ctrl),
        });
        ui.ctx().request_repaint();
    }
    let mut any_downloading = false;

    for &(index, rect) in &visible_tiles.entries {
        let tile = &visible_tiles.snapshot.tiles[index];
        let (_, color) = tile.appearance();
        any_downloading |= tile.status == Some(TileStatusKind::Downloading);

        let selected = state.is_selected(tile.key);
        let is_hovered = hovered == Some(tile.key);
        let fill_alpha = if selected {
            70
        } else if is_hovered {
            50
        } else {
            26
        };
        let stroke_width = if selected {
            3.0
        } else if is_hovered {
            2.0
        } else {
            1.0
        };
        // Painted as two passes so the fill can be translucent while the
        // outline stays fully opaque and readable over any basemap.
        ui.painter().rect_filled(
            rect,
            0.0,
            egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), fill_alpha),
        );
        ui.painter().rect_stroke(
            rect,
            0.0,
            egui::Stroke::new(stroke_width, color),
            egui::StrokeKind::Inside,
        );
        if selected {
            // A second inset outline reads as "picked" independently of the
            // state color, which is already carrying its own meaning.
            ui.painter().rect_stroke(
                rect.shrink(3.0),
                0.0,
                egui::Stroke::new(1.0, egui::Color32::WHITE),
                egui::StrokeKind::Inside,
            );
        }

        // Measured on the visible part, so a tile mostly off-screen does not
        // get a label that spills past the viewport edge.
        let visible = rect.intersect(viewport);
        if visible.width() >= MIN_LABELLED_TILE_PX && visible.height() >= MIN_LABELLED_TILE_PX {
            let label = match tile.cached.as_ref() {
                Some(cached) => format!(
                    "{} · {}",
                    tile.source.label(),
                    crate::engine::disk_cache::format_bytes(cached.file_bytes)
                ),
                None => format!("{} · {}", tile.source.label(), tile.state_detail()),
            };
            // Anchored inside the visible part of the tile, not its true
            // corner: a 1° tile at street zoom is many screens wide, and a
            // label pinned to its off-screen corner never appears.
            let anchor = visible.left_top() + egui::vec2(6.0, 5.0);
            // Shadowed rather than boxed: a filled label plate over every tile
            // would hide more of the map than the label is worth.
            ui.painter().text(
                anchor + egui::vec2(1.0, 1.0),
                egui::Align2::LEFT_TOP,
                &label,
                egui::FontId::proportional(12.0),
                egui::Color32::from_black_alpha(210),
            );
            ui.painter().text(
                anchor,
                egui::Align2::LEFT_TOP,
                &label,
                egui::FontId::proportional(12.0),
                egui::Color32::WHITE,
            );
        }
    }
    if visible_tiles.limited {
        ui.painter().text(
            viewport.left_bottom() + egui::vec2(8.0, -8.0),
            egui::Align2::LEFT_BOTTOM,
            "Some terrain tiles are hidden; zoom in for more detail",
            egui::FontId::proportional(11.0),
            egui::Color32::WHITE,
        );
    }

    if any_downloading {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(500));
    }
}

/// Draws the mode header over the top of the viewport. Returns true when the
/// user asked to leave the mode.
pub(crate) fn show_mode_header(ui: &egui::Ui, viewport: egui::Rect) -> bool {
    let mut exit = false;
    egui::Area::new(egui::Id::new("tile_manager_header"))
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(viewport.center().x, viewport.top() + 10.0))
        // Pivot rather than a hand-computed offset: the header is as wide as
        // its contents, which the button's text length decides.
        .pivot(egui::Align2::CENTER_TOP)
        .constrain_to(viewport)
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style())
                .fill(ui.style().visuals.window_fill.gamma_multiply(0.94))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("🗺 Tile Manager Mode")
                                .heading()
                                .strong(),
                        )
                        .on_hover_text(MODE_HELP);
                        ui.add_space(8.0);
                        exit = ui
                            .button("Exit Tile Manager")
                            .on_hover_text("Return to normal map interaction.")
                            .clicked();
                    });
                });
        });
    exit
}

impl RidgeCastApp {
    /// Turns the mode on or off, refreshing the inventory on the way in so the
    /// map shows what is on disk rather than only what this session has touched.
    pub(crate) fn set_tile_manager_mode(&mut self, active: bool, ctx: &egui::Context) {
        if self.tile_manager.active == active {
            return;
        }
        self.tile_manager.set_active(active);
        if active {
            self.set_map_dimension(super::map_3d::MapDimension::TwoD, ctx);
            // Tile selection and node selection would otherwise both be visible
            // while only one of them responds to anything.
            self.selection.selected_nodes.clear();
            self.tile_manager
                .request_scan(self.terrain_manager.clone(), ctx);
        }
    }

    /// Applies a finished scan or delete from the worker; call once per frame, on the UI thread.
    pub(crate) fn poll_tile_manager(&mut self, ctx: &egui::Context) {
        if self.tile_manager.poll() {
            ctx.request_repaint();
        }
    }

    pub(crate) fn show_tile_manager_window(&mut self, ui: &mut egui::Ui) {
        if !self.tile_manager.active {
            return;
        }
        let mut stay_open = true;
        window_layout::fit_to_contents(
            egui::Window::new("Tile Manager")
                .open(&mut stay_open)
                .collapsible(true)
                .resizable(true)
                .default_width(440.0),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                super::tool_guides::button(ui, super::tool_guides::ToolGuide::TileManager);
                self.tile_manager_body(ui);
            })
        });
        if !stay_open {
            let ctx = ui.ctx().clone();
            self.set_tile_manager_mode(false, &ctx);
        }
        self.show_tile_delete_confirm(ui);
    }

    /// The layer list: which sources are drawn, and therefore which ones a
    /// click or lasso can land on.
    fn tile_manager_layers(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Layers").on_hover_text(
                "Terrain sources overlap — three of them publish 1° tiles on the \
                 same grid. Only shown layers are drawn and selectable, so switch \
                 the others off to work with one source at a time.",
            );
            if ui
                .add_enabled(
                    LAYERS
                        .iter()
                        .any(|source| !self.tile_manager.is_layer_shown(*source)),
                    egui::Button::new("Show all").small(),
                )
                .on_disabled_hover_text("All terrain layers are already visible.")
                .on_hover_text("Show every terrain source layer on the map.")
                .clicked()
            {
                self.tile_manager.show_all_layers();
            }
        });

        for source in LAYERS {
            let totals = self.tile_manager.layer_totals(source);
            let mut shown = self.tile_manager.is_layer_shown(source);
            ui.horizontal(|ui| {
                let label = if totals.tiles == 0 {
                    format!("{} — none", source.label())
                } else {
                    format!(
                        "{} — {} tile{} · {}",
                        source.label(),
                        totals.tiles,
                        if totals.tiles == 1 { "" } else { "s" },
                        crate::engine::disk_cache::format_bytes(totals.bytes),
                    )
                };
                if ui
                    .add_enabled(totals.tiles > 0, egui::Checkbox::new(&mut shown, label))
                    .on_disabled_hover_text("There are no cached tiles for this source.")
                    .on_hover_text("Show or hide this terrain source layer on the map.")
                    .changed()
                {
                    self.tile_manager.set_layer_shown(source, shown);
                }
                if ui
                    .add_enabled(totals.tiles > 0, egui::Button::new("Only").small())
                    .on_disabled_hover_text("There are no tiles to isolate for this source.")
                    .on_hover_text("Show just this layer, hiding the rest.")
                    .clicked()
                {
                    self.tile_manager.solo_layer(source);
                }
            });
        }
    }

    fn tile_manager_body(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let busy = self.tile_manager.busy;

        ui.horizontal(|ui| {
            if ui
                .add_enabled(!busy, egui::Button::new("🔄 Rescan"))
                .on_disabled_hover_text(
                    "Wait for the current cache task to finish before rescanning.",
                )
                .on_hover_text("Re-read the terrain cache directory from disk.")
                .clicked()
            {
                self.tile_manager
                    .request_scan(self.terrain_manager.clone(), &ctx);
            }
            if ui
                .add_enabled(!busy, egui::Button::new("Select all"))
                .on_disabled_hover_text(
                    "Wait for the current cache task to finish before selecting tiles.",
                )
                .on_hover_text(
                    "Select every tile in the shown layers, not just the ones on screen.",
                )
                .clicked()
            {
                self.tile_manager.select_all_shown();
                ctx.request_repaint();
            }
            if ui
                .add_enabled(
                    self.tile_manager.selection_count() > 0
                        || self.tile_manager.pending_selection.is_some()
                        || !self.tile_manager.selection_intents.is_empty(),
                    egui::Button::new("Deselect all"),
                )
                .on_disabled_hover_text("Select tiles first to clear a selection.")
                .on_hover_text("Clear the current tile selection without deleting any files.")
                .clicked()
            {
                self.tile_manager.clear_selection();
                ctx.request_repaint();
            }
        });
        if busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading the terrain cache…");
            });
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        } else if let Some(report) = self.tile_manager.report.as_ref() {
            ui.label(egui::RichText::new(report).weak());
        }

        ui.separator();
        self.tile_manager_layers(ui);
        ui.separator();

        if !self.tile_manager.details_current() {
            ui.label("Updating selected tile details…");
            return;
        }
        let Some(snapshot) = self.tile_manager.snapshot.clone() else {
            ui.label("Updating tile inventory…");
            return;
        };
        if snapshot.selected_rows.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(16.0);
                ui.label(egui::RichText::new("No tiles selected").italics().weak());
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "Click a tile on the map, or Ctrl+drag a lasso around several.",
                    )
                    .weak(),
                );
                ui.add_space(16.0);
            });
            return;
        }

        let selected_bytes = snapshot.selected_bytes;
        let deletable = snapshot.deletable;
        ui.label(format!(
            "{} selected · {} on disk",
            snapshot.selected_rows.len(),
            crate::engine::disk_cache::format_bytes(selected_bytes)
        ));

        let delete_clicked = ui
            .add_enabled(
                deletable > 0 && !busy,
                egui::Button::new(format!("🗑 Delete {deletable} tile(s) from disk")),
            )
            .on_hover_text(
                "Removes the cached files. Calculations may need to download the data again; \
                 this requires an enabled, available source and online access.",
            )
            .on_disabled_hover_text(
                "Nothing in this selection is on disk yet — a tile that is still \
                 downloading or that failed has no file to delete.",
            )
            .clicked();

        ui.separator();
        let range = detail_range(self.tile_manager.detail_page, snapshot.selected_rows.len());
        if snapshot.selected_rows.len() > DETAILS_PER_PAGE {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(range.start > 0, egui::Button::new("Previous"))
                    .on_disabled_hover_text("You are on the first page of selected tiles.")
                    .on_hover_text("Show the previous page of selected tile details.")
                    .clicked()
                {
                    self.tile_manager.detail_page = range.start / DETAILS_PER_PAGE - 1;
                }
                ui.label(format!(
                    "{}–{} of {}",
                    range.start + 1,
                    range.end,
                    snapshot.selected_rows.len()
                ));
                if ui
                    .add_enabled(
                        range.end < snapshot.selected_rows.len(),
                        egui::Button::new("Next"),
                    )
                    .on_disabled_hover_text("There are no more selected tiles to display.")
                    .on_hover_text("Show the next page of selected tile details.")
                    .clicked()
                {
                    self.tile_manager.detail_page = range.start / DETAILS_PER_PAGE + 1;
                }
            });
        }
        for &row in &snapshot.selected_rows[range] {
            show_tile_details(ui, &snapshot.tiles[row], self.unit_system);
        }

        if delete_clicked {
            let tiles = Arc::clone(&snapshot.selected_files);
            let bytes = snapshot.selected_bytes;
            let key = self.tile_manager.current_key();
            if let Some(old) =
                self.tile_manager
                    .pending_delete
                    .replace(PendingDelete { tiles, bytes, key })
            {
                rayon::spawn(move || drop(old));
            }
        }
    }

    /// Modal-style confirmation for `pending_delete`. Nothing is removed until Delete is clicked;
    /// closing the window by any other route discards the pending request. The deletion itself
    /// runs on a worker.
    fn show_tile_delete_confirm(&mut self, ui: &mut egui::Ui) {
        let invalid = self
            .tile_manager
            .pending_delete
            .as_ref()
            .is_some_and(|pending| !self.tile_manager.confirmation_current(pending.key));
        if invalid {
            if let Some(pending) = self.tile_manager.pending_delete.take() {
                rayon::spawn(move || drop(pending));
            }
            self.tile_manager.report =
                Some("Tile selection changed; review it again before deleting.".into());
            return;
        }
        let Some(pending) = self.tile_manager.pending_delete.as_ref() else {
            return;
        };
        let (count, bytes) = (pending.tiles.len(), pending.bytes);
        let ctx = ui.ctx().clone();
        let mut confirmed = false;
        let mut close = false;
        let mut open = true;
        window_layout::fit_to_contents(
            egui::Window::new("Delete Cached Tiles")
                .open(&mut open)
                .default_width(460.0)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0)),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body_with_footer(
                ui,
                |ui| {
                    ui.label(format!(
                        "Delete {count} cached tile{} from disk, freeing {}?",
                        if count == 1 { "" } else { "s" },
                        crate::engine::disk_cache::format_bytes(bytes)
                    ));
                    ui.label(
                        egui::RichText::new(
                            "Coverage and link calculations that need this terrain will \
                         download it again.",
                        )
                        .weak(),
                    );
                },
                |ui| {
                    ui.horizontal(|ui| {
                        if ui
                            .button("Delete")
                            .on_hover_text(
                                "Permanently delete the selected cached terrain tiles from disk",
                            )
                            .clicked()
                        {
                            confirmed = true;
                            close = true;
                        }
                        if ui
                            .button("Cancel")
                            .on_hover_text("Close this confirmation without deleting files")
                            .clicked()
                        {
                            close = true;
                        }
                    });
                },
            )
        });

        if (!open || close)
            && let Some(pending) = self.tile_manager.pending_delete.take()
        {
            if confirmed {
                self.tile_manager
                    .start_delete(pending.tiles, self.terrain_manager.clone(), &ctx);
            } else {
                rayon::spawn(move || drop(pending));
            }
        }
    }
}

fn show_tile_details(ui: &mut egui::Ui, tile: &ManagedTile, units: crate::app::units::UnitSystem) {
    let (_, color) = tile.appearance();
    ui.group(|ui| {
        ui.horizontal(|ui| {
            ui.colored_label(color, "⏺");
            ui.label(egui::RichText::new(tile.source.label()).strong());
            ui.label(egui::RichText::new(tile.state_detail()).weak());
        });
        egui::Grid::new(egui::Id::new(("tile_details", tile.key)))
            .num_columns(2)
            .spacing([12.0, 2.0])
            .show(ui, |ui| {
                let bounds = tile.bounds;
                ui.label("Coordinates");
                ui.label(format!(
                    "{} … {}   {} … {}",
                    format_latitude(bounds.south),
                    format_latitude(bounds.north),
                    format_longitude(bounds.west),
                    format_longitude(bounds.east),
                ));
                ui.end_row();

                match tile.cached.as_ref() {
                    Some(cached) => {
                        let (width_m, height_m) = cached.ground_size_m();
                        ui.label("Map size");
                        ui.label(format!(
                            "{:.3}° × {:.3}° ({} × {})",
                            bounds.width_degrees().abs(),
                            bounds.height_degrees().abs(),
                            units.distance(width_m),
                            units.distance(height_m),
                        ));
                        ui.end_row();

                        ui.label("Resolution");
                        ui.label(format!(
                            "{}/px ({} × {} px)",
                            units.height(cached.resolution_m),
                            cached.grid.0,
                            cached.grid.1
                        ));
                        ui.end_row();

                        ui.label("File size");
                        ui.label(crate::engine::disk_cache::format_bytes(cached.file_bytes));
                        ui.end_row();

                        ui.label("Retrieved");
                        ui.label(format_timestamp(cached.retrieved_at));
                        ui.end_row();

                        ui.label("File");
                        ui.label(
                            egui::RichText::new(cached.path.display().to_string()).monospace(),
                        )
                        .on_hover_text(cached.path.display().to_string());
                        ui.end_row();

                        ui.label("Source URI");
                        ui.hyperlink_to(
                            egui::RichText::new(elide(&cached.source_uri, 52)).monospace(),
                            &cached.source_uri,
                        )
                        .on_hover_text(cached.source_uri.clone());
                        ui.end_row();
                    }
                    None => {
                        ui.label("Map size");
                        ui.label(format!(
                            "{:.3}° × {:.3}°",
                            bounds.width_degrees().abs(),
                            bounds.height_degrees().abs()
                        ));
                        ui.end_row();

                        ui.label("File");
                        ui.label(egui::RichText::new("not on disk").italics().weak());
                        ui.end_row();
                    }
                }
            });
    });
}

/// Shortens a URL from the middle, keeping both ends.
///
/// The head names the host and service and the tail names the tile; it is the
/// query string in between — the dynamic 3DEP export URL is mostly projection
/// and interpolation parameters — that identifies nothing. The full URL is
/// still on the hover text and behind the link.
fn elide(text: &str, max_chars: usize) -> String {
    let length = text.chars().count();
    if length <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let head: String = text.chars().take(keep / 2).collect();
    let tail: String = text.chars().skip(length - (keep - keep / 2)).collect();
    format!("{head}…{tail}")
}

fn format_latitude(degrees: f64) -> String {
    format!(
        "{:.4}°{}",
        degrees.abs(),
        if degrees < 0.0 { "S" } else { "N" }
    )
}

fn format_longitude(degrees: f64) -> String {
    format!(
        "{:.4}°{}",
        degrees.abs(),
        if degrees < 0.0 { "W" } else { "E" }
    )
}

/// Renders a file timestamp as an absolute UTC time plus how long ago it was.
///
/// The absolute form is what identifies a download; the relative one is what
/// tells the user whether the tile is stale. `None` or a time before the epoch reads
/// "unknown". The civil date comes from `crate::timestamp`, not a date library.
fn format_timestamp(time: Option<SystemTime>) -> String {
    let Some(time) = time else {
        return "unknown".to_string();
    };
    let Ok(since_epoch) = time.duration_since(UNIX_EPOCH) else {
        return "unknown".to_string();
    };
    let seconds = since_epoch.as_secs();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(seconds);
    format!(
        "{} ({})",
        crate::timestamp::format_utc(seconds),
        format_age(now.saturating_sub(seconds))
    )
}

fn format_age(seconds: u64) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    match seconds {
        0..MINUTE => "just now".to_string(),
        MINUTE..HOUR => plural(seconds / MINUTE, "minute"),
        HOUR..DAY => plural(seconds / HOUR, "hour"),
        _ => plural(seconds / DAY, "day"),
    }
}

fn plural(count: u64, unit: &str) -> String {
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retiring_a_shared_snapshot_does_not_block_a_single_thread_pool() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let old = Arc::new(TileSnapshot::default());
        let held_by_view = Arc::clone(&old);
        let (tx, rx) = channel();
        pool.install(|| {
            let mut state = TileManagerState::default();
            state.retire_snapshot(old, &egui::Context::default());
            rayon::spawn_fifo(move || {
                let _ = tx.send(());
            });
        });
        let completed = rx.recv_timeout(Duration::from_secs(2)).is_ok();
        drop(held_by_view);
        drop(pool);
        assert!(
            completed,
            "retiring a shared snapshot blocked the only worker"
        );
    }

    #[test]
    fn deactivation_releases_visible_snapshot_and_cancels_view_work() {
        let mut state = TileManagerState::default();
        let snapshot = Arc::new(TileSnapshot::default());
        let weak = Arc::downgrade(&snapshot);
        state.visible = Some(Arc::new(VisibleTiles {
            snapshot,
            entries: Vec::new(),
            limited: false,
        }));
        let cancel = CancellationToken::new();
        let (_tx, rx) = channel();
        state.pending_view = Some(PendingView {
            key: ViewKey {
                snapshot: Weak::new(),
                coordinates: [0; 4],
                rect: [0; 4],
            },
            cancel: cancel.clone(),
            rx,
        });
        state.set_active(false);
        assert!(cancel.is_canceled());
        assert!(state.pending_view.is_none());
        assert!(state.visible.is_none());
        let deadline = Instant::now() + Duration::from_secs(5);
        while weak.upgrade().is_some() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(
            weak.upgrade().is_none(),
            "inactive manager retained the view snapshot"
        );
    }

    #[test]
    fn changed_visibility_or_inventory_invalidates_details_and_confirmation() {
        let mut state = TileManagerState::default();
        let ready = state.current_key();
        state.snapshot_key = Some(ready);
        assert!(state.details_current());
        assert!(state.confirmation_current(ready));
        state.status_generation += 1;
        assert!(
            state.details_current(),
            "status refresh alone does not invalidate selection"
        );
        state.set_layer_shown(ElevationSource::Glo30, false);
        assert!(!state.details_current());
        assert!(!state.confirmation_current(ready));
        state.snapshot_key = Some(state.current_key());
        assert!(state.details_current());
        assert!(!state.confirmation_current(ready));
        let new_confirmation = state.current_key();
        state.replace_inventory(Arc::new(Vec::new()));
        assert!(!state.details_current());
        assert!(!state.confirmation_current(new_confirmation));
    }

    #[test]
    fn completed_snapshot_cannot_replace_selection_while_selection_worker_is_pending() {
        let mut state = TileManagerState::default();
        let selected = TileKey::new(ElevationSource::Glo30, bounds(-123.0, 47.0));
        state.selected = Arc::new(HashSet::from([selected]));
        let (_selection_tx, selection_rx) = channel();
        state.pending_selection = Some(PendingSelection {
            rx: selection_rx,
            cancel: CancellationToken::new(),
        });
        let (tx, rx) = channel();
        state.pending_sync = Some(PendingSync {
            key: Some(state.current_key()),
            rx,
            cancel: CancellationToken::new(),
        });
        tx.send(Some(TileSnapshot::default())).unwrap();
        state.sync_with(Instant::now(), &egui::Context::default(), |_, _| {
            panic!("must not launch while selection is pending")
        });
        assert!(state.is_selected(selected));
        assert!(state.snapshot.is_none());
        assert!(!state.details_current());
    }

    fn finish_selection(state: &mut TileManagerState) {
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            state.poll_selection(&ctx);
            if state.pending_selection.is_none() && state.selection_intents.is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "selection worker did not finish");
            std::thread::yield_now();
        }
    }

    #[test]
    fn clearing_a_shared_large_selection_does_not_copy_it_on_the_ui_thread() {
        let mut state = TileManagerState::default();
        let key = TileKey::new(ElevationSource::Glo30, bounds(-123.0, 47.0));
        Arc::make_mut(&mut state.selected).insert(key);
        let previous = Arc::clone(&state.selected);
        state.clear_selection();
        assert!(
            Arc::ptr_eq(&previous, &state.selected),
            "clearing should enqueue work without copying the shared selection"
        );
    }

    #[test]
    fn queued_selection_intents_compose_in_order() {
        let mut state = TileManagerState::default();
        sync_statuses(
            &mut state,
            &[
                TerrainTileStatus {
                    source: ElevationSource::Glo30,
                    bounds: bounds(-123.0, 47.0),
                    kind: TileStatusKind::Ready,
                },
                TerrainTileStatus {
                    source: ElevationSource::Glo30,
                    bounds: bounds(-124.0, 47.0),
                    kind: TileStatusKind::Ready,
                },
            ],
        );
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut memory = walkers::MapMemory::default();
        memory.set_zoom(8.0).unwrap();
        let projector = Projector::new(rect, &memory, Position::new(-123.0, 47.5));
        let ctx = egui::Context::default();
        state.select_all_shown();
        state.poll_selection(&ctx);
        state.clear_selection();
        state.click(
            projector.project(Position::new(-122.5, 47.5)).to_pos2(),
            false,
            &projector,
        );
        state.click(
            projector.project(Position::new(-123.5, 47.5)).to_pos2(),
            true,
            &projector,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            state.poll_selection(&ctx);
            if state.pending_selection.is_none() && state.selection_intents.is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "selection worker did not finish");
            std::thread::yield_now();
        }
        assert_eq!(state.selection_count(), 2);
        assert!(state.is_selected(TileKey::new(ElevationSource::Glo30, bounds(-123.0, 47.0))));
        assert!(state.is_selected(TileKey::new(ElevationSource::Glo30, bounds(-124.0, 47.0))));
    }

    #[test]
    fn visible_tiles_are_bounded_reused_and_invalidated_by_pan() {
        let mut state = TileManagerState::default();
        let bounds = bounds(-123.0, 47.0);
        let tiles = (0..MAX_VISIBLE_TILES + 10)
            .map(|_| ManagedTile {
                key: TileKey::new(ElevationSource::Glo30, bounds),
                source: ElevationSource::Glo30,
                bounds,
                cached: None,
                status: Some(TileStatusKind::Ready),
            })
            .collect();
        state.snapshot = Some(Arc::new(TileSnapshot {
            tiles,
            ..Default::default()
        }));
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut memory = walkers::MapMemory::default();
        memory.set_zoom(8.0).unwrap();
        let projector = Projector::new(rect, &memory, Position::new(-122.5, 47.5));
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        let first = loop {
            if let Some(visible) = state.visible_tiles(&projector, rect, &ctx) {
                break visible;
            }
            assert!(Instant::now() < deadline, "view worker did not finish");
            std::thread::yield_now();
        };
        assert_eq!(first.entries.len(), MAX_VISIBLE_TILES);
        assert!(first.limited);
        assert!(Arc::ptr_eq(
            &first,
            &state.visible_tiles(&projector, rect, &ctx).unwrap()
        ));
        let panned = Projector::new(rect, &memory, Position::new(-122.499, 47.5));
        assert!(state.visible_tiles(&panned, rect, &ctx).is_none());
        let next = loop {
            if let Some(visible) = state.visible_tiles(&panned, rect, &ctx) {
                break visible;
            }
            assert!(
                Instant::now() < deadline,
                "panned view worker did not finish"
            );
            std::thread::yield_now();
        };
        assert_ne!(first.entries[0].1, next.entries[0].1);
    }

    #[test]
    fn lasso_uses_center_or_contained_points_and_honors_cancellation() {
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(10.0, 10.0));
        let polygon = [
            egui::pos2(-1.0, -1.0),
            egui::pos2(11.0, -1.0),
            egui::pos2(11.0, 11.0),
            egui::pos2(-1.0, 11.0),
        ];
        let cancel = CancellationToken::new();
        assert_eq!(polygon_touches_rect(&polygon, rect, &cancel), Some(true));
        cancel.cancel();
        assert_eq!(polygon_touches_rect(&polygon, rect, &cancel), None);
    }

    fn sync_statuses(state: &mut TileManagerState, statuses: &[TerrainTileStatus]) {
        let snapshot = build_snapshot(
            SyncInput {
                disk: Arc::clone(&state.disk),
                selected: Arc::clone(&state.selected),
                hidden_layers: state.hidden_layers.clone(),
            },
            statuses,
            &CancellationToken::new(),
        )
        .unwrap();
        state.selected = Arc::clone(&snapshot.selected);
        state.snapshot = Some(Arc::new(snapshot));
    }

    #[test]
    fn unchanged_frames_reuse_preparation_until_status_refresh_is_due() {
        let mut state = TileManagerState::default();
        let ctx = egui::Context::default();
        let now = std::time::Instant::now();
        let (tx, rx) = channel();
        state.sync_with(now, &ctx, |_, _| rx);
        tx.send(Some(TileSnapshot::default())).unwrap();
        state.sync_with(now, &ctx, |_, _| panic!("completion must be reused"));
        let ready = state.snapshot.clone().unwrap();
        for frame in 1..100 {
            state.sync_with(
                now + std::time::Duration::from_millis(frame),
                &ctx,
                |_, _| panic!("unchanged frames must not read statuses or rebuild inventory"),
            );
            assert!(Arc::ptr_eq(&ready, state.snapshot.as_ref().unwrap()));
        }
        drop(ready);
        let (_tx, rx) = channel();
        state.sync_with(now + STATUS_REFRESH, &ctx, |_, _| rx);
        assert!(state.snapshot.is_some());
        assert!(state.pending_sync.is_some());
    }

    #[test]
    fn a_new_inventory_or_visibility_cancels_pending_preparation() {
        let mut state = TileManagerState::default();
        let ctx = egui::Context::default();
        let now = std::time::Instant::now();
        let (tx, rx) = channel();
        let mut token = None;
        state.sync_with(now, &ctx, |_, cancel| {
            token = Some(cancel);
            rx
        });
        state.disk_revision += 1;
        state.set_layer_shown(ElevationSource::Glo30, false);
        state.sync_with(now, &ctx, |_, _| panic!("only one worker may run"));
        assert!(token.unwrap().is_canceled());
        tx.send(None).unwrap();
        let (next_tx, next_rx) = channel();
        state.sync_with(now, &ctx, |input, _| {
            assert!(input.hidden_layers.contains(&ElevationSource::Glo30));
            next_rx
        });
        next_tx.send(Some(TileSnapshot::default())).unwrap();
        state.sync_with(now, &ctx, |_, _| panic!("new completion must publish"));
        assert!(state.snapshot.is_some());
    }

    #[test]
    fn selected_details_are_bounded_to_one_page() {
        assert_eq!(detail_range(0, 1000), 0..25);
        assert_eq!(detail_range(1, 1000), 25..50);
        assert_eq!(detail_range(999, 1001), 1000..1001);
        assert_eq!(detail_range(0, 0), 0..0);
    }

    #[test]
    fn superseded_completed_inventory_is_retired_without_publication() {
        let mut state = TileManagerState::default();
        let ctx = egui::Context::default();
        let now = Instant::now();
        let (tx, rx) = channel();
        state.sync_with(now, &ctx, |_, _| rx);
        state.selection_changed();
        tx.send(Some(TileSnapshot::default())).unwrap();
        state.sync_with(now, &ctx, |_, _| panic!("stale data must retire first"));
        assert!(state.snapshot.is_none());
        assert!(state.pending_sync.as_ref().unwrap().key.is_none());
    }

    #[test]
    fn canceled_preparation_does_not_publish_or_keep_a_selection() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = build_snapshot(
            SyncInput {
                disk: Arc::new(Vec::new()),
                selected: Arc::new(HashSet::from([TileKey::new(
                    ElevationSource::Glo30,
                    bounds(-123.0, 47.0),
                )])),
                hidden_layers: HashSet::new(),
            },
            &[TerrainTileStatus {
                source: ElevationSource::Glo30,
                bounds: bounds(-123.0, 47.0),
                kind: TileStatusKind::Ready,
            }],
            &cancel,
        );
        assert!(result.is_none());
    }

    #[test]
    fn status_updates_preserve_cached_bytes_and_prepare_selection_details() {
        let tile = Arc::new(CachedTile {
            source: ElevationSource::Glo30,
            bounds: bounds(-123.0, 47.0),
            path: "N47W123.tif".into(),
            file_bytes: 1024,
            retrieved_at: None,
            grid: (3600, 3600),
            resolution_m: 30.0,
            source_uri: String::new(),
        });
        let key = TileKey::new(tile.source, tile.bounds);
        let input = || SyncInput {
            disk: Arc::new(vec![Arc::clone(&tile)]),
            selected: Arc::new(HashSet::from([key])),
            hidden_layers: HashSet::new(),
        };
        for kind in [
            TileStatusKind::Downloading,
            TileStatusKind::Ready,
            TileStatusKind::Failed { retry_in_secs: 30 },
        ] {
            let snapshot = build_snapshot(
                input(),
                &[TerrainTileStatus {
                    source: tile.source,
                    bounds: tile.bounds,
                    kind,
                }],
                &CancellationToken::new(),
            )
            .unwrap();
            assert_eq!(snapshot.tiles[0].status, Some(kind));
            assert_eq!(snapshot.selected_rows, vec![0]);
            assert_eq!(snapshot.selected_bytes, 1024);
            assert_eq!(snapshot.deletable, 1);
            assert_eq!(snapshot.selected.len(), 1);
            assert_eq!(snapshot.selected_files.len(), 1);
            assert!(Arc::ptr_eq(&snapshot.selected_files[0], &tile));
        }
    }

    #[test]
    fn a_worker_that_never_answers_frees_the_manager() {
        let mut state = TileManagerState::default();
        let (sender, receiver) = channel::<Message>();
        state.messages = Some(receiver);
        state.busy = true;
        // What a failed thread spawn or a panicking worker leaves behind.
        drop(sender);
        assert!(state.poll());
        assert!(!state.busy);
        assert!(state.messages.is_none());
        assert!(state.report.is_some());
    }

    fn bounds(west: f64, south: f64) -> RasterBounds {
        RasterBounds {
            west,
            south,
            east: west + 1.0,
            north: south + 1.0,
        }
    }

    #[test]
    fn a_tile_key_survives_the_rounding_its_file_name_went_through() {
        // A dynamic 3DEP tile's edges come back from a `{:.5}` file name, so
        // two references to one tile must key alike despite the round trip.
        let exact = RasterBounds {
            west: -122.892_200_1,
            south: 47.0,
            east: -122.784_400_1,
            north: 47.107_8,
        };
        let from_file_name = RasterBounds {
            west: -122.892_20,
            south: 47.0,
            east: -122.784_40,
            north: 47.107_80,
        };
        assert_eq!(
            TileKey::new(ElevationSource::Us3dep, exact),
            TileKey::new(ElevationSource::Us3dep, from_file_name)
        );
    }

    #[test]
    fn the_same_ground_from_two_sources_is_two_tiles() {
        // GLO-30 and the 3DEP mirror both publish 1° tiles on the same grid;
        // keying only by extent would silently merge them.
        assert_ne!(
            TileKey::new(ElevationSource::Glo30, bounds(-123.0, 47.0)),
            TileKey::new(ElevationSource::Us3depS3, bounds(-123.0, 47.0))
        );
    }

    #[test]
    fn hiding_a_cached_layer_does_not_count_its_session_status_twice() {
        let tile = Arc::new(CachedTile {
            source: ElevationSource::Glo30,
            bounds: bounds(-123.0, 47.0),
            path: "N47W123.tif".into(),
            file_bytes: 1024,
            retrieved_at: None,
            grid: (3600, 3600),
            resolution_m: 30.0,
            source_uri: String::new(),
        });
        let mut state = TileManagerState::default();
        state.replace_inventory(Arc::new(vec![tile]));
        state.set_layer_shown(ElevationSource::Glo30, false);
        sync_statuses(
            &mut state,
            &[TerrainTileStatus {
                source: ElevationSource::Glo30,
                bounds: bounds(-123.0, 47.0),
                kind: TileStatusKind::Ready,
            }],
        );
        assert_eq!(state.layer_totals(ElevationSource::Glo30).tiles, 1);
        assert_eq!(state.layer_totals(ElevationSource::Glo30).bytes, 1024);
    }

    #[test]
    fn syncing_keeps_disk_tiles_and_adds_session_only_ones() {
        let mut state = TileManagerState::default();
        state.replace_inventory(Arc::new(vec![Arc::new(CachedTile {
            source: ElevationSource::Glo30,
            bounds: bounds(-123.0, 47.0),
            path: "N47W123.tif".into(),
            file_bytes: 1024,
            retrieved_at: None,
            grid: (3600, 3600),
            resolution_m: 30.0,
            source_uri: String::new(),
        })]));

        sync_statuses(
            &mut state,
            &[
                // The tile on disk, now decoded into memory.
                TerrainTileStatus {
                    source: ElevationSource::Glo30,
                    bounds: bounds(-123.0, 47.0),
                    kind: TileStatusKind::Ready,
                },
                // A download in flight, which has no file yet.
                TerrainTileStatus {
                    source: ElevationSource::Glo30,
                    bounds: bounds(-124.0, 47.0),
                    kind: TileStatusKind::Downloading,
                },
            ],
        );

        assert_eq!(state.tiles().len(), 2);
        let on_disk = &state.tiles()[0];
        assert!(on_disk.cached.is_some());
        assert_eq!(on_disk.status, Some(TileStatusKind::Ready));
        let in_flight = &state.tiles()[1];
        assert!(in_flight.cached.is_none());
        assert_eq!(in_flight.file_bytes(), 0);
    }

    #[test]
    fn a_selection_does_not_outlive_the_tile_it_named() {
        let mut state = TileManagerState::default();
        let key = TileKey::new(ElevationSource::Glo30, bounds(-123.0, 47.0));
        sync_statuses(
            &mut state,
            &[TerrainTileStatus {
                source: ElevationSource::Glo30,
                bounds: bounds(-123.0, 47.0),
                kind: TileStatusKind::Ready,
            }],
        );
        Arc::make_mut(&mut state.selected).insert(key);
        assert!(state.is_selected(key));

        // The tile is gone from both disk and memory — deleted, or evicted.
        sync_statuses(&mut state, &[]);
        assert_eq!(state.selection_count(), 0);
    }

    /// The whole point of the layer list: with every source shown, the same 1°
    /// cell belongs to three of them and a click has no single answer.
    #[test]
    fn hiding_a_layer_removes_its_tiles_from_play() {
        let same_ground = bounds(-123.0, 47.0);
        let mut state = TileManagerState::default();
        let statuses: Vec<TerrainTileStatus> = [
            ElevationSource::Us3depS3,
            ElevationSource::Glo30,
            ElevationSource::LegacyHgt,
        ]
        .into_iter()
        .map(|source| TerrainTileStatus {
            source,
            bounds: same_ground,
            kind: TileStatusKind::Ready,
        })
        .collect();

        sync_statuses(&mut state, &statuses);
        assert_eq!(state.tiles().len(), 3);

        state.solo_layer(ElevationSource::Glo30);
        sync_statuses(&mut state, &statuses);
        assert_eq!(state.tiles().len(), 1);
        assert_eq!(state.tiles()[0].source, ElevationSource::Glo30);
        // A hidden layer still reports what it holds, so its checkbox can say
        // what switching it back on would bring.
        assert_eq!(
            state.layer_totals(ElevationSource::LegacyHgt).tiles,
            1,
            "a hidden layer must still be counted"
        );
        assert!(!state.is_layer_shown(ElevationSource::LegacyHgt));

        state.show_all_layers();
        sync_statuses(&mut state, &statuses);
        assert_eq!(state.tiles().len(), 3);
    }

    #[test]
    fn hiding_a_layer_drops_its_selection() {
        let mut state = TileManagerState::default();
        let statuses = [TerrainTileStatus {
            source: ElevationSource::Glo30,
            bounds: bounds(-123.0, 47.0),
            kind: TileStatusKind::Ready,
        }];
        sync_statuses(&mut state, &statuses);
        state.select_all_shown();
        finish_selection(&mut state);
        assert_eq!(state.selection_count(), 1);

        // Otherwise the details panel would keep describing a tile that is no
        // longer on the map.
        state.set_layer_shown(ElevationSource::Glo30, false);
        sync_statuses(&mut state, &statuses);
        assert_eq!(state.selection_count(), 0);
    }

    #[test]
    fn a_long_url_keeps_the_host_and_the_file_name() {
        let url = "https://elevation.nationalmap.gov/arcgis/rest/services/3DEPElevation\
                   /ImageServer/exportImage?bbox=1&pixelType=F32&f=json";
        let short = elide(url, 40);
        assert!(short.starts_with("https://elevation"), "{short}");
        assert!(short.ends_with("f=json"), "{short}");
        assert_eq!(short.chars().count(), 40);
        // Anything that already fits is left exactly as it is.
        assert_eq!(
            elide("https://example.com/a.tif", 40),
            "https://example.com/a.tif"
        );
    }

    #[test]
    fn leaving_the_mode_drops_the_selection() {
        let mut state = TileManagerState::default();
        state.set_active(true);
        sync_statuses(
            &mut state,
            &[TerrainTileStatus {
                source: ElevationSource::Glo30,
                bounds: bounds(-123.0, 47.0),
                kind: TileStatusKind::Ready,
            }],
        );
        state.select_all_shown();
        finish_selection(&mut state);
        assert_eq!(state.selection_count(), 1);

        state.set_active(false);
        finish_selection(&mut state);
        assert_eq!(state.selection_count(), 0);
    }

    #[test]
    fn ages_read_in_the_largest_useful_unit() {
        assert_eq!(format_age(5), "just now");
        assert_eq!(format_age(60), "1 minute ago");
        assert_eq!(format_age(7_200), "2 hours ago");
        assert_eq!(format_age(86_400 * 3), "3 days ago");
    }
}
