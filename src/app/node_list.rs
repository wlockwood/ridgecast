//! Bounded worker-prepared node order and incident rows. Warm frames borrow
//! current profiles by ID; ready results never retain a graph or terrain manager.
use super::network_document::NetworkDocumentState;
use super::{LinkSortMode, NodeSortMode};
use crate::analysis::jobs::CancellationToken;
use crate::engine::terrain::TerrainManager;
use crate::graph::models::NodeId;
use crate::graph::routing::{MeshNetwork, NodeListIdentity};
use eframe::egui;
use std::collections::HashMap;
use std::sync::{Arc, Weak, mpsc};

/// Identifies the graph state a prepared order or row set was built from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct GraphKey {
    identity: NodeListIdentity,
    epoch: u64,
    document_revision: u64,
    topology_revision: u64,
}
impl GraphKey {
    fn new(mesh: &MeshNetwork, document: &NetworkDocumentState) -> Self {
        Self {
            identity: mesh.node_list_identity(),
            epoch: document.epoch,
            document_revision: document.revision,
            topology_revision: mesh.topology_revision(),
        }
    }
}
/// Identifies terrain state for elevation ordering. Holds the manager weakly so
/// a cached key never keeps a replaced `TerrainManager` alive.
#[derive(Clone, Debug)]
struct TerrainKey {
    identity: Weak<TerrainManager>,
    configuration: u64,
    data: u64,
}
impl PartialEq for TerrainKey {
    fn eq(&self, other: &Self) -> bool {
        self.identity.ptr_eq(&other.identity)
            && self.configuration == other.configuration
            && self.data == other.data
    }
}
impl Eq for TerrainKey {}

/// Cache key for a node order. Only inputs the mode actually reads are included
/// (threshold for good links, terrain for elevation), so unrelated changes do
/// not force a rebuild. Thresholds are stored as bits to keep the key `Eq`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NodeOrderKey {
    graph: GraphKey,
    mode: NodeSortMode,
    threshold_bits: u64,
    terrain: Option<TerrainKey>,
    /// Generation of the Site Finder scores the order was built from; zero
    /// for modes that do not use them.
    scores_revision: u64,
    group_filter: crate::app::NodeGroupFilter,
}
impl NodeOrderKey {
    /// Ties a Site Finder score order to the score set it was sorted from.
    pub(super) fn with_scores_revision(mut self, revision: u64) -> Self {
        if self.mode.site_score_population().is_some() {
            self.scores_revision = revision;
        }
        self
    }

    /// Scopes the prepared node list to all nodes, ungrouped nodes, or members of one group.
    pub(super) fn with_group_filter(mut self, group_filter: crate::app::NodeGroupFilter) -> Self {
        self.group_filter = group_filter;
        self
    }

