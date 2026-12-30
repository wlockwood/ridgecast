use std::sync::Arc;

/// Dense node index into [`NetworkSnapshot::nodes`], assigned in project-ID order. Not a project
/// `NodeId`; `u16` caps a snapshot at 65,535 nodes.
pub type NodeIx = u16;
/// Dense edge index into [`NetworkSnapshot::edges`].
pub type EdgeIx = u32;

/// Version stamp of the project state a snapshot came from; results and caches are only valid
/// against the same revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct ScenarioRevision(pub u64);

/// A node as the analysis sees it; the project object is reached through `project_id`.
#[derive(Clone, Debug)]
pub struct AnalysisNode {
    pub node_type: crate::graph::models::NodeType,
    pub radio: crate::graph::radio::Radio,
    pub ix: NodeIx,
    pub project_id: crate::graph::models::NodeId,
    pub display_name: String,
    pub enabled: bool,
    pub is_marker: bool,
    pub is_backbone: bool,
    pub shared_risk_groups: Arc<[String]>,
}

/// One directed link `from -> to`; the reverse direction is a separate edge (or absent).
#[derive(Clone, Debug)]
pub struct AnalysisEdge {
    pub ix: EdgeIx,
    pub from: NodeIx,
    pub to: NodeIx,
    pub rx_power_dbm: f32,
    /// Fade margin above the effective noise floor, in dB.
    pub rx_margin_db: f32,
    /// Modeled chance a transmission succeeds, `0.0..=1.0`; see `SuccessProbabilityModel`.
    pub success_probability: f32,
    /// PHY rate in bits per second; `0.0` means unavailable, not zero capacity.
    pub phy_rate_bps: f64,
    /// Fraction of PHY airtime carrying payload.
    pub protocol_efficiency: f32,
    /// Explicit cost in ms. NaN means unknown; zero is a genuine zero cost.
    pub latency_ms: f32,
    pub channel_id: Option<String>,
    pub radio_id_from: Option<String>,
    pub radio_id_to: Option<String>,
    pub shared_risk_groups: Arc<[String]>,
}

/// Immutable analysis graph, cheap to clone (all storage is `Arc`) and safe to send to workers.
/// Built only by `builder::build_snapshot`.
#[derive(Clone)]
pub struct NetworkSnapshot {
    pub revision: ScenarioRevision,
    pub nodes: Arc<[AnalysisNode]>,
    pub edges: Arc<[AnalysisEdge]>,
    /// Adjacency lists hold edge indices.
    pub outgoing: Arc<[Arc<[EdgeIx]>]>,
    pub incoming: Arc<[Arc<[EdgeIx]>]>,
    /// Row-major `V * V` table of directed edges, or empty for large networks; use
    /// [`NetworkSnapshot::find_edge`] rather than reading it.
    pub edge_by_pair: Arc<[Option<EdgeIx>]>,
    /// Maps dense analysis indices back to project objects.
    pub node_project_ids: Arc<[crate::graph::models::NodeId]>,
    /// Whether any edge latency comes from an explicit model. Unknown edges
    /// remain unavailable and are excluded from latency-oriented searches.
    pub latency_modeled: bool,
}

impl NetworkSnapshot {
    /// Row-major index of `(from, to)` in `edge_by_pair`.
    pub fn pair_offset(&self, from: NodeIx, to: NodeIx) -> usize {
        let v = self.nodes.len();
        usize::from(from) * v + usize::from(to)
    }

    /// The directed edge from `from` to `to`, if the graph has one.
    ///
    /// Prefer this over indexing `edge_by_pair`: that table is only built for
    /// networks small enough to afford `V^2` entries, and is empty above that
    /// bound, where this falls back to binary-searching the sorted adjacency.
    /// Indexing the table directly is therefore wrong for a large network.
    pub fn find_edge(&self, from: NodeIx, to: NodeIx) -> Option<EdgeIx> {
        if !self.edge_by_pair.is_empty() {
            return self.edge_by_pair[self.pair_offset(from, to)];
        }
        // `outgoing` is sorted by the far endpoint, which the builder and the
        // test fixtures both guarantee.
        let outgoing = &self.outgoing[usize::from(from)];
        outgoing
            .binary_search_by_key(&to, |&edge_ix| self.edges[edge_ix as usize].to)
            .ok()
            .map(|position| outgoing[position])
    }
}

/// What counts as a usable link. Thresholds are integers so the policy hashes into cache keys.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct LinkPolicy {
    /// Minimum fade margin in tenths of a dB (so `75` is 7.5 dB).
    pub minimum_margin_db_tenths: i16,
    /// Minimum success probability in parts per million.
    pub minimum_success_ppm: u32,
    pub minimum_phy_rate_bps: u64,
    /// Not consulted by [`LinkPolicy::accepts`]; disabled nodes are excluded when the snapshot
    /// is built (see `SnapshotOptions::include_disabled`).
    pub require_enabled_radios: bool,
}

impl LinkPolicy {
    /// True when the edge meets the margin, success and rate floors. Margin is rounded to tenths
    /// of a dB before comparing, so it matches how the thresholds are stored.
    pub fn accepts(&self, edge: &AnalysisEdge) -> bool {
        let margin_tenths = (edge.rx_margin_db * 10.0).round() as i16;
        let success_ppm = (edge.success_probability.clamp(0.0, 1.0) * 1_000_000.0).round() as u32;

        margin_tenths >= self.minimum_margin_db_tenths
            && success_ppm >= self.minimum_success_ppm
            && edge.phy_rate_bps >= self.minimum_phy_rate_bps as f64
    }
}
