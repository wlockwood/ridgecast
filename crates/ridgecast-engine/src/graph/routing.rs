//! Network topology and routing algorithms for the mesh network.
//!
//! This module provides the `MeshNetwork` struct, which maintains the directed graph
//! of nodes and links, and implements pathfinding algorithms (like A* shortest path)
//! and graph analysis tools (like centrality and disjoint path routing).

use super::models::{
    DirectedLink, ImportGroupTarget, NodeGroup, NodeId, NodeProfile, ResolvedNodeProfile,
    SystemProfile,
};
use petgraph::algo::astar;
use petgraph::graph::DiGraph;
use petgraph::visit::EdgeRef;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Total path cost, fraction shared with the first path and ordered node IDs.
pub type DisjointPath = (f64, f64, Vec<NodeId>);

/// Represents the topology and connectivity of a wireless mesh network.
///
/// Under the hood, this uses a directed graph (`petgraph::graph::DiGraph`) where:
/// - Nodes are represented by `NodeProfile`s (radios)
/// - Edges are represented by `DirectedLink`s (RF links)
///
/// A mapping (`node_indices`) is maintained for quick lookup of nodes by their `NodeId`.
///
/// The graph, index map and systems are `Arc`-shared and copied on write (`Arc::make_mut`), so
/// capturing a snapshot for a worker is constant-time but the first mutation afterwards clones
/// the whole graph.
#[derive(Clone)]
pub struct MeshNetwork {
    graph: Arc<DiGraph<Arc<NodeProfile>, DirectedLink>>,
    node_indices: Arc<HashMap<NodeId, petgraph::graph::NodeIndex>>,
    pub systems: Arc<HashMap<String, SystemProfile>>,
    pub groups: Arc<HashMap<String, NodeGroup>>,
    topology_revision: u64,
    pub frequency_mhz: f64,
    pub config: NetworkConfig,
    pub next_node_id: NodeId,
    /// [`crate::engine::link_cache::LinkCache::network_inputs`] of the solve
    /// that produced the current links, when they are exactly its output.
    /// Cleared whenever links are cleared for recalculation.
    pub links_inputs: Option<String>,
    pub network_link_cache: Option<super::link_results::NetworkLinkCache>,
}

/// Weak identity detects whole-graph replacement without pinning its records.
#[derive(Clone, Debug)]
pub struct NodeListIdentity(std::sync::Weak<DiGraph<Arc<NodeProfile>, DirectedLink>>);
impl PartialEq for NodeListIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}
impl Eq for NodeListIdentity {}

/// Constant-time capture for worker-side node and incident-link lists.
pub struct NodeListSource {
    graph: Arc<DiGraph<Arc<NodeProfile>, DirectedLink>>,
    node_indices: Arc<HashMap<NodeId, petgraph::graph::NodeIndex>>,
}
impl NodeListSource {
    pub fn into_mesh(self) -> MeshNetwork {
        // List ordering/rows only read nodes and links. Build unrelated defaults
        // on the worker, and never copy authored settings on the UI thread.
        MeshNetwork {
            graph: self.graph,
            node_indices: self.node_indices,
            systems: Arc::new(HashMap::new()),
            groups: Arc::new(HashMap::new()),
            topology_revision: 0,
            frequency_mhz: 0.0,
            config: NetworkConfig::default(),
            next_node_id: 0,
            links_inputs: None,
            network_link_cache: None,
        }
    }
}

/// Constant-time graph/mapping capture for background connectivity colors.
pub struct GraphColorSource {
    graph: Arc<DiGraph<Arc<NodeProfile>, DirectedLink>>,
    node_indices: Arc<HashMap<NodeId, petgraph::graph::NodeIndex>>,
}

impl GraphColorSource {
    /// Cancellable recursive opportunity scores, exclusively on a worker.
    pub fn compute_connectivity(
        self,
        threshold: f64,
        retention: f64,
        include_links: bool,
        canceled: &(dyn Fn() -> bool + Sync),
    ) -> Option<super::connectivity::ConnectivityScores> {
        self.connectivity_input(threshold, canceled)?
            .compute(retention, include_links, canceled)
    }

    pub(crate) fn connectivity_input(
        self,
        threshold: f64,
        canceled: &dyn Fn() -> bool,
    ) -> Option<super::connectivity::ConnectivityInput> {
        let mesh = self.into_mesh();
        let input = super::connectivity::ConnectivityInput::from_mesh(&mesh, threshold, canceled);
        drop(mesh);
        input
    }

    /// Computes node color metrics on the captured graph. Run on a worker.
    /// Returns `None` on cancellation.
    pub fn compute(
        self,
        threshold: f64,
        source: Option<NodeId>,
        canceled: &dyn Fn() -> bool,
    ) -> Option<super::color_metrics::GraphColorMetrics> {
        super::color_metrics::compute(&self.into_mesh(), threshold, source, canceled)
    }

    /// Up to `k` paths between two nodes on the captured graph, as
    /// [`MeshNetwork::disjoint_paths`] returns them. Call from a worker; `None` means canceled.
    pub fn disjoint_paths(
        self,
        source_id: NodeId,
        target_id: NodeId,
        k: usize,
        canceled: &dyn Fn() -> bool,
    ) -> Option<Vec<DisjointPath>> {
        self.into_mesh()
            .disjoint_paths_cancellable(source_id, target_id, k, canceled)
    }

    /// A network over the captured graph. Path searches read only the graph and its index
    /// map, so the configuration is left at defaults and built here, on the worker.
    fn into_mesh(self) -> MeshNetwork {
        MeshNetwork {
            graph: self.graph,
            node_indices: self.node_indices,
            systems: Arc::new(HashMap::new()),
            groups: Arc::new(HashMap::new()),
            topology_revision: 0,
            frequency_mhz: 0.0,
            config: NetworkConfig::default(),
            next_node_id: 0,
            links_inputs: None,
            network_link_cache: None,
        }
    }
}

/// Configuration options for network visualization and calculations.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct NetworkConfig {
    #[serde(
        default,
        skip_serializing_if = "crate::analysis::alternative::is_empty",
        deserialize_with = "crate::analysis::alternative::decode_catalog"
    )]
    pub alternatives: crate::analysis::alternative::Catalog,
    #[serde(skip)]
    pub file_extensions: crate::schema::Extensions,
    #[serde(skip)]
    pub manifest_extensions: crate::schema::Extensions,
    #[serde(flatten)]
    pub extensions: crate::schema::Extensions,
    /// None means no inventory was supplied; Some(empty) is an authored empty inventory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facilities: Option<std::sync::Arc<Vec<crate::analysis::facilities::Facility>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysis_profile: Option<crate::analysis::assumptions::AnalysisProfile>,
    #[serde(
        default,
        skip_serializing_if = "crate::analysis::assumptions::authored_links_empty"
    )]
    pub directed_link_assumptions:
        std::sync::Arc<Vec<crate::analysis::assumptions::DirectedLinkAssumption>>,
    #[serde(default = "default_snr_good")]
    pub snr_color_good: f64,
    #[serde(default = "default_snr_fair")]
    pub snr_color_fair: f64,
    #[serde(default = "default_snr_marginal")]
    pub snr_color_marginal: f64,
    /// Interpolate coverage colours between the configured fade-margin anchors.
    #[serde(default = "default_smooth_coverage_colors")]
    pub smooth_coverage_colors: bool,
    #[serde(default = "default_best_unit")]
    pub best_unit_threshold: f64,
    #[serde(default)]
    pub ambient_noise: crate::engine::ambient_noise::AmbientNoiseConfig,
    /// Resolution (step size / cell size) for coverage maps in meters.
    #[serde(
        default = "default_coverage_hex_resolution_m",
        alias = "coverage_resolution_m",
        alias = "hex_resolution_m",
        alias = "hex_size",
        alias = "hex_size_m"
    )]
    pub coverage_hex_resolution_m: f64,
    /// Default maximum distance to evaluate coverage around each node in meters.
    #[serde(
        default = "default_coverage_range_m",
        alias = "coverage_range",
        alias = "range_m"
    )]
    pub coverage_range_m: f64,
    /// Saved selection and coverage controls; old networks open without a selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_workspace: Option<crate::coverage_workspace::CoverageWorkspace>,
    /// Authored vector layers; references resolve relative to the project file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vector_overlays: Vec<crate::vector_layers::VectorOverlay>,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            alternatives: Default::default(),
            file_extensions: Default::default(),
            manifest_extensions: Default::default(),
            extensions: Default::default(),
            facilities: None,
            analysis_profile: None,
            directed_link_assumptions: Default::default(),
            snr_color_good: 20.0,
            snr_color_fair: 10.0,
            snr_color_marginal: 0.0,
            smooth_coverage_colors: true,
            best_unit_threshold: 10.0,
            ambient_noise: Default::default(),
            coverage_hex_resolution_m: 50.0,
            coverage_range_m: 5000.0,
            coverage_workspace: None,
            vector_overlays: Vec::new(),
        }
    }
}