    pub(super) fn new(
        mesh: &MeshNetwork,
        document: &NetworkDocumentState,
        mode: NodeSortMode,
        threshold: f64,
        terrain: &Arc<TerrainManager>,
    ) -> Self {
        Self {
            graph: GraphKey::new(mesh, document),
            mode,
            threshold_bits: if matches!(
                mode,
                NodeSortMode::GoodLinks | NodeSortMode::HarmonicConnectivity
            ) {
                threshold.to_bits()
            } else {
                0
            },
            terrain: (mode == NodeSortMode::Elevation).then(|| TerrainKey {
                identity: Arc::downgrade(terrain),
                configuration: terrain.configuration_revision(),
                data: terrain.terrain_data_version(),
            }),
            scores_revision: 0,
            group_filter: crate::app::NodeGroupFilter::All,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct IncidentKey {
    graph: GraphKey,
    mode: LinkSortMode,
    threshold_bits: u64,
}
impl IncidentKey {
    pub(super) fn new(
        mesh: &MeshNetwork,
        document: &NetworkDocumentState,
        mode: LinkSortMode,
        threshold: f64,
    ) -> Self {
        Self {
            graph: GraphKey::new(mesh, document),
            mode,
            threshold_bits: threshold.to_bits(),
        }
    }
}
/// One link seen from a node's side: `incoming` means the peer transmits to it.
#[derive(Debug)]
#[repr(C)]
pub(super) struct IncidentRow {
    pub(super) peer_name: String,
    pub(super) snr_db: f64,
    pub(super) distance_m: f64,
    // The peer ID fits in the tail padding of the original sort record.
    pub(super) peer: NodeId,
    pub(super) incoming: bool,
}

impl IncidentRow {
    pub(super) fn endpoints(&self, owner: NodeId) -> (NodeId, NodeId) {
        if self.incoming {
            (self.peer, owner)
        } else {
            (owner, self.peer)
        }
    }
}
type IncidentRows = HashMap<NodeId, Vec<IncidentRow>>;

/// Keys captured from the graph in a short pass so the slow part (terrain reads,
/// sorting) runs without holding the graph.
enum OrderInputs {
    Alphabetical(Vec<(NodeId, String)>),
    GoodLinks(Vec<(NodeId, Option<usize>)>),
    HarmonicConnectivity(Vec<NodeId>, crate::graph::connectivity::ConnectivityInput),
    Elevation(Vec<(NodeId, f64, f64)>),
    /// IDs only; scores arrive from the app's background scorer.
    SiteScore(Vec<NodeId>),
}
/// Highest score first; unscored sites last, ties by ID.
fn site_score_order(
    ids: Vec<NodeId>,
    scores: &HashMap<NodeId, f32>,
    canceled: &dyn Fn() -> bool,
) -> Option<Vec<NodeId>> {
    let keys: Vec<(NodeId, Option<f32>)> = ids
        .into_iter()
        .map(|id| (id, scores.get(&id).copied()))
        .collect();
    ordered_ids(
        keys,
        |a, b| {
            match (a.1, b.1) {
                (Some(x), Some(y)) => y.total_cmp(&x),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
            .then_with(|| a.0.cmp(&b.0))
        },
        canceled,
    )
}
fn matches_group_filter(
    node: &crate::graph::models::NodeProfile,
    filter: &crate::app::NodeGroupFilter,
) -> bool {
    match filter {
        crate::app::NodeGroupFilter::All => true,
        crate::app::NodeGroupFilter::Ungrouped => node.groups.is_empty(),
        crate::app::NodeGroupFilter::Group(group_id) => node.in_group(group_id),
    }
}

/// Captures sort keys for `mode` (filtered by `group_filter`). `None` if `canceled` fires.
fn node_inputs_filtered(
    mesh: &MeshNetwork,
    mode: NodeSortMode,
    threshold: f64,
    group_filter: &crate::app::NodeGroupFilter,
    canceled: &dyn Fn() -> bool,
) -> Option<OrderInputs> {
    let mut nodes = Vec::new();
    for node in mesh.nodes() {
        if canceled() {
            return None;
        }
        #[cfg(test)]
        tests::record_node_visit();
        if matches_group_filter(node, group_filter) {
            nodes.push(node);
        }
    }
    #[cfg(test)]
    for node in &nodes {
        tests::record_profile_input(mesh.get_node(node.id).unwrap(), node);
    }
    match mode {
        NodeSortMode::Alphabetical => {
            let mut keys = Vec::with_capacity(nodes.len());
            for node in nodes {
                if canceled() {
                    return None;
                }
                #[cfg(test)]
                tests::record_name_key();
                keys.push((node.id, node.active_name().to_lowercase()));
            }
            Some(OrderInputs::Alphabetical(keys))
        }
        NodeSortMode::GoodLinks => {
            let mut counts = HashMap::new();
            for link in mesh.links() {
                if canceled() {
                    return None;
                }
                #[cfg(test)]
                tests::record_link_visit();
                if link.snr_db >= threshold {
                    *counts.entry(link.source_id).or_insert(0usize) += 1;
                    // Unlike icon degrees, list sorting counts both self-link ends.
                    *counts.entry(link.target_id).or_insert(0usize) += 1;
                }
            }
            let mut keys = Vec::with_capacity(nodes.len());
            for node in nodes {
                if canceled() {
                    return None;
                }
                keys.push((node.id, counts.get(&node.id).copied()));
            }
            Some(OrderInputs::GoodLinks(keys))
        }
        NodeSortMode::HarmonicConnectivity => {
            let ids = nodes.into_iter().map(|node| node.id).collect();
            let input = crate::graph::connectivity::ConnectivityInput::from_mesh(
                mesh, threshold, canceled,
            )?;
            Some(OrderInputs::HarmonicConnectivity(ids, input))
        }
        NodeSortMode::Elevation => {
            let mut points = Vec::with_capacity(nodes.len());
            for node in nodes {
                if canceled() {
                    return None;
                }
                points.push((node.id, node.lat, node.lon));
            }
            Some(OrderInputs::Elevation(points))
        }
        NodeSortMode::SiteScoreArea | NodeSortMode::SiteScorePopulation => {
            let mut ids = Vec::with_capacity(nodes.len());
            for node in nodes {
                if canceled() {
                    return None;
                }
                ids.push(node.id);
            }
            Some(OrderInputs::SiteScore(ids))
        }
    }
}

#[cfg(test)]
fn node_inputs(
    mesh: &MeshNetwork,
    mode: NodeSortMode,
    threshold: f64,
    canceled: &dyn Fn() -> bool,
) -> Option<OrderInputs> {
    node_inputs_filtered(
        mesh,
        mode,
        threshold,
        &crate::app::NodeGroupFilter::All,
        canceled,
    )
}
/// Sorts by `compare` and returns the ids, checking `canceled` before and after
/// the (uninterruptible) sort. `None` if canceled.
fn ordered_ids<T>(
    mut values: Vec<(NodeId, T)>,
    compare: impl FnMut(&(NodeId, T), &(NodeId, T)) -> std::cmp::Ordering,
    canceled: &dyn Fn() -> bool,
) -> Option<Vec<NodeId>> {
    if canceled() {
        return None;
    }
    values.sort_by(compare);
    let mut ids = Vec::with_capacity(values.len());
    for (id, _) in values {
        if canceled() {
            return None;
        }
        ids.push(id);
    }
    Some(ids)
}
impl OrderInputs {
    /// Does the slow work: terrain lookups (`elevation(lat, lon)`, highest
    /// first) and sorting. `None` if `canceled` fires.
    fn finish(
        self,
        elevation: impl Fn(f64, f64) -> f64,
        canceled: &(dyn Fn() -> bool + Sync),
    ) -> Option<Vec<NodeId>> {
        if canceled() {
            return None;
        }
        // Stable sorts keep original graph iteration ordinals for name ties.
        match self {
            Self::Alphabetical(keys) => ordered_ids(keys, |a, b| a.1.cmp(&b.1), canceled),
            Self::GoodLinks(keys) => ordered_ids(
                keys,
                |a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)),
                canceled,
            ),
            Self::SiteScore(ids) => site_score_order(ids, &HashMap::new(), canceled),
            Self::HarmonicConnectivity(ids, input) => {
                let scores = input.compute(0.5, false, canceled)?;
                let keys = ids
                    .into_iter()
                    .map(|id| (id, scores.nodes.get(&id).copied()))
                    .collect();
                ordered_ids(
                    keys,
                    |a, b| {
                        match (a.1, b.1) {
                            (Some(x), Some(y)) => y.total_cmp(&x),
                            (Some(_), None) => std::cmp::Ordering::Less,
                            (None, Some(_)) => std::cmp::Ordering::Greater,
                            (None, None) => std::cmp::Ordering::Equal,
                        }
                        .then_with(|| a.0.cmp(&b.0))
                    },
                    canceled,
                )
            }
            Self::Elevation(points) => {
                let mut keys = Vec::with_capacity(points.len());
                for (id, lat, lon) in points {
                    if canceled() {
                        return None;
                    }
                    #[cfg(test)]
                    tests::record_elevation();
                    keys.push((id, elevation(lat, lon)));
                }
                ordered_ids(
                    keys,
                    |a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)),
                    canceled,
                )
            }
        }
    }
}

