//! Hand-built graph fixtures for analysis unit tests.
//!
//! These construct a [`NetworkSnapshot`] directly rather than going through a
//! `MeshNetwork`, so topology tests stay independent of propagation, terrain,
//! and the project model. Margins default to a comfortably usable value; tests
//! that care about a policy floor set their own.

#![allow(dead_code)]

use std::sync::Arc;

use super::snapshot::{
    AnalysisEdge, AnalysisNode, EdgeIx, LinkPolicy, NetworkSnapshot, NodeIx, ScenarioRevision,
};

/// Fade margin given to a fixture link unless the test asks for another value.
pub const DEFAULT_MARGIN_DB: f32 = 20.0;

/// Incremental builder for a synthetic snapshot.
pub struct SnapshotBuilder {
    names: Vec<String>,
    backbone: Vec<bool>,
    risk_groups: Vec<Vec<String>>,
    edges: Vec<(NodeIx, NodeIx, f32)>,
    latency_modeled: bool,
}

impl SnapshotBuilder {
    /// Starts a graph whose nodes are named `n0..n{count-1}`.
    pub fn with_nodes(count: usize) -> Self {
        Self {
            names: (0..count).map(|i| format!("n{i}")).collect(),
            backbone: vec![false; count],
            risk_groups: vec![Vec::new(); count],
            edges: Vec::new(),
            latency_modeled: true,
        }
    }

    /// Marks a node as part of the intended backbone.
    pub fn backbone(mut self, node: NodeIx) -> Self {
        self.backbone[usize::from(node)] = true;
        self
    }

    /// Puts a node in a failure domain.
    pub fn risk(mut self, node: NodeIx, group: &str) -> Self {
        self.risk_groups[usize::from(node)].push(group.to_string());
        self
    }

    /// Adds one directed edge.
    pub fn directed(mut self, from: NodeIx, to: NodeIx, margin_db: f32) -> Self {
        self.edges.push((from, to, margin_db));
        self
    }

    /// Adds both directions of a link at the same margin.
    pub fn mutual(self, a: NodeIx, b: NodeIx) -> Self {
        self.mutual_at(a, b, DEFAULT_MARGIN_DB)
    }

    /// Adds both directions of a link at a chosen margin.
    pub fn mutual_at(self, a: NodeIx, b: NodeIx, margin_db: f32) -> Self {
        self.directed(a, b, margin_db).directed(b, a, margin_db)
    }

    /// Adds mutual links along a sequence of nodes.
    pub fn chain_through(mut self, path: &[NodeIx]) -> Self {
        for pair in path.windows(2) {
            self = self.mutual(pair[0], pair[1]);
        }
        self
    }

    /// Removes the fixture's default 1 ms-per-hop latency model (every edge is built with
    /// `latency_ms = 1.0`; this only clears the snapshot's `latency_modeled` flag).
    pub fn without_latency_model(mut self) -> Self {
        self.latency_modeled = false;
        self
    }

    /// Finishes the snapshot with the builder's invariants: node project IDs equal their
    /// indices, the dense pair table is always built, adjacency is sorted by far endpoint, and
    /// declaring the same directed pair twice panics.
    pub fn build(self) -> NetworkSnapshot {
        let node_count = self.names.len();
        let nodes: Vec<AnalysisNode> = (0..node_count)
            .map(|i| AnalysisNode {
                ix: i as NodeIx,
                project_id: i as crate::graph::models::NodeId,
                display_name: self.names[i].clone(),
                enabled: true,
                is_backbone: self.backbone[i],
                shared_risk_groups: Arc::from(self.risk_groups[i].clone()),
            })
            .collect();

        let mut edge_by_pair = vec![None; node_count * node_count];
        let mut edges = Vec::with_capacity(self.edges.len());
        for (from, to, margin_db) in self.edges {
            let offset = usize::from(from) * node_count + usize::from(to);
            assert!(
                edge_by_pair[offset].is_none(),
                "fixture declares {from} -> {to} twice"
            );
            let ix = edges.len() as EdgeIx;
            edge_by_pair[offset] = Some(ix);
            edges.push(AnalysisEdge {
                ix,
                from,
                to,
                rx_power_dbm: -90.0 + margin_db,
                rx_margin_db: margin_db,
                // A fixture is a topology statement, so links are reliable
                // unless a test deliberately lowers the margin and supplies its
                // own probability expectations.
                success_probability: 1.0,
                phy_rate_bps: 1_000_000.0,
                protocol_efficiency: 1.0,
                latency_ms: 1.0,
                channel_id: None,
                radio_id_from: None,
                radio_id_to: None,
                shared_risk_groups: Arc::from(Vec::new()),
            });
        }

        let mut outgoing: Vec<Vec<EdgeIx>> = vec![Vec::new(); node_count];
        let mut incoming: Vec<Vec<EdgeIx>> = vec![Vec::new(); node_count];
        for edge in &edges {
            outgoing[usize::from(edge.from)].push(edge.ix);
            incoming[usize::from(edge.to)].push(edge.ix);
        }
        for list in outgoing.iter_mut() {
            list.sort_by_key(|&e| (edges[e as usize].to, e));
        }
        for list in incoming.iter_mut() {
            list.sort_by_key(|&e| (edges[e as usize].from, e));
        }

        NetworkSnapshot {
            revision: ScenarioRevision(1),
            node_project_ids: Arc::from(nodes.iter().map(|n| n.project_id).collect::<Vec<_>>()),
            nodes: Arc::from(nodes),
            edges: Arc::from(edges),
            outgoing: Arc::from(outgoing.into_iter().map(Arc::from).collect::<Vec<_>>()),
            incoming: Arc::from(incoming.into_iter().map(Arc::from).collect::<Vec<_>>()),
            edge_by_pair: Arc::from(edge_by_pair),
            latency_modeled: self.latency_modeled,
        }
    }
}