fn default_snr_good() -> f64 {
    20.0
}
fn default_snr_fair() -> f64 {
    10.0
}
fn default_snr_marginal() -> f64 {
    0.0
}
fn default_smooth_coverage_colors() -> bool {
    true
}
fn default_best_unit() -> f64 {
    10.0
}
fn default_coverage_hex_resolution_m() -> f64 {
    50.0
}
fn default_coverage_range_m() -> f64 {
    5000.0
}

/// A serializable representation of the network's current state.
/// Useful for saving and loading network configurations.
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct MeshState {
    // Included by the disk envelope only. Authored fingerprints and recovery
    // comparisons must not change just because the writer version changed.
    #[serde(default, skip_serializing)]
    pub schema_version: crate::schema::Version,
    #[serde(flatten)]
    pub extensions: crate::schema::Extensions,
    #[serde(serialize_with = "super::inventory::project_nodes")]
    pub nodes: Vec<NodeProfile>,
    pub links: Vec<DirectedLink>,
    #[serde(default)]
    pub systems: HashMap<String, SystemProfile>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub groups: HashMap<String, NodeGroup>,
    #[serde(default = "default_freq")]
    pub frequency_mhz: f64,
    #[serde(default)]
    pub config: NetworkConfig,
    #[serde(default = "default_next_node_id")]
    pub next_node_id: NodeId,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "coverage_resolution_m",
        alias = "hex_size",
        alias = "hex_size_m"
    )]
    pub coverage_hex_resolution_m: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "coverage_range",
        alias = "range_m"
    )]
    pub coverage_range_m: Option<f64>,
    /// What the saved `links` were computed for; see
    /// [`MeshNetwork::links_inputs`]. Reopening reuses links only on a match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links_inputs: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::link_results::deserialize_optional"
    )]
    pub network_link_cache: Option<super::link_results::NetworkLinkCache>,
}

/// Serde default for `MeshState::next_node_id`; `from_state` raises it past the highest node ID.
fn default_next_node_id() -> NodeId {
    1
}

/// Serde default for `MeshState::frequency_mhz`: 910.525 MHz.
fn default_freq() -> f64 {
    910.525
}

impl Default for MeshNetwork {
    fn default() -> Self {
        Self::new()
    }
}

impl MeshNetwork {
    /// Creates a new, empty `MeshNetwork` with the default frequency.
    pub fn new() -> Self {
        let systems = SystemProfile::starter_set()
            .into_iter()
            .map(|sys| (sys.id.clone(), sys))
            .collect();

        Self {
            graph: Arc::new(DiGraph::new()),
            node_indices: Arc::new(HashMap::new()),
            topology_revision: 0,
            next_node_id: 1,
            systems: Arc::new(systems),
            groups: Arc::new(HashMap::new()),
            frequency_mhz: 910.525,
            config: NetworkConfig::default(),
            links_inputs: None,
            network_link_cache: None,
        }
    }

    /// Shares the immutable inputs needed by analysis without copying nodes,
    /// links, authored arrays, antenna patterns or the system catalog. The
    /// worker drops this capture after preparing its owned analysis context.
    pub fn analysis_source_snapshot(&self) -> Self {
        Self {
            graph: Arc::clone(&self.graph),
            node_indices: Arc::clone(&self.node_indices),
            systems: Arc::clone(&self.systems),
            groups: Arc::clone(&self.groups),
            topology_revision: self.topology_revision,
            frequency_mhz: self.frequency_mhz,
            next_node_id: self.next_node_id,
            config: NetworkConfig {
                snr_color_marginal: self.config.snr_color_marginal,
                facilities: self.config.facilities.clone(),
                directed_link_assumptions: self.config.directed_link_assumptions.clone(),
                ambient_noise: self.config.ambient_noise.clone(),
                ..NetworkConfig::default()
            },
            links_inputs: self.links_inputs.clone(),
            network_link_cache: self.network_link_cache.clone(),
        }
    }

    /// Capture just the shared graph and node index for worker-side node edits.
    /// The caller adopts only the resulting graph, never this placeholder configuration.
    pub fn graph_edit_snapshot(&self) -> Self {
        Self {
            graph: Arc::clone(&self.graph),
            node_indices: Arc::clone(&self.node_indices),
            systems: Arc::clone(&self.systems),
            groups: Arc::clone(&self.groups),
            topology_revision: self.topology_revision,
            frequency_mhz: self.frequency_mhz,
            config: NetworkConfig::default(),
            next_node_id: self.next_node_id,
            links_inputs: None,
            network_link_cache: None,
        }
    }

    /// Adopt graph edits prepared from an unchanged analysis snapshot, keeping
    /// the live network's configuration and catalogs. The caller must guard
    /// publication with its document and topology revision stamp.
    pub fn adopt_prepared_graph(&mut self, mut prepared: Self) {
        std::mem::swap(&mut self.graph, &mut prepared.graph);
        std::mem::swap(&mut self.node_indices, &mut prepared.node_indices);
        self.topology_revision = prepared.topology_revision;
        rayon::spawn(move || drop(prepared));
    }

    /// Advances on every topology/catalog mutation, including link recomputes.
    /// Together with the document epoch/revision this gives UI result guards a
    /// constant-time check rather than a traversal of the graph every frame.
    pub fn topology_revision(&self) -> u64 {
        self.topology_revision
    }

    /// Number of nodes currently in the network.
    pub fn node_count(&self) -> usize {
        self.graph.node_count()
    }