#[cfg(test)]
fn prepare_node_order(
    mesh: &MeshNetwork,
    mode: NodeSortMode,
    threshold: f64,
    elevation: impl Fn(f64, f64) -> f64,
    canceled: impl Fn() -> bool + Sync,
) -> Option<Vec<NodeId>> {
    node_inputs(mesh, mode, threshold, &canceled)?.finish(elevation, &canceled)
}

/// A link at or above the threshold, with endpoint positions as `(lat, lon)`.
struct IncidentInput {
    source: NodeId,
    target: NodeId,
    snr_db: f64,
    source_position: (f64, f64),
    target_position: (f64, f64),
}
struct IncidentInputs {
    links: Vec<IncidentInput>,
    names: HashMap<NodeId, String>,
    mode: LinkSortMode,
}
/// Captures links at or above `threshold` dB SNR whose endpoints still exist.
/// `None` if `canceled` fires.
fn incident_inputs(
    mesh: &MeshNetwork,
    mode: LinkSortMode,
    threshold: f64,
    canceled: &dyn Fn() -> bool,
) -> Option<IncidentInputs> {
    let mut links = Vec::new();
    let mut names = HashMap::new();
    for link in mesh.links() {
        if canceled() {
            return None;
        }
        #[cfg(test)]
        tests::record_link_visit();
        if link.snr_db >= threshold {
            let (Some(source), Some(target)) =
                (mesh.get_node(link.source_id), mesh.get_node(link.target_id))
            else {
                continue;
            };
            for peer in [source, target] {
                names.entry(peer.id).or_insert_with(|| peer.name.clone());
            }
            links.push(IncidentInput {
                source: source.id,
                target: target.id,
                snr_db: link.snr_db,
                source_position: (source.lat, source.lon),
                target_position: (target.lat, target.lon),
            });
        }
    }
    Some(IncidentInputs { links, names, mode })
}
impl IncidentInputs {
    /// Builds per-node rows (distance computed here) sorted by the link mode.
    /// `None` if `canceled` fires.
    fn finish(self, canceled: &dyn Fn() -> bool) -> Option<IncidentRows> {
        let mut names = HashMap::new();
        if self.mode == LinkSortMode::Alphabetical {
            for name in self.names.values() {
                if canceled() {
                    return None;
                }
                #[cfg(test)]
                tests::record_name_key();
                names.insert(name.as_str(), name.to_lowercase());
            }
        }
        let mut rows: IncidentRows = HashMap::new();
        for link in self.links {
            if canceled() {
                return None;
            }
            // Original edge order, exact distance argument order, and else-if
            // semantics: self-links are one outgoing row, never incoming too.
            for incoming in [false, true] {
                if incoming && link.source == link.target {
                    continue;
                }
                if canceled() {
                    return None;
                }
                let (owner, peer, a, b) = if incoming {
                    (
                        link.target,
                        link.source,
                        link.target_position,
                        link.source_position,
                    )
                } else {
                    (
                        link.source,
                        link.target,
                        link.source_position,
                        link.target_position,
                    )
                };
                #[cfg(test)]
                tests::record_distance();
                let distance_m = crate::engine::terrain::haversine_distance_m(a.0, a.1, b.0, b.1);
                rows.entry(owner).or_default().push(IncidentRow {
                    peer,
                    peer_name: self.names[&peer].clone(),
                    incoming,
                    snr_db: link.snr_db,
                    distance_m,
                });
            }
        }
        for values in rows.values_mut() {
            if canceled() {
                return None;
            }
            // Keep stable partial_cmp exactly, including nonfinite distances.
            match self.mode {
                LinkSortMode::Snr => values.sort_by(|a, b| {
                    b.snr_db
                        .partial_cmp(&a.snr_db)
                        .unwrap_or(std::cmp::Ordering::Equal)
                }),
                LinkSortMode::Distance => values.sort_by(|a, b| {
                    a.distance_m
                        .partial_cmp(&b.distance_m)
                        .unwrap_or(std::cmp::Ordering::Equal)
                }),
                LinkSortMode::Alphabetical => values
                    .sort_by(|a, b| names[a.peer_name.as_str()].cmp(&names[b.peer_name.as_str()])),
            }
        }
        (!canceled()).then_some(rows)
    }
}
#[cfg(test)]
fn prepare_incident_rows(
    mesh: &MeshNetwork,
    mode: LinkSortMode,
    threshold: f64,
    canceled: impl Fn() -> bool,
) -> Option<IncidentRows> {
    incident_inputs(mesh, mode, threshold, &canceled)?.finish(&canceled)
}