/// A policy that accepts every fixture edge.
pub fn any_link() -> LinkPolicy {
    LinkPolicy {
        minimum_margin_db_tenths: i16::MIN,
        minimum_success_ppm: 0,
        minimum_phy_rate_bps: 0,
        require_enabled_radios: false,
    }
}

/// A policy that requires `margin_db` of fade margin.
pub fn at_least(margin_db: f32) -> LinkPolicy {
    LinkPolicy {
        minimum_margin_db_tenths: (margin_db * 10.0).round() as i16,
        minimum_success_ppm: 0,
        minimum_phy_rate_bps: 0,
        require_enabled_radios: false,
    }
}

/// One node, node 0 is the backbone.
pub fn single_node() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(1).backbone(0).build()
}

/// `0 -> 1` only. Node 0 is the backbone, so node 1 is downlink-reachable but
/// cannot reach back.
pub fn two_node_one_way() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(2)
        .backbone(0)
        .directed(0, 1, DEFAULT_MARGIN_DB)
        .build()
}

/// `0 <-> 1`, node 0 is the backbone.
pub fn two_node_mutual() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(2)
        .backbone(0)
        .mutual(0, 1)
        .build()
}

/// `0 - 1 - 2 - 3 - 4`. Every interior node is an articulation point.
pub fn chain(len: usize) -> NetworkSnapshot {
    let path: Vec<NodeIx> = (0..len as NodeIx).collect();
    SnapshotBuilder::with_nodes(len)
        .backbone(0)
        .chain_through(&path)
        .build()
}

/// A cycle of `len` nodes. No articulation points.
pub fn ring(len: usize) -> NetworkSnapshot {
    let mut path: Vec<NodeIx> = (0..len as NodeIx).collect();
    path.push(0);
    SnapshotBuilder::with_nodes(len)
        .backbone(0)
        .chain_through(&path)
        .build()
}

/// Node 0 at the center with `spokes` leaves. Only the center is critical.
pub fn star(spokes: usize) -> NetworkSnapshot {
    let mut builder = SnapshotBuilder::with_nodes(spokes + 1).backbone(0);
    for leaf in 1..=spokes as NodeIx {
        builder = builder.mutual(0, leaf);
    }
    builder.build()
}

/// `0 - 1 - 3` and `0 - 2 - 3`: two edge- and node-disjoint routes from 0 to 3.
pub fn diamond() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(4)
        .backbone(0)
        .mutual(0, 1)
        .mutual(0, 2)
        .mutual(1, 3)
        .mutual(2, 3)
        .build()
}

/// A diamond whose two middle nodes sit on the same tower, so the routes are
/// graph-disjoint but not risk-disjoint.
pub fn diamond_one_shared_risk() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(4)
        .backbone(0)
        .risk(1, "tower:beacon")
        .risk(2, "tower:beacon")
        .mutual(0, 1)
        .mutual(0, 2)
        .mutual(1, 3)
        .mutual(2, 3)
        .build()
}

/// `0 <-> 1` and a separate `2 <-> 3`. Node 0 is the only backbone, so 2 and 3
/// are unreachable no matter how well connected they are to each other.
pub fn two_components() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(4)
        .backbone(0)
        .mutual(0, 1)
        .mutual(2, 3)
        .build()
}

/// A mesh where 1 -> 2 is usable but 2 -> 1 is not, so the mutual graph and the
/// directed graph disagree.
pub fn asymmetric_mesh() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(4)
        .backbone(0)
        .mutual(0, 1)
        .mutual(0, 2)
        .directed(1, 2, DEFAULT_MARGIN_DB)
        .mutual(2, 3)
        .build()
}