    /// Number of directed links currently in the network.
    pub fn link_count(&self) -> usize {
        self.graph.edge_count()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn node_list_storage_probe(&self) -> (usize, usize, usize) {
        (
            Arc::strong_count(&self.graph),
            self.graph.raw_nodes().as_ptr() as usize,
            self.graph.raw_edges().as_ptr() as usize,
        )
    }

    /// Identity of the current graph allocation; changes only when the graph is cloned on write.
    pub fn node_list_identity(&self) -> NodeListIdentity {
        NodeListIdentity(Arc::downgrade(&self.graph))
    }

    pub fn node_list_source(&self) -> NodeListSource {
        NodeListSource {
            graph: Arc::clone(&self.graph),
            node_indices: Arc::clone(&self.node_indices),
        }
    }

    pub fn graph_color_source(&self) -> GraphColorSource {
        GraphColorSource {
            graph: Arc::clone(&self.graph),
            node_indices: Arc::clone(&self.node_indices),
        }
    }

    /// Constant-time capture for background hop coloring; no authored settings
    /// or node/link records are copied on the painted UI path.
    pub fn hop_distance_snapshot(&self) -> super::hop_distance::HopDistanceSnapshot {
        super::hop_distance::HopDistanceSnapshot {
            graph: Arc::clone(&self.graph),
        }
    }

    fn topology_changed(&mut self) {
        self.topology_revision = self.topology_revision.wrapping_add(1);
    }

    /// Try generating a new unique NodeId, or return an error if the ID range is exhausted.
    pub fn try_generate_node_id(&mut self) -> Result<NodeId, String> {
        while self.next_node_id < u32::MAX && self.node_indices.contains_key(&self.next_node_id) {
            self.next_node_id += 1;
        }
        if self.next_node_id == u32::MAX {
            return Err(
                "network has exhausted the u32 node ID range; please compact IDs".to_string(),
            );
        }
        let id = self.next_node_id;
        self.next_node_id += 1;
        Ok(id)
    }

    /// Reserve a batch of node IDs without advancing the allocator on failure.
    pub fn reserve_node_ids(&mut self, count: usize) -> Result<Vec<NodeId>, String> {
        let next = self.next_node_id;
        let result = (0..count)
            .map(|_| self.try_generate_node_id())
            .collect::<Result<_, _>>();
        if result.is_err() {
            self.next_node_id = next;
        }
        result
    }

    /// Generates a new unique NodeId, or returns 0 if the ID range is exhausted.
    pub fn generate_node_id(&mut self) -> NodeId {
        match self.try_generate_node_id() {
            Ok(id) => id,
            Err(err) => {
                eprintln!("{err}");
                0
            }
        }
    }

    /// Renumbers nodes 1..=n in graph order and rewrites every reference to the old IDs: links,
    /// azimuth locks on nodes and systems, link assumptions, and facilities. Assumptions with a
    /// missing endpoint are dropped; locks to missing nodes are cleared; a facility attached to a
    /// missing node is pointed at ID 0 (unavailable).
    pub fn compact_node_ids(&mut self) {
        self.topology_changed();
        let graph = Arc::make_mut(&mut self.graph);
        let mut new_indices = std::collections::HashMap::new();
        let mut id_map = std::collections::HashMap::new();
        let mut next_id = 1;

        for ix in graph.node_indices() {
            if let Some(profile) = graph.node_weight_mut(ix) {
                let profile = Arc::make_mut(profile);
                id_map.insert(profile.id, next_id);
                profile.id = next_id;
                new_indices.insert(next_id, ix);
                next_id += 1;
            }
        }

        // Remap antenna_azimuth_target_id on nodes
        for ix in graph.node_indices() {
            if let Some(profile) = graph.node_weight_mut(ix) {
                let profile = Arc::make_mut(profile);
                if let Some(target) = profile.antenna_azimuth_target_id {
                    profile.antenna_azimuth_target_id = id_map.get(&target).copied();
                }
            }
        }

        // Remap antenna_azimuth_target_id on systems
        for system in Arc::make_mut(&mut self.systems).values_mut() {
            if let Some(target) = system.antenna_azimuth_target_id {
                system.antenna_azimuth_target_id = id_map.get(&target).copied();
            }
        }

        // Also update all links to have the correct source_id and target_id
        for edge in graph.edge_indices() {
            if let Some((src_ix, dst_ix)) = graph.edge_endpoints(edge) {
                let src_id = graph.node_weight(src_ix).map(|n| n.id).unwrap();
                let dst_id = graph.node_weight(dst_ix).map(|n| n.id).unwrap();
                if let Some(link) = graph.edge_weight_mut(edge) {
                    link.source_id = src_id;
                    link.target_id = dst_id;
                }
            }
        }

        self.node_indices = Arc::new(new_indices);
        self.next_node_id = next_id;
        std::sync::Arc::make_mut(&mut self.config.directed_link_assumptions).retain_mut(|input| {
            let (Some(&source), Some(&target)) =
                (id_map.get(&input.source_id), id_map.get(&input.target_id))
            else {
                return false;
            };
            input.source_id = source;
            input.target_id = target;
            true
        });
        if let Some(facilities) = &mut self.config.facilities {
            for facility in std::sync::Arc::make_mut(facilities) {
                match &mut facility.service {
                    crate::analysis::facilities::FacilityServiceMode::GraphNode { node_id } => {
                        // A missing attachment remains unavailable rather than landing on
                        // a newly numbered unrelated node.
                        *node_id = id_map.get(node_id).copied().unwrap_or(0);
                    }
                    crate::analysis::facilities::FacilityServiceMode::RfPoint {
                        receiver, ..
                    } => {
                        receiver.antenna_azimuth_target_id = receiver
                            .antenna_azimuth_target_id
                            .and_then(|id| id_map.get(&id).copied());
                    }
                }
            }
        }
    }

    /// Inserts `node`, or replaces the existing node with the same ID. An identical node is a
    /// no-op so it does not bump the topology revision (which invalidates running analysis).
    pub fn add_node(&mut self, node: NodeProfile) {
        if self.get_node(node.id) == Some(&node) {
            return;
        }
        self.topology_changed();
        let id = node.id;
        let graph = Arc::make_mut(&mut self.graph);
        if let Some(&idx) = self.node_indices.get(&id)
            && let Some(existing) = graph.node_weight_mut(idx)
        {
            *existing = Arc::new(node);
            return;
        }
        let idx = graph.add_node(Arc::new(node));
        Arc::make_mut(&mut self.node_indices).insert(id, idx);
    }

    /// Adds or updates a SystemProfile in the network.
    pub fn unused_system_id(&self) -> String {
        (self.systems.len() + 1..)
            .map(|index| format!("System {index}"))
            .find(|id| !self.systems.contains_key(id))
            .expect("a finite catalog has an unused system ID")
    }

    pub fn add_system(&mut self, system: SystemProfile) {
        if self.get_system(&system.id) == Some(&system) {
            return;
        }
        self.topology_changed();
        self.systems_mut().insert(system.id.clone(), system);
    }

    /// Removes a SystemProfile from the network.
    pub fn remove_system(&mut self, id: &str) {
        if !self.systems.contains_key(id) {
            return;
        }
        self.topology_changed();
        self.systems_mut().remove(id);
    }

    /// Retrieves a reference to a SystemProfile by its ID.
    pub fn get_system(&self, id: &str) -> Option<&SystemProfile> {
        self.systems.get(id)
    }

    /// A picker sees both authored profiles and built-ins. An authored profile
    /// wins by ID; sharing a display name never replaces another profile.
    pub fn system_for_selection(&self, id: &str) -> Option<&SystemProfile> {
        self.get_system(id)
            .or_else(|| SystemProfile::builtin_by_id(id))
    }

    /// Built-ins retain their starter order; additional network profiles follow
    /// in name/ID order. Looking at this catalog never changes saved state.
    pub fn available_systems(&self) -> Vec<&SystemProfile> {
        let mut systems: Vec<_> = SystemProfile::builtin_catalog()
            .iter()
            .map(|builtin| self.get_system(&builtin.id).unwrap_or(builtin))
            .collect();
        let mut authored: Vec<_> = self
            .systems
            .values()
            .filter(|system| SystemProfile::builtin_by_id(&system.id).is_none())
            .collect();
        authored.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.id.cmp(&right.id))
        });
        systems.extend(authored);
        systems
    }

    /// Materializes an editable network copy inside the caller's undo gesture.
    /// Returns `Some(true)` only for an insertion, `Some(false)` for an existing
    /// copy, and `None` for an ID outside the built-in catalog.
    pub fn materialize_builtin_system(&mut self, id: &str) -> Option<bool> {
        let builtin = SystemProfile::builtin_by_id(id)?;
        if self.systems.contains_key(id) {
            return Some(false);
        }
        self.add_system(builtin.clone());
        Some(true)
    }

    /// Retrieves a mutable reference to the systems map.
    pub fn systems_mut(&mut self) -> &mut HashMap<String, SystemProfile> {
        Arc::make_mut(&mut self.systems)
    }

    /// Records an actual live field edit before its undo gesture is committed.
    /// Editors must call this after changed controls, never just for obtaining
    /// mutable access: an unchanged open editor must not cancel analysis.
    pub fn mark_systems_changed(&mut self) {
        self.topology_changed();
    }

    /// Adds or updates a `NodeGroup` in the network.
    pub fn add_group(&mut self, group: NodeGroup) {
        if self.get_group(&group.id) == Some(&group) {
            return;
        }
        Arc::make_mut(&mut self.groups).insert(group.id.clone(), group);
    }

    /// Retrieves a reference to a `NodeGroup` by its ID.
    pub fn get_group(&self, id: &str) -> Option<&NodeGroup> {
        self.groups.get(id)
    }

    /// Replaces the group catalog.
    pub fn set_groups(&mut self, groups: Arc<HashMap<String, NodeGroup>>) {
        if Arc::ptr_eq(&self.groups, &groups) || self.groups.as_ref() == groups.as_ref() {
            return;
        }
        self.groups = groups;
    }

    /// Removes a `NodeGroup` from the network catalog and returns it if present.
    pub fn remove_group(&mut self, id: &str) -> Option<NodeGroup> {
        if !self.groups.contains_key(id) {
            return None;
        }
        Arc::make_mut(&mut self.groups).remove(id)
    }

    /// Returns all groups sorted case-insensitively by name, then by ID.
    pub fn available_groups(&self) -> Vec<NodeGroup> {
        let mut list: Vec<NodeGroup> = self.groups.values().cloned().collect();
        list.sort_by_cached_key(|group| (group.name.to_lowercase(), group.id.clone()));
        list
    }

    /// Looks up a group by exact ID, case-insensitive ID, or case-insensitive display name.
    pub fn find_group_by_name_or_id(&self, query: &str) -> Option<NodeGroup> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(exact) = self.groups.get(trimmed) {
            return Some(exact.clone());
        }
        let lower = trimmed.to_lowercase();
        let mut matches: Vec<&NodeGroup> = self
            .groups
            .values()
            .filter(|group| group.id.to_lowercase() == lower || group.name.to_lowercase() == lower)
            .collect();
        matches.sort_by(|a, b| a.id.cmp(&b.id));
        matches.into_iter().next().cloned()
    }

    /// Returns the next cycled swatch color for a newly created group.
    pub fn next_default_group_color(&self) -> [u8; 4] {
        NodeGroup::DEFAULT_COLORS[self.groups.len() % NodeGroup::DEFAULT_COLORS.len()]
    }

    /// Ensures a group exists matching `name` (or creates it with `color`), returning its ID.
    pub fn ensure_group_by_name_with_color(
        &mut self,
        name: &str,
        color: Option<[u8; 4]>,
    ) -> Option<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(existing) = self.find_group_by_name_or_id(trimmed) {
            return Some(existing.id);
        }
        Some(self.insert_named_group(trimmed, color))
    }

    /// Resolves a name entered in a group creation field. A former name may still be
    /// used as another group's ID after a rename, so only display names are compared.
    pub fn ensure_group_by_display_name(
        &mut self,
        name: &str,
        color: Option<[u8; 4]>,
    ) -> Option<String> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        let lower = name.to_lowercase();
        if let Some((id, _)) = self
            .groups
            .iter()
            .filter(|(_, group)| group.name.trim().to_lowercase() == lower)
            .min_by_key(|(id, _)| *id)
        {
            return Some(id.clone());
        }
        Some(self.insert_named_group(name, color))
    }

    /// Inserts a group under an unused ID. The caller has already checked the display name.
    pub(super) fn insert_named_group(&mut self, name: &str, color: Option<[u8; 4]>) -> String {
        let base = NodeGroup::slug_id(name);
        let mut candidate = base.clone();
        let mut suffix: usize = 2;
        while self.groups.contains_key(&candidate) {
            candidate = format!("{base}_{suffix}");
            suffix += 1;
        }
        self.add_group(NodeGroup {
            id: candidate.clone(),
            name: name.to_owned(),
            color,
        });
        candidate
    }

    /// Ensures a group exists matching `name` (creating one with a default swatch if missing).
    pub fn ensure_group_by_name(&mut self, name: &str) -> Option<String> {
        let color = Some(self.next_default_group_color());
        self.ensure_group_by_name_with_color(name, color)
    }

    /// Resolves an `ImportGroupTarget` against `self.groups`, creating any new groups and
    /// returning a sorted, deduplicated list of group IDs.
    pub fn resolve_import_group_target(&mut self, target: &ImportGroupTarget) -> Vec<String> {
        let mut ids = Vec::new();
        for group_id in &target.group_ids {
            if self.groups.contains_key(group_id) && !ids.contains(group_id) {
                ids.push(group_id.clone());
            }
        }
        for part in target.new_group_name.split(';') {
            let color = self.next_default_group_color();
            if let Some(id) = self.ensure_group_by_display_name(part, Some(color))
                && !ids.contains(&id)
            {
                ids.push(id);
            }
        }
        ids.sort();
        ids.dedup();
        ids
    }

    /// Applies an import's chosen groups to the resulting nodes in a candidate network.
    pub fn assign_import_groups(&mut self, ids: &[NodeId], target: &ImportGroupTarget) {
        if ids.is_empty() || target.is_empty() {
            return;
        }
        let groups = self.resolve_import_group_target(target);
        if groups.is_empty() {
            return;
        }
        for id in ids {
            if let Some(mut node) = self.get_node(*id).cloned() {
                for group in &groups {
                    node.add_group(group.as_str());
                }
                self.update_node(*id, node);
            }
        }
    }

    /// Returns sorted node IDs of every node belonging to `group_id`.
    pub fn group_member_ids(&self, group_id: &str) -> Vec<NodeId> {
        let mut ids: Vec<NodeId> = self
            .nodes()
            .filter(|node| node.in_group(group_id))
            .map(|node| node.id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Returns sorted node IDs of every node belonging to no group.
    pub fn ungrouped_node_ids(&self) -> Vec<NodeId> {
        let mut ids: Vec<NodeId> = self
            .nodes()
            .filter(|node| node.groups.is_empty())
            .map(|node| node.id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Retrieves a fully resolved node profile, merging its overrides with its assigned system.
    pub fn resolve_node(&self, id: NodeId) -> Option<ResolvedNodeProfile> {
        let node = self.get_node(id)?;
        let system = node
            .system_id
            .as_ref()
            .and_then(|sid| self.systems.get(sid));
        let mut resolved = node.resolve(system);
        // A locked azimuth tracks the target's position, so it has to be
        // recomputed here rather than read from the stored value. A lock onto
        // the node itself or onto a node that has since been deleted falls back
        // to the stored azimuth.
        if let Some(target_id) = resolved.antenna_azimuth_target_id
            && target_id != resolved.id
            && let Some(target) = self.get_node(target_id)
        {
            resolved.antenna_azimuth_deg = crate::graph::models::bearing_deg(
                resolved.lat,
                resolved.lon,
                target.lat,
                target.lon,
            );
        }
        Some(resolved)
    }

    /// Updates the properties of an existing node.
    /// If the node ID exists, its `NodeProfile` is replaced with `new_profile`.
    pub fn update_node(&mut self, id: NodeId, new_profile: NodeProfile) {
        if self.get_node(id).is_none_or(|node| node == &new_profile) {
            return;
        }
        self.topology_changed();
        if new_profile.radio.site.is_some()
            && self
                .get_node(id)
                .is_some_and(|n| (n.lat, n.lon) != (new_profile.lat, new_profile.lon))
        {
            for peer in Arc::make_mut(&mut self.graph).node_weights_mut() {
                if peer.id != id && new_profile.radio.colocated(peer.radio) {
                    let peer = Arc::make_mut(peer);
                    peer.lat = new_profile.lat;
                    peer.lon = new_profile.lon;
                }
            }
        }
        if let Some(&idx) = self.node_indices.get(&id)
            && let Some(weight) = Arc::make_mut(&mut self.graph).node_weight_mut(idx)
        {
            *weight = Arc::new(new_profile);
        }
    }

    /// Removes a node and all of its associated links from the network.
    /// Petgraph moves at most the final node into the vacated slot.
    pub fn remove_node(&mut self, id: NodeId) {
        if !self.node_indices.contains_key(&id) {
            return;
        }
        self.topology_changed();
        if let Some(idx) = Arc::make_mut(&mut self.node_indices).remove(&id) {
            let graph = Arc::make_mut(&mut self.graph);
            graph.remove_node(idx);
            if let Some(moved) = graph.node_weight(idx) {
                Arc::make_mut(&mut self.node_indices).insert(moved.id, idx);
            }
        }
    }

    /// Retrieves a reference to a node's profile by its ID.
    pub fn get_node(&self, id: NodeId) -> Option<&NodeProfile> {
        self.node_indices
            .get(&id)
            .and_then(|&idx| self.graph.node_weight(idx))
            .map(Arc::as_ref)
    }

    /// Adds a directional link between two nodes.
    /// Both source and target nodes must exist in the network; otherwise the link is silently
    /// dropped and the topology revision is left alone, since nothing changed. No duplicate
    /// check is made.
    pub fn add_link(&mut self, link: DirectedLink) {
        if let (Some(&src), Some(&dst)) = (
            self.node_indices.get(&link.source_id),
            self.node_indices.get(&link.target_id),
        ) {
            if self.graph[src]
                .radio
                .pair_mhz(self.graph[dst].radio, self.frequency_mhz)
                .is_none()
            {
                return;
            }
            self.topology_changed();
            Arc::make_mut(&mut self.graph).add_edge(src, dst, link);
        }
    }

    /// Retrieves all incoming and outgoing links for a specific node.
    /// Returns a tuple of `(incoming_links, outgoing_links)`.
    pub fn get_node_links(&self, id: NodeId) -> (Vec<DirectedLink>, Vec<DirectedLink>) {
        if let Some(&idx) = self.node_indices.get(&id) {
            let incoming = self
                .graph
                .edges_directed(idx, petgraph::Direction::Incoming)
                .map(|e| e.weight().clone())
                .collect();
            let outgoing = self
                .graph
                .edges_directed(idx, petgraph::Direction::Outgoing)
                .map(|e| e.weight().clone())
                .collect();
            (incoming, outgoing)
        } else {
            (Vec::new(), Vec::new())
        }
    }

    /// Removes all links from the network, leaving only the nodes.
    pub fn clear_links(&mut self) {
        self.links_inputs = None;
        if self.graph.edge_count() == 0 {
            return;
        }
        self.topology_changed();
        if let Some(graph) = Arc::get_mut(&mut self.graph) {
            graph.clear_edges();
        } else {
            // A history or worker capture may hold densely connected results.
            // A new link solve needs the nodes in the same order and no edges.
            let mut graph = DiGraph::with_capacity(self.graph.node_count(), 0);
            for node in self.graph.node_weights() {
                graph.add_node(Arc::clone(node));
            }
            self.graph = Arc::new(graph);
        }
    }

    /// Removes all incoming and outgoing links for a given node.
    pub fn remove_links_for_node(&mut self, node_id: NodeId) {
        self.links_inputs = None;
        self.topology_changed();
        if let Some(&idx) = self.node_indices.get(&node_id) {
            Arc::make_mut(&mut self.graph).retain_edges(|g, edge_ix| {
                if let Some((src, dst)) = g.edge_endpoints(edge_ix) {
                    src != idx && dst != idx
                } else {
                    false
                }
            });
        }
    }

    /// Returns an iterator over all links in the network.
    pub fn links(&self) -> impl Iterator<Item = &DirectedLink> {
        self.graph.edge_weights()
    }

    /// The last matching edge in network order, without visiting unrelated links.
    pub fn directed_link(&self, source: NodeId, target: NodeId) -> Option<&DirectedLink> {
        let (&source, &target) = (
            self.node_indices.get(&source)?,
            self.node_indices.get(&target)?,
        );
        self.graph
            .edges_connecting(source, target)
            .max_by_key(|edge| edge.id().index())
            .map(|edge| edge.weight())
    }

    /// Returns an iterator over all nodes in the network.
    pub fn nodes(&self) -> impl Iterator<Item = &NodeProfile> {
        self.graph.node_weights().map(Arc::as_ref)
    }

    /// Exports the current network topology and parameters into a serializable state.
    pub fn to_state(&self) -> MeshState {
        let nodes = self.nodes().cloned().collect();
        let links = self.graph.edge_weights().cloned().collect();
        let systems = self.systems.as_ref().clone();
        let groups = self.groups.as_ref().clone();
        MeshState {
            schema_version: Default::default(),
            extensions: self.config.file_extensions.clone(),
            nodes,
            links,
            systems,
            groups,
            frequency_mhz: self.frequency_mhz,
            config: self.config.clone(),
            next_node_id: self.next_node_id,
            coverage_hex_resolution_m: None,
            coverage_range_m: None,
            links_inputs: self.links_inputs.clone(),
            network_link_cache: self.network_link_cache.clone(),
        }
    }

    /// Reconstructs a `MeshNetwork` from a given `MeshState`. Links whose endpoints are not among
    /// the nodes are dropped. Legacy top-level coverage resolution/range override the config's.
    pub fn from_state(mut state: MeshState) -> Self {
        let mut mesh = Self::new();
        mesh.frequency_mhz = state.frequency_mhz;
        mesh.systems = Arc::new(state.systems);
        let mut groups = state.groups;
        for (key, group) in &mut groups {
            group.id = key.clone();
            let trimmed = group.name.trim();
            group.name = if trimmed.is_empty() {
                key.clone()
            } else {
                trimmed.to_owned()
            };
        }
        if let Some(res) = state.coverage_hex_resolution_m {
            state.config.coverage_hex_resolution_m = res;
        }
        if let Some(range) = state.coverage_range_m {
            state.config.coverage_range_m = range;
        }
        state.config.file_extensions = state.extensions;
        mesh.config = state.config;
        for mut node in state.nodes {
            node.normalize_groups();
            for group_id in &node.groups {
                groups.entry(group_id.clone()).or_insert_with(|| NodeGroup {
                    id: group_id.clone(),
                    name: group_id.clone(),
                    color: None,
                });
            }
            mesh.add_node(node);
        }
        mesh.groups = Arc::new(groups);
        for link in state.links {
            mesh.add_link(link);
        }
        mesh.links_inputs = state.links_inputs;
        let node_ids = mesh.nodes().map(|node| node.id).collect();
        mesh.network_link_cache = state
            .network_link_cache
            .and_then(|cache| cache.validated(&node_ids));

        let max_id = mesh.nodes().map(|n| n.id).max().unwrap_or(0);
        mesh.next_node_id = std::cmp::max(state.next_node_id, max_id.saturating_add(1));
        mesh
    }

    /// Primary route finding based on SNR margin penalty using the A* algorithm.
    ///
    /// This method finds the optimal path between a `source_id` and a `target_id`.
    /// The cost function evaluates links based on their Signal-to-Noise Ratio (SNR).
    ///
    /// Routing Mechanics:
    /// - It considers both forward and reverse link SNRs to ensure symmetrical reliability.
    /// - If a link's combined SNR is <= 0.0 (unusable), it incurs a massive penalty (1000.0).
    /// - Otherwise, a hop penalty of 10.0 is applied, plus a penalty based on how far the SNR is below 30 dB.
    ///   This encourages fewer hops and favors links with high SNR margins.
    /// - A missing reverse link counts as SNR 0, so one-way links are treated as unusable.
    ///
    /// Returns the unitless total cost and the node IDs from source to target, or `None` if either
    /// node is unknown or no path exists (unusable links are penalized, not excluded).
    pub fn shortest_path(
        &self,
        source_id: NodeId,
        target_id: NodeId,
    ) -> Option<(f64, Vec<NodeId>)> {
        let start = *self.node_indices.get(&source_id)?;
        let end = *self.node_indices.get(&target_id)?;

        let res = astar(
            self.graph.as_ref(),
            start,
            |finish| finish == end,
            |e| {
                let fwd_snr = e.weight().snr_db;

                // Fetch reverse link for round-trip costing
                let rev_edge = self.graph.find_edge(e.target(), e.source());
                let rev_snr = rev_edge
                    .map(|idx| self.graph.edge_weight(idx).unwrap().snr_db)
                    .unwrap_or(0.0);

                let combined_snr = fwd_snr.min(rev_snr);

                if combined_snr <= 0.0 {
                    1000.0
                } else {
                    // Weighted Routing: Hop count penalty + SNR margin penalty
                    10.0 + (30.0_f64 - combined_snr).max(1.0)
                }
            },
            |_| 0.0,
        );

        if let Some((cost, path)) = res {
            let path_ids = path
                .into_iter()
                .filter_map(|n| self.graph.node_weight(n))
                .map(|n| n.id)
                .collect();
            Some((cost, path_ids))
        } else {
            None
        }
    }

    /// Finds `k` vertex-disjoint and edge-disjoint paths between a source and target.
    ///
    /// This is a greedy successive-shortest-path search, not true Suurballe/Bhandari: it can
    /// return fewer than `k` paths (or longer ones) than an optimal disjoint set would allow.
    /// Unlike [`Self::shortest_path`], links with combined SNR <= 0 are excluded outright.
    ///
    /// Routing Mechanics:
    /// 1. Runs A* to find the shortest path.
    /// 2. Records the nodes and edges used in that path.
    /// 3. In subsequent iterations, assigns infinite cost (`f64::INFINITY`) to any
    ///    previously used nodes and edges, ensuring the new path is strictly disjoint
    ///    from previous ones (excluding the source and target nodes).
    ///
    /// Returns a vector of tuples: `(cost, overlap_index, path_node_ids)`. The vector is empty if
    /// either node is unknown or no usable path exists. `overlap_index` is the fraction of a
    /// later path's interior nodes shared with the first path; because used nodes are blocked it
    /// is normally 0.
    pub fn disjoint_paths(
        &self,
        source_id: NodeId,
        target_id: NodeId,
        k: usize,
    ) -> Vec<DisjointPath> {
        self.disjoint_paths_cancellable(source_id, target_id, k, &|| false)
            .unwrap_or_default()
    }

    /// Cancellable form of [`Self::disjoint_paths`]; `None` means `canceled` fired and any partial
    /// result was discarded. An unknown node yields `Some(vec![])`, not `None`.
    fn disjoint_paths_cancellable(
        &self,
        source_id: NodeId,
        target_id: NodeId,
        k: usize,
        canceled: &dyn Fn() -> bool,
    ) -> Option<Vec<DisjointPath>> {
        if canceled() {
            return None;
        }
        let start = match self.node_indices.get(&source_id) {
            Some(idx) => *idx,
            None => return Some(Vec::new()),
        };
        let end = match self.node_indices.get(&target_id) {
            Some(idx) => *idx,
            None => return Some(Vec::new()),
        };

        let mut paths = Vec::new();
        let mut removed_nodes = HashSet::new();
        let mut removed_edges = HashSet::new(); // Support Edge-Disjoint as well

        let mut actual_primary_set = HashSet::new();

        for i in 0..k {
            if canceled() {
                return None;
            }
            let res = astar(
                self.graph.as_ref(),
                start,
                |finish| canceled() || finish == end,
                |e| {
                    if canceled() {
                        return f64::INFINITY;
                    }
                    if removed_nodes.contains(&e.source())
                        && e.source() != start
                        && e.source() != end
                    {
                        return f64::INFINITY;
                    }
                    if removed_nodes.contains(&e.target())
                        && e.target() != start
                        && e.target() != end
                    {
                        return f64::INFINITY;
                    }
                    if removed_edges.contains(&(e.source(), e.target())) {
                        return f64::INFINITY;
                    }

                    let fwd_snr = e.weight().snr_db;
                    let rev_edge = self.graph.find_edge(e.target(), e.source());
                    let rev_snr = rev_edge
                        .map(|idx| self.graph.edge_weight(idx).unwrap().snr_db)
                        .unwrap_or(0.0);
                    let combined_snr = fwd_snr.min(rev_snr);

                    if combined_snr <= 0.0 {
                        f64::INFINITY
                    } else {
                        10.0 + (30.0_f64 - combined_snr).max(1.0)
                    }
                },
                |_| 0.0,
            );

            // Cancellation can make the goal callback finish at an arbitrary
            // node. Discard that partial search before inspecting its path.
            if canceled() {
                return None;
            }

            if let Some((cost, path)) = res {
                let mut valid_path = true;
                for &node in &path {
                    if canceled() {
                        return None;
                    }
                    if removed_nodes.contains(&node) && node != start && node != end {
                        valid_path = false;
                        break;
                    }
                }

                if valid_path && cost < f64::INFINITY {
                    let path_ids: Vec<NodeId> = path
                        .iter()
                        .filter_map(|&n| self.graph.node_weight(n))
                        .map(|n| n.id)
                        .collect();

                    // Node Overlap Index calculation
                    let mut overlap_index = 0.0;
                    if i == 0 {
                        for &node in &path {
                            actual_primary_set.insert(node);
                        }
                    } else {
                        let mut shared = 0;
                        for &node in &path {
                            if node != start && node != end && actual_primary_set.contains(&node) {
                                shared += 1;
                            }
                        }
                        let internal_nodes = path.len().saturating_sub(2);
                        overlap_index = if internal_nodes > 0 {
                            shared as f64 / internal_nodes as f64
                        } else {
                            0.0
                        };
                    }

                    paths.push((cost, overlap_index, path_ids));

                    // Add intermediate nodes and edges to removed set for next iteration (Vertex/Edge-Disjoint)
                    for window in path.windows(2) {
                        removed_edges.insert((window[0], window[1]));
                    }
                    for &node in &path {
                        if node != start && node != end {
                            removed_nodes.insert(node);
                        }
                    }
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        (!canceled()).then_some(paths)
    }

    /// Calculates a vulnerability score for each node based on the quality and quantity of its connections.
    ///
    /// Nodes with few or poor quality connections receive a higher vulnerability score.
    /// Nodes with many high-quality connections receive a lower score (down to 0).
    /// Nodes with a score of 0 are omitted from the map. Scores are 1..=20.
    pub fn calculate_vulnerability(&self) -> HashMap<NodeId, usize> {
        self.calculate_vulnerability_cancellable(&std::sync::atomic::AtomicBool::new(false))
            .unwrap_or_default()
    }

    /// The display worker abandons obsolete graphs between nodes. Returns `None` once `cancel` is
    /// set. Each neighbor counts once at its best SNR across both link directions, capped at
    /// 20 dB; two such neighbors reach the 40 "fully robust" total and score no vulnerability.
    pub fn calculate_vulnerability_cancellable(
        &self,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Option<HashMap<NodeId, usize>> {
        use std::sync::atomic::Ordering;
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let mut scores = HashMap::new();
        let nodes: Vec<_> = self.graph.node_indices().collect();

        for &node in &nodes {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let mut robustness = 0.0;
            let mut neighbor_snrs: HashMap<petgraph::graph::NodeIndex, f64> = HashMap::new();

            // Collect the best SNR for each neighbor to avoid double counting symmetric links
            for edge in self
                .graph
                .edges_directed(node, petgraph::Direction::Outgoing)
            {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let target = edge.target();
                let snr = edge.weight().snr_db;
                neighbor_snrs
                    .entry(target)
                    .and_modify(|e| *e = e.max(snr))
                    .or_insert(snr);
            }
            for edge in self
                .graph
                .edges_directed(node, petgraph::Direction::Incoming)
            {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let source = edge.source();
                let snr = edge.weight().snr_db;
                neighbor_snrs
                    .entry(source)
                    .and_modify(|e| *e = e.max(snr))
                    .or_insert(snr);
            }

            for snr in neighbor_snrs.values() {
                if *snr > 0.0 {
                    // Cap each connection's contribution to robustness (e.g., max 20 per connection).
                    robustness += snr.min(20.0);
                }
            }

            // A fully robust node might have robustness >= 40 (e.g., 2 good connections).
            let max_robustness = 40.0;
            if robustness < max_robustness {
                // Score from 1 to 20, where 20 is max vulnerability (0 connections).
                let v = ((max_robustness - robustness) / 2.0) as usize;
                if v > 0
                    && let Some(weight) = self.graph.node_weight(node)
                {
                    scores.insert(weight.id, v);
                }
            }
        }

        Some(scores)
    }

    /// Estimates the reliability of communication between two nodes over multiple paths.
    ///
    /// Mechanics:
    /// - It finds up to 3 disjoint paths between the source and target.
    /// - For each path, it calculates the probability of success (`p_path`) based on link SNRs.
    /// - Link success probability is heuristically modeled as `(SNR / 20.0)`, clamped between 0 and 1.
    /// - A path's success probability is the product of its constituent links' success probabilities.
    /// - The total multi-path reliability is calculated as `1.0 - (probability of all paths failing)`.
    pub fn multi_hop_reliability(&self, source_id: NodeId, target_id: NodeId) -> f64 {
        self.multi_hop_reliability_cancellable(source_id, target_id, &|| false)
            .unwrap_or(0.0)
    }

    /// Cancellable form of [`Self::multi_hop_reliability`]; `None` means canceled. Unknown nodes
    /// or no path give `Some(0.0)`. Expensive (up to three path searches), so run off the UI thread.
    pub(crate) fn multi_hop_reliability_cancellable(
        &self,
        source_id: NodeId,
        target_id: NodeId,
        canceled: &dyn Fn() -> bool,
    ) -> Option<f64> {
        self.route_reliability_cancellable(source_id, target_id, canceled)
            .map(|details| details.probability)
    }

    pub(crate) fn route_reliability_cancellable(
        &self,
        source_id: NodeId,
        target_id: NodeId,
        canceled: &dyn Fn() -> bool,
    ) -> Option<RouteReliability> {
        let mut details = RouteReliability::default();
        let paths =
            self.disjoint_paths_cancellable(source_id, target_id, details.routes.len(), canceled)?;
        let mut p_fail_total = 1.0;
        for (slot, (_, _, path_nodes)) in details.routes.iter_mut().zip(paths) {
            let mut p_path = 1.0;
            for window in path_nodes.windows(2) {
                if canceled() {
                    return None;
                }
                if let (Some(&u), Some(&v)) = (
                    self.node_indices.get(&window[0]),
                    self.node_indices.get(&window[1]),
                ) && let Some(edge_idx) = self.graph.find_edge(u, v)
                {
                    let link = self.graph.edge_weight(edge_idx).unwrap();
                    let p_link = (link.snr_db / 20.0).clamp(0.0, 1.0);
                    p_path *= p_link;
                }
            }
            *slot = Some(RouteProbability {
                hops: path_nodes.len().saturating_sub(1),
                probability: p_path,
            });
            p_fail_total *= 1.0 - p_path;
        }

        details.probability = 1.0 - p_fail_total;
        (!canceled()).then_some(details)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RouteProbability {
    pub hops: usize,
    pub probability: f64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RouteReliability {
    pub probability: f64,
    pub routes: [Option<RouteProbability>; 3],
}

#[cfg(test)]
#[path = "routing/color_tests.rs"]
mod color_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adopting_a_prepared_graph_keeps_live_configuration_and_links() {
        let mut mesh = MeshNetwork::new();
        mesh.frequency_mhz = 915.0;
        mesh.config.snr_color_marginal = 7.0;
        mesh.add_node(NodeProfile {
            id: 1,
            ..Default::default()
        });
        mesh.add_node(NodeProfile {
            id: 2,
            ..Default::default()
        });
        mesh.add_link(DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 100.0,
            snr_db: 5.0,
            rsl_dbm: -95.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let mut staged = mesh.analysis_source_snapshot();
        let mut node = staged.get_node(1).unwrap().clone();
        node.name = "updated".into();
        staged.update_node(1, node);
        let revision = staged.topology_revision();
        mesh.adopt_prepared_graph(staged);
        assert_eq!(mesh.get_node(1).unwrap().name, "updated");
        assert_eq!(mesh.get_node(2).unwrap().id, 2);
        assert_eq!(mesh.links().count(), 1);
        assert_eq!(mesh.frequency_mhz, 915.0);
        assert_eq!(mesh.config.snr_color_marginal, 7.0);
        assert_eq!(mesh.topology_revision(), revision);
    }

    #[test]
    fn pocket_defaults_existing_networks_offer_builtins_without_mutation() {
        let state: MeshState =
            serde_json::from_str(r#"{"nodes":[],"links":[],"systems":{},"frequency_mhz":915.0}"#)
                .unwrap();
        let mesh = MeshNetwork::from_state(state);
        let before = serde_json::to_value(mesh.to_state()).unwrap();
        let revision = mesh.topology_revision();
        let available = mesh.available_systems();
        assert_eq!(available[0].name, "Basic - Single-Story");
        let pocket = mesh
            .system_for_selection("ridgecast.builtin.pocket-node.v1")
            .unwrap();
        assert_eq!(pocket.name, "Pocket Node");
        assert_eq!(pocket.antenna_gain_dbi, 0.0);
        assert!(available.iter().any(|system| system.id == pocket.id));
        assert_eq!(serde_json::to_value(mesh.to_state()).unwrap(), before);
        assert_eq!(mesh.topology_revision(), revision);
        assert!(mesh.systems.is_empty());
    }

    #[test]
    fn a_link_dropped_for_a_missing_endpoint_does_not_bump_the_topology_revision() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            ..NodeProfile::default()
        });
        let link = DirectedLink {
            source_id: 1,
            target_id: 99,
            path_loss_db: 120.0,
            snr_db: 10.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        };
        let revision = mesh.topology_revision();
        mesh.add_link(link);
        assert_eq!(mesh.topology_revision(), revision);
        assert_eq!(mesh.links().count(), 0);
    }

    #[test]
    fn pocket_defaults_materialization_preserves_custom_profiles_and_is_idempotent() {
        let mut mesh = MeshNetwork::new();
        let pocket_id = super::super::models::POCKET_NODE_SYSTEM_ID;
        mesh.remove_system(pocket_id);
        mesh.add_system(SystemProfile {
            id: "custom-pocket".into(),
            name: "Pocket Node".into(),
            tx_power_dbm: 17.0,
            noise_equivalent_bandwidth_hz: 250_000.0,
            ..SystemProfile::default()
        });
        let before = mesh.to_state();
        let revision = mesh.topology_revision();
        assert_eq!(mesh.materialize_builtin_system("unknown"), None);
        assert_eq!(mesh.topology_revision(), revision);
        assert_eq!(mesh.materialize_builtin_system(pocket_id), Some(true));
        assert_ne!(mesh.topology_revision(), revision);
        assert_eq!(mesh.get_system(pocket_id).unwrap().tx_power_dbm, 22.0);
        assert_eq!(mesh.get_system("custom-pocket").unwrap().tx_power_dbm, 17.0);
        assert_eq!(
            mesh.get_system("custom-pocket")
                .unwrap()
                .noise_equivalent_bandwidth_hz,
            250_000.0
        );
        assert_eq!(
            mesh.available_systems()
                .iter()
                .filter(|system| system.name == "Pocket Node")
                .count(),
            2
        );

        mesh.systems_mut().get_mut(pocket_id).unwrap().tx_power_dbm = 19.0;
        let revision = mesh.topology_revision();
        assert_eq!(mesh.materialize_builtin_system(pocket_id), Some(false));
        assert_eq!(mesh.get_system(pocket_id).unwrap().tx_power_dbm, 19.0);
        assert_eq!(
            mesh.system_for_selection(pocket_id).unwrap().tx_power_dbm,
            19.0
        );
        assert_eq!(mesh.topology_revision(), revision);
        // Undo restores the absence of the materialized profile without losing
        // the authored profile that happens to have the same display name.
        let restored = MeshNetwork::from_state(before);
        assert!(restored.get_system(pocket_id).is_none());
        assert_eq!(
            restored.get_system("custom-pocket").unwrap().tx_power_dbm,
            17.0
        );
    }

    #[test]
    fn pocket_defaults_materialized_radio_edits_do_not_rewrite_frozen_snapshots() {
        let mut mesh = MeshNetwork::new();
        let pocket_id = super::super::models::POCKET_NODE_SYSTEM_ID;
        let frozen = NodeProfile::default().resolve(mesh.system_for_selection(pocket_id));
        mesh.systems_mut()
            .get_mut(pocket_id)
            .unwrap()
            .antenna_gain_dbi = 7.0;
        let current = NodeProfile::default().resolve(mesh.system_for_selection(pocket_id));
        assert_eq!(current.antenna_gain_dbi, 7.0);
        assert_eq!(frozen.antenna_gain_dbi, 0.0);
        assert_eq!(frozen.noise_equivalent_bandwidth_hz, 62_500.0);
    }

    #[test]
    fn analysis_capture_shares_backing_storage_and_keeps_source_edits_isolated() {
        let mut mesh = MeshNetwork::new();
        for id in [20, 10] {
            mesh.add_node(NodeProfile {
                id,
                ..NodeProfile::default()
            });
        }
        mesh.add_link(DirectedLink {
            source_id: 20,
            target_id: 10,
            path_loss_db: 120.0,
            snr_db: 12.0,
            rsl_dbm: -92.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        mesh.config.facilities = Some(Arc::new(Vec::new()));
        mesh.config.directed_link_assumptions =
            Arc::new(vec![crate::analysis::assumptions::DirectedLinkAssumption {
                source_id: 20,
                target_id: 10,
                phy_rate_bps: Some(4800.0),
                ..Default::default()
            }]);
        let before = serde_json::to_value(mesh.to_state()).unwrap();
        let capture = mesh.analysis_source_snapshot();
        assert!(Arc::ptr_eq(&mesh.graph, &capture.graph));
        assert!(Arc::ptr_eq(&mesh.node_indices, &capture.node_indices));
        assert!(Arc::ptr_eq(&mesh.systems, &capture.systems));
        assert!(Arc::ptr_eq(
            &mesh.config.directed_link_assumptions,
            &capture.config.directed_link_assumptions
        ));
        assert!(Arc::ptr_eq(
            mesh.config.facilities.as_ref().unwrap(),
            capture.config.facilities.as_ref().unwrap()
        ));

        let mut edited = mesh.get_node(20).unwrap().clone();
        edited.lat = 48.0;
        mesh.update_node(20, edited);
        // A graph COW copies handles for the untouched profiles, rather than
        // cloning their authored strings/risk groups/antenna samples.
        let untouched_ix = capture.node_indices[&10];
        assert!(Arc::ptr_eq(
            mesh.graph.node_weight(untouched_ix).unwrap(),
            capture.graph.node_weight(untouched_ix).unwrap()
        ));
        mesh.remove_node(10);
        mesh.clear_links();
        let system_id = mesh.systems.keys().next().unwrap().clone();
        mesh.remove_system(&system_id);
        Arc::make_mut(&mut mesh.config.directed_link_assumptions).clear();
        mesh.config.facilities = None;
        assert_eq!(serde_json::to_value(capture.to_state()).unwrap(), before);

        // Dense mapping and authored rates still correspond to the captured
        // graph even when the live graph has removed/reordered its nodes.
        let snapshot = std::thread::spawn(move || {
            crate::analysis::builder::build_snapshot(&capture, &Default::default()).0
        })
        .join()
        .unwrap();
        assert_eq!(&*snapshot.node_project_ids, &[10, 20]);
        assert_eq!(snapshot.edges.len(), 1);
        assert_eq!((snapshot.edges[0].from, snapshot.edges[0].to), (1, 0));
        assert_eq!(snapshot.edges[0].phy_rate_bps, 4800.0);
    }

    #[test]
    fn unchanged_editor_access_and_reads_preserve_analysis_identity() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 10,
            ..NodeProfile::default()
        });
        let revision = mesh.topology_revision();
        let capture = mesh.analysis_source_snapshot();
        let _ = mesh.systems_mut();
        let same = mesh.get_node(10).unwrap().clone();
        mesh.update_node(10, same);
        assert_eq!(mesh.topology_revision(), revision);
        assert!(Arc::ptr_eq(&mesh.graph, &capture.graph));
        drop(capture);
        assert_eq!(Arc::strong_count(&mesh.graph), 1);
        assert_eq!(Arc::strong_count(&mesh.node_indices), 1);
    }

    #[test]
    fn a_live_catalog_edit_invalidates_analysis_before_undo_commit() {
        let mut mesh = MeshNetwork::new();
        let capture = mesh.analysis_source_snapshot();
        let revision = mesh.topology_revision();
        let id = mesh.systems.keys().next().unwrap().clone();
        let original_power = mesh.get_system(&id).unwrap().tx_power_dbm;
        mesh.systems_mut().get_mut(&id).unwrap().tx_power_dbm = original_power + 1.0;
        mesh.mark_systems_changed();
        assert_ne!(mesh.topology_revision(), revision);
        assert_eq!(
            capture.get_system(&id).unwrap().tx_power_dbm,
            original_power
        );
        assert_eq!(
            mesh.get_system(&id).unwrap().tx_power_dbm,
            original_power + 1.0
        );
    }

    #[test]
    fn a_locked_azimuth_tracks_its_target_and_survives_a_missing_one() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 100,
            lat: 47.6,
            lon: -122.3,
            ..NodeProfile::default()
        });
        // Due east of the hub, aimed back at it.
        mesh.add_node(NodeProfile {
            id: 101,
            lat: 47.6,
            lon: -122.2,
            antenna_directional: Some(true),
            antenna_azimuth_deg: Some(0.0),
            antenna_azimuth_target_id: Some(100),
            ..NodeProfile::default()
        });

        let resolved = mesh.resolve_node(101).unwrap();
        assert_eq!(resolved.antenna_azimuth_target_id, Some(100));
        assert!((resolved.antenna_azimuth_deg - 270.0).abs() < 0.1);

        // Deleting the target leaves the stored azimuth in place rather than
        // dropping the antenna's aim to an arbitrary heading.
        mesh.remove_node(100);
        let resolved = mesh.resolve_node(101).unwrap();
        assert_eq!(resolved.antenna_azimuth_deg, 0.0);
    }

    #[test]
    fn a_system_azimuth_lock_is_inherited_by_its_nodes() {
        let mut mesh = MeshNetwork::new();
        mesh.add_system(SystemProfile {
            id: "sector".into(),
            antenna_directional: true,
            antenna_azimuth_target_id: Some(100),
            ..SystemProfile::default()
        });
        mesh.add_node(NodeProfile {
            id: 100,
            lat: 47.7,
            lon: -122.3,
            ..NodeProfile::default()
        });
        // Due south of the hub, so the inherited lock points it north.
        mesh.add_node(NodeProfile {
            id: 101,
            lat: 47.6,
            lon: -122.3,
            system_id: Some("sector".into()),
            ..NodeProfile::default()
        });

        let resolved = mesh.resolve_node(101).unwrap();
        assert!(resolved.antenna_directional);
        assert!((resolved.antenna_azimuth_deg - 0.0).abs() < 0.1);
    }

    #[test]
    fn test_network_config_serialization() {
        let mut mesh = MeshNetwork::new();
        mesh.config.snr_color_good = 35.0;
        mesh.config.snr_color_fair = 15.0;
        mesh.config.snr_color_marginal = -5.0;
        mesh.config.best_unit_threshold = 12.0;
        mesh.config.coverage_hex_resolution_m = 25.0;
        mesh.config.coverage_range_m = 12500.0;

        let state = mesh.to_state();
        let serialized_json = serde_json::to_string(&state).unwrap();

        // Assert that the serialized JSON contains a "config" section with correct values
        assert!(serialized_json.contains("\"config\""));
        assert!(serialized_json.contains("\"snr_color_good\":35.0"));
        assert!(serialized_json.contains("\"best_unit_threshold\":12.0"));
        assert!(serialized_json.contains("\"coverage_hex_resolution_m\":25.0"));
        assert!(serialized_json.contains("\"coverage_range_m\":12500.0"));

        let deserialized_state: MeshState = serde_json::from_str(&serialized_json).unwrap();
        let reconstructed_mesh = MeshNetwork::from_state(deserialized_state);

        assert_eq!(reconstructed_mesh.config.snr_color_good, 35.0);
        assert_eq!(reconstructed_mesh.config.snr_color_fair, 15.0);
        assert_eq!(reconstructed_mesh.config.snr_color_marginal, -5.0);
        assert_eq!(reconstructed_mesh.config.best_unit_threshold, 12.0);
        assert_eq!(reconstructed_mesh.config.coverage_hex_resolution_m, 25.0);
        assert_eq!(reconstructed_mesh.config.coverage_range_m, 12500.0);
    }

    #[test]
    fn test_network_config_defaults() {
        // Assert deserialization of old states that lack config section
        let json_without_config = r#"{"nodes":[],"links":[],"systems":{},"frequency_mhz":915.0}"#;
        let state: MeshState = serde_json::from_str(json_without_config).unwrap();
        let mesh = MeshNetwork::from_state(state);

        assert_eq!(mesh.config.snr_color_good, 20.0);
        assert_eq!(mesh.config.snr_color_fair, 10.0);
        assert_eq!(mesh.config.snr_color_marginal, 0.0);
        assert_eq!(mesh.config.best_unit_threshold, 10.0);
        assert_eq!(mesh.config.coverage_hex_resolution_m, 50.0);
        assert_eq!(mesh.config.coverage_range_m, 5000.0);
    }

    #[test]
    fn smooth_coverage_defaults_on_for_old_networks_and_preserves_an_opt_out() {
        for json in [
            r#"{"nodes":[],"links":[],"frequency_mhz":915.0}"#,
            r#"{"nodes":[],"links":[],"frequency_mhz":915.0,"config":{}}"#,
        ] {
            let state: MeshState = serde_json::from_str(json).unwrap();
            let saved = serde_json::to_value(MeshNetwork::from_state(state).to_state()).unwrap();
            assert_eq!(saved["config"]["smooth_coverage_colors"], true);
        }
        let state: MeshState = serde_json::from_str(
            r#"{"nodes":[],"links":[],"frequency_mhz":915.0,"config":{"smooth_coverage_colors":false}}"#
        ).unwrap();
        let saved = serde_json::to_value(MeshNetwork::from_state(state).to_state()).unwrap();
        assert_eq!(saved["config"]["smooth_coverage_colors"], false);
    }

    #[test]
    fn test_network_config_aliases_and_fallbacks() {
        // Test alias support inside config block
        let json_aliases = r#"{
            "nodes":[],"links":[],"systems":{},"frequency_mhz":915.0,
            "config": {
                "hex_size": 15.0,
                "range_m": 8000.0
            }
        }"#;
        let state: MeshState = serde_json::from_str(json_aliases).unwrap();
        let mesh = MeshNetwork::from_state(state);
        assert_eq!(mesh.config.coverage_hex_resolution_m, 15.0);
        assert_eq!(mesh.config.coverage_range_m, 8000.0);

        // Test top-level fallbacks in MeshState
        let json_top_level = r#"{
            "nodes":[],"links":[],"systems":{},"frequency_mhz":915.0,
            "coverage_hex_resolution_m": 20.0,
            "coverage_range_m": 7000.0
        }"#;
        let state: MeshState = serde_json::from_str(json_top_level).unwrap();
        let mesh = MeshNetwork::from_state(state);
        assert_eq!(mesh.config.coverage_hex_resolution_m, 20.0);
        assert_eq!(mesh.config.coverage_range_m, 7000.0);
    }

    #[test]
    fn test_remove_links_for_node_incident_links_cleared() {
        let mut mesh = MeshNetwork::new();
        for id in 1..=3 {
            mesh.add_node(NodeProfile {
                id,
                ..Default::default()
            });
        }
        mesh.add_link(DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 100.0,
            snr_db: 20.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        mesh.add_link(DirectedLink {
            source_id: 2,
            target_id: 3,
            path_loss_db: 100.0,
            snr_db: 20.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        assert_eq!(mesh.links().count(), 2);
        mesh.remove_links_for_node(2);
        let remaining: Vec<_> = mesh.links().map(|e| (e.source_id, e.target_id)).collect();
        assert!(
            remaining.is_empty(),
            "Expected all incident links to be removed, got: {remaining:?}"
        );
    }

    #[test]
    fn test_from_state_with_max_node_id_no_overflow() {
        let mut state = MeshNetwork::new().to_state();
        state.nodes.push(NodeProfile {
            id: u32::MAX,
            ..Default::default()
        });
        let mut mesh = MeshNetwork::from_state(state);
        assert_eq!(mesh.next_node_id, u32::MAX);
        assert!(mesh.try_generate_node_id().is_err());
    }

    #[test]
    fn bulk_id_reservation_rolls_back_if_the_full_batch_will_not_fit() {
        let mut mesh = MeshNetwork::new();
        mesh.next_node_id = u32::MAX - 1;

        assert!(mesh.reserve_node_ids(2).is_err());
        assert_eq!(mesh.reserve_node_ids(1).unwrap(), [u32::MAX - 1]);
        assert!(mesh.reserve_node_ids(1).is_err());
    }

    #[test]
    fn test_compact_node_ids_remaps_antenna_azimuth_target_id() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 10,
            antenna_azimuth_target_id: Some(20),
            ..Default::default()
        });
        mesh.add_node(NodeProfile {
            id: 20,
            ..Default::default()
        });
        let system = crate::graph::models::SystemProfile {
            id: "test_sys".to_string(),
            antenna_azimuth_target_id: Some(20),
            ..Default::default()
        };
        mesh.add_system(system);

        mesh.compact_node_ids();

        let n1 = mesh.get_node(1).expect("node 1 should exist");
        assert_eq!(n1.antenna_azimuth_target_id, Some(2));
        let sys = mesh.get_system("test_sys").expect("system should exist");
        assert_eq!(sys.antenna_azimuth_target_id, Some(2));
    }

    #[test]
    fn groups_crud_target_resolution_and_orphan_synthesis() {
        let mut mesh = MeshNetwork::new();
        let g1 = mesh.ensure_group_by_name("County North").unwrap();
        assert_eq!(g1, "county_north");
        assert_eq!(mesh.ensure_group_by_name("county north").unwrap(), g1);
        assert!(mesh.find_group_by_name_or_id("COUNTY NORTH").is_some());

        let target = ImportGroupTarget {
            group_ids: vec![g1.clone()],
            new_group_name: "Backbone ; Valley".to_string(),
        };
        let resolved = mesh.resolve_import_group_target(&target);
        assert_eq!(resolved, vec!["backbone", "county_north", "valley"]);

        let mut state = mesh.to_state();
        state.nodes.push(NodeProfile {
            id: 1,
            name: "Alpha".to_string(),
            groups: vec![" legacy_group ".to_string(), "county_north".to_string()],
            ..Default::default()
        });
        let loaded = MeshNetwork::from_state(state);
        let orphan = loaded
            .get_group("legacy_group")
            .expect("missing group in catalog should be synthesized");
        assert_eq!(orphan.name, "legacy_group");
        assert_eq!(
            loaded.get_node(1).unwrap().groups,
            vec!["county_north", "legacy_group"]
        );
        assert_eq!(loaded.group_member_ids("county_north"), vec![1]);
    }

    #[test]
    fn group_catalog_edits_do_not_bump_topology_revision() {
        let mut mesh = MeshNetwork::new();
        let initial = mesh.topology_revision();
        mesh.add_group(NodeGroup {
            id: "alpha".into(),
            name: "Alpha".into(),
            color: None,
        });
        assert_eq!(mesh.topology_revision(), initial);

        let mut replacement = HashMap::new();
        replacement.insert(
            "beta".to_string(),
            NodeGroup {
                id: "beta".into(),
                name: "Beta".into(),
                color: Some([1, 2, 3, 255]),
            },
        );
        mesh.set_groups(Arc::new(replacement));
        assert_eq!(mesh.topology_revision(), initial);

        assert!(mesh.remove_group("beta").is_some());
        assert_eq!(mesh.topology_revision(), initial);
    }

    #[test]
    fn from_state_normalizes_mismatched_group_ids_and_blank_names() {
        let mesh = MeshNetwork::new();
        let mut state = mesh.to_state();
        state.groups.insert(
            "north_sector".into(),
            NodeGroup {
                id: "stale_id".into(),
                name: "   ".into(),
                color: None,
            },
        );
        state.groups.insert(
            "south_sector".into(),
            NodeGroup {
                id: "wrong_id".into(),
                name: "  South Sector  ".into(),
                color: None,
            },
        );
        let loaded = MeshNetwork::from_state(state);
        let north = loaded.get_group("north_sector").unwrap();
        assert_eq!(north.id, "north_sector");
        assert_eq!(north.name, "north_sector");
        let south = loaded.get_group("south_sector").unwrap();
        assert_eq!(south.id, "south_sector");
        assert_eq!(south.name, "South Sector");
    }
}