// Graph captures end before terrain I/O, geodesic distances, or sorting. These
// phases retain only IDs/coordinates/keys, so edits do not COW the graph during
// a slow disk read. Capture itself is a short worker-side O(N)/O(E) traversal.
#[cfg(test)]
fn spawn_order(
    source: crate::graph::routing::NodeListSource,
    key: NodeOrderKey,
    cancel: CancellationToken,
    ctx: egui::Context,
    elevation: impl Fn(f64, f64) -> f64 + Send + 'static,
) -> mpsc::Receiver<Option<Vec<NodeId>>> {
    spawn_order_scored(source, key, cancel, ctx, elevation, Arc::default())
}
/// Runs the order on a worker thread; the receiver yields `None` if canceled.
/// The mesh copy is dropped before the slow phase so edits do not copy the graph.
fn spawn_order_scored(
    source: crate::graph::routing::NodeListSource,
    key: NodeOrderKey,
    cancel: CancellationToken,
    ctx: egui::Context,
    elevation: impl Fn(f64, f64) -> f64 + Send + 'static,
    scores: Arc<HashMap<NodeId, f32>>,
) -> mpsc::Receiver<Option<Vec<NodeId>>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mesh = source.into_mesh();
        let input = node_inputs_filtered(
            &mesh,
            key.mode,
            f64::from_bits(key.threshold_bits),
            &key.group_filter,
            &|| cancel.is_canceled(),
        );
        drop(mesh);
        let result = input.and_then(|input| match input {
            OrderInputs::SiteScore(ids) => site_score_order(ids, &scores, &|| cancel.is_canceled()),
            input => input.finish(&elevation, &|| cancel.is_canceled()),
        });
        drop(scores);
        drop(elevation);
        let _ = tx.send(result);
        ctx.request_repaint();
    });
    rx
}

/// A worker in flight for `key`; dropping it cancels the worker.
struct Pending<K, R> {
    key: Option<K>,
    generation: u64,
    cancel: CancellationToken,
    rx: mpsc::Receiver<Option<R>>,
}
impl<K, R> Drop for Pending<K, R> {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
/// Result of one background computation keyed by `K`, polled once per frame.
/// A key change cancels the old worker and retires the old result off-thread;
/// only one worker (compute or retire) runs at a time.
pub(super) struct PreparedCache<K: Send + 'static, R: Send + Sync + 'static> {
    requested: Option<K>,
    generation: u64,
    ready: Option<Arc<R>>,
    /// The last ready result, kept (with its key) after the key changed so a
    /// caller can keep drawing it until the replacement is built. Never set
    /// while `ready` is.
    stale: Option<(K, Arc<R>)>,
    /// Whether a superseded result is kept as `stale` rather than retired at once.
    keep_stale: bool,
    pending: Option<Pending<K, R>>,
}
impl<K: Send + 'static, R: Send + Sync + 'static> Default for PreparedCache<K, R> {
    fn default() -> Self {
        Self {
            requested: None,
            generation: 0,
            ready: None,
            stale: None,
            keep_stale: false,
            pending: None,
        }
    }
}
impl<K: Clone + Eq + Send + 'static, R: Send + Sync + 'static> PreparedCache<K, R> {
    /// Call once per frame with the desired `key` (`None` for nothing wanted).
    /// Returns the result for the current key if ready, else `None` while a
    /// worker built by `launch` runs. Never blocks.
    pub(super) fn update_with(
        &mut self,
        key: Option<K>,
        ctx: &egui::Context,
        launch: impl FnOnce(K, CancellationToken) -> mpsc::Receiver<Option<R>>,
    ) -> Option<Arc<R>> {
        if key != self.requested {
            let previous = std::mem::replace(&mut self.requested, key);
            self.generation = self.generation.wrapping_add(1);
            if let Some(job) = &self.pending {
                job.cancel.cancel();
            }
            if let Some(ready) = self.ready.take() {
                match previous {
                    // Not retired yet: retirement waits for every borrower, and
                    // a caller may still be drawing this result as stale.
                    Some(previous) if self.keep_stale => self.stale = Some((previous, ready)),
                    _ => self.retire(ready, ctx),
                }
            }
        }
        let completed = self
            .pending
            .as_ref()
            .and_then(|job| match job.rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(None),
                Err(mpsc::TryRecvError::Empty) => None,
            });
        if let Some(result) = completed {
            let job = self
                .pending
                .take()
                .expect("completion has a pending worker");
            if job.key.as_ref() == self.requested.as_ref()
                && job.generation == self.generation
                && !job.cancel.is_canceled()
            {
                self.ready = result.map(Arc::new);
                if self.ready.is_some()
                    && let Some((_, stale)) = self.stale.take()
                {
                    self.retire(stale, ctx);
                }
            } else if let Some(result) = result {
                self.retire(Arc::new(result), ctx);
            }
        }
        if let Some(key) = self.requested.clone()
            && self.ready.is_none()
            && self.pending.is_none()
        {
            let cancel = CancellationToken::new();
            self.pending = Some(Pending {
                rx: launch(key.clone(), cancel.clone()),
                key: Some(key),
                generation: self.generation,
                cancel,
            });
        }
        self.ready.clone()
    }

    /// A cache that keeps its superseded result for `stale_matching` until the
    /// replacement is ready.
    fn keeping_stale() -> Self {
        let mut cache = Self::default();
        cache.keep_stale = true;
        cache
    }

    /// The previous result, if it was built for a key `accept` still considers
    /// equivalent to the one now wanted. Lets a list keep its rows (and so its
    /// scroll offset) while a rebuild is in flight.
    fn stale_matching(&self, accept: impl FnOnce(&K, &K) -> bool) -> Option<Arc<R>> {
        let requested = self.requested.as_ref()?;
        let (old, result) = self.stale.as_ref()?;
        accept(old, requested).then(|| Arc::clone(result))
    }

    /// Frees a superseded result on a worker so its destructors stay off the UI thread.
    fn retire(&mut self, result: Arc<R>, ctx: &egui::Context) {
        debug_assert!(self.pending.is_none());
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            retire_result(result);
            let _ = tx.send(None);
            ctx.request_repaint();
        });
        // Retirement occupies the same worker slot. New keys supersede only
        // the desired key; they capture no graph until disposal has finished.
        self.pending = Some(Pending {
            key: None,
            generation: self.generation,
            cancel: CancellationToken::new(),
            rx,
        });
    }
}
fn retire_result<R>(result: Arc<R>) {
    // A frame may still be drawing the previous Arc when it changes a sort.
    // Wait off-UI until that frame releases its last borrowed result, then let
    // the worker perform all String/Vec/HashMap destruction.
    while Arc::strong_count(&result) > 1 {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    drop(result);
}
impl<K: Send + 'static, R: Send + Sync + 'static> Drop for PreparedCache<K, R> {
    fn drop(&mut self) {
        if let Some(job) = &self.pending {
            job.cancel.cancel();
        }
        let pending = self.pending.take();
        let ready = self.ready.take();
        let stale = self.stale.take();
        if pending.is_some() || ready.is_some() || stale.is_some() {
            std::thread::spawn(move || {
                if let Some(ready) = ready {
                    retire_result(ready);
                }
                if let Some((_, stale)) = stale {
                    retire_result(stale);
                }
                // A completed but unpolled channel may itself own a large result.
                drop(pending);
            });
        }
    }
}
/// Background-prepared node ordering and per-node link rows for the side panel.
pub(crate) struct NodeRows {
    pub(super) order: PreparedCache<NodeOrderKey, Vec<NodeId>>,
    pub(super) links: PreparedCache<IncidentKey, IncidentRows>,
}
impl Default for NodeRows {
    fn default() -> Self {
        Self {
            order: PreparedCache::keeping_stale(),
            links: PreparedCache::default(),
        }
    }
}
impl PreparedCache<NodeOrderKey, Vec<NodeId>> {
    #[cfg(test)]
    pub(super) fn frame(
        &mut self,
        key: Option<NodeOrderKey>,
        mesh: &MeshNetwork,
        terrain: &Arc<TerrainManager>,
        ctx: &egui::Context,
    ) -> Option<Arc<Vec<NodeId>>> {
        self.frame_scored(key, mesh, terrain, &Arc::default(), ctx)
    }
    /// Per-frame entry point for the node order. `scores` feeds the Site Finder
    /// score sorts and is ignored by other modes.
    pub(super) fn frame_scored(
        &mut self,
        mut key: Option<NodeOrderKey>,
        mesh: &MeshNetwork,
        terrain: &Arc<TerrainManager>,
        scores: &Arc<HashMap<NodeId, f32>>,
        ctx: &egui::Context,
    ) -> Option<Arc<Vec<NodeId>>> {
        // An odd terrain configuration revision means a configuration change is
        // mid-update; wait rather than key an order on a half-applied state.
        if key.as_ref().is_some_and(|key| {
            key.terrain
                .as_ref()
                .is_some_and(|terrain| !terrain.configuration.is_multiple_of(2))
        }) {
            key = None;
            ctx.request_repaint_after(std::time::Duration::from_millis(25));
        }
        let ready = self.update_with(key, ctx, |key, cancel| {
            let source = mesh.node_list_source();
            let terrain = (key.mode == NodeSortMode::Elevation).then(|| Arc::clone(terrain));
            // A fresh thread avoids inheriting another manager's provider TLS.
            let scores = Arc::clone(scores);
            spawn_order_scored(
                source,
                key,
                cancel,
                ctx.clone(),
                move |lat, lon| {
                    terrain
                        .as_ref()
                        .map_or(0.0, |terrain| terrain.get_elevation_cached_only(lat, lon))
                },
                scores,
            )
        });
        // A graph or link change rebuilds the order, but an empty frame while
        // it runs would collapse the list and reset its scroll position. The
        // previous order for the same sort and filter is a close enough stand-in.
        ready.or_else(|| {
            self.stale_matching(|old, new| {
                old.mode == new.mode && old.group_filter == new.group_filter
            })
        })
    }
}
impl PreparedCache<IncidentKey, IncidentRows> {
    pub(super) fn frame(
        &mut self,
        key: Option<IncidentKey>,
        mesh: &MeshNetwork,
        ctx: &egui::Context,
    ) -> Option<Arc<IncidentRows>> {
        self.update_with(key, ctx, |key, cancel| {
            let source = mesh.node_list_source();
            let ctx = ctx.clone();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mesh = source.into_mesh();
                let input =
                    incident_inputs(&mesh, key.mode, f64::from_bits(key.threshold_bits), &|| {
                        cancel.is_canceled()
                    });
                drop(mesh);
                let result = input.and_then(|input| input.finish(&|| cancel.is_canceled()));
                let _ = tx.send(result);
                ctx.request_repaint();
            });
            rx
        })
    }
}

#[cfg(test)]
#[path = "node_list/tests.rs"]
mod tests;
