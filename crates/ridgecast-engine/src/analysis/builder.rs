//! Builds an immutable [`NetworkSnapshot`] from the live [`MeshNetwork`].
//!
//! This is the only place in `analysis` that reads project state. Everything
//! downstream works on dense `NodeIx`/`EdgeIx` indices, so the invariants that
//! make that safe — adjacency lists hold *edge* indices, `edge_by_pair` is a
//! `V * V` table addressed by [`NetworkSnapshot::pair_offset`] — are
//! established here and nowhere else.

use std::collections::HashMap;
use std::sync::Arc;

use super::snapshot::{
    AnalysisEdge, AnalysisNode, EdgeIx, LinkPolicy, NetworkSnapshot, NodeIx, ScenarioRevision,
};
use super::warnings::{AnalysisWarning, push_unique};
use crate::graph::models::{NodeProfile, NodeType};
use crate::graph::routing::MeshNetwork;

/// How to turn a fade margin into a per-link probability of success.
///
/// RidgeCast predicts a received level and a margin above the receiver's
/// sensitivity; it does not predict a packet error rate. Routing objectives and
/// throughput models need a probability, so the conversion is made explicit and
/// selectable rather than hidden inside a routing cost function.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub enum SuccessProbabilityModel {
    /// Report 1.0 for every usable link and warn that reliability is unknown.
    /// Reliability-weighted routing degenerates to fewest hops under this model.
    Unmodeled,
    /// Logistic in fade margin:
    /// `p = 1 / (1 + exp(-steepness * (margin_db - midpoint_db)))`.
    ///
    /// The defaults put the half-success point a few dB above sensitivity and
    /// reach three nines by roughly 10 dB of margin, which matches the usual
    /// engineering rule of thumb without claiming to be a measured curve.
    FadeMarginLogistic { midpoint_db: f32, steepness: f32 },
    /// Fade-margin logistic with an explicit upper bound on one transmission's success.
    FadeMarginLogisticWithCeiling {
        midpoint_db: f32,
        steepness: f32,
        ceiling: f32,
    },
}

impl Default for SuccessProbabilityModel {
    fn default() -> Self {
        Self::FadeMarginLogistic {
            midpoint_db: 3.0,
            steepness: 1.0,
        }
    }
}

impl SuccessProbabilityModel {
    pub fn apply(self, margin_db: f32) -> f32 {
        match self {
            Self::Unmodeled => 1.0,
            Self::FadeMarginLogistic {
                midpoint_db,
                steepness,
            }
            | Self::FadeMarginLogisticWithCeiling {
                midpoint_db,
                steepness,
                ..
            } => {
                let x = steepness * (margin_db - midpoint_db);
                // Evaluate the logistic on whichever side avoids exp() overflow.
                let p = if x >= 0.0 {
                    1.0 / (1.0 + (-x).exp())
                } else {
                    let e = x.exp();
                    e / (1.0 + e)
                };
                let ceiling = match self {
                    Self::FadeMarginLogisticWithCeiling { ceiling, .. } => ceiling.clamp(0.0, 1.0),
                    _ => 1.0,
                };
                if p > ceiling { ceiling } else { p }
            }
        }
    }

    pub fn describe(self) -> String {
        match self {
            Self::Unmodeled => "none".to_string(),
            Self::FadeMarginLogistic {
                midpoint_db,
                steepness,
            } => format!("logistic, midpoint {midpoint_db} dB, steepness {steepness}"),
            Self::FadeMarginLogisticWithCeiling {
                midpoint_db,
                steepness,
                ceiling,
            } => format!(
                "logistic, midpoint {midpoint_db} dB, steepness {steepness}, {:.1}% hop ceiling",
                ceiling * 100.0
            ),
        }
    }
}

/// Inputs to [`build_snapshot`] that are not part of the mesh itself.
#[derive(Clone, Debug)]
pub struct SnapshotOptions {
    /// Revision of the project state this snapshot was taken from. Results are
    /// only comparable, and caches only reusable, within one revision.
    pub revision: ScenarioRevision,
    /// Include nodes the user has disabled. Off by default so `V` matches the
    /// enabled node count the plan's complexity figures assume.
    pub include_disabled: bool,
    /// Include nodes hidden on the map. Hiding is a display choice, so hidden
    /// nodes are analyzed by default.
    pub include_hidden: bool,
    /// Include [`NodeType::Marker`] nodes. Markers carry no radio, and link
    /// calculation already skips them, so they are excluded by default.
    pub include_markers: bool,
    /// How `success_probability` is derived for each edge.
    pub success_model: SuccessProbabilityModel,
    /// PHY rate to attribute to every link, in bits per second. `None` leaves
    /// the rate unavailable, which makes airtime and goodput report "not
    /// available" instead of zero.
    pub nominal_phy_rate_bps: Option<f64>,
    /// Fraction of PHY airtime that carries payload, `0.0..=1.0`.
    pub protocol_efficiency: f32,
    /// Fixed assumed per-hop delay in ms. Unknown edges retain an unavailable
    /// sentinel and cannot become zero-cost latency shortcuts.
    pub latency_ms_per_hop: Option<f32>,
    /// Fallback contention domain for networks without radio assignments.
    pub channel_id: Option<String>,
}

impl Default for SnapshotOptions {
    fn default() -> Self {
        Self {
            revision: ScenarioRevision::default(),
            include_disabled: false,
            include_hidden: true,
            include_markers: false,
            success_model: SuccessProbabilityModel::default(),
            nominal_phy_rate_bps: None,
            protocol_efficiency: 1.0,
            latency_ms_per_hop: None,
            channel_id: None,
        }
    }
}

impl SnapshotOptions {
    /// Options for a given revision, with every modeling choice left at its
    /// default.
    pub fn at_revision(revision: u64) -> Self {
        Self {
            revision: ScenarioRevision(revision),
            ..Self::default()
        }
    }
}

/// A [`LinkPolicy`] that accepts every edge the mesh produced.
///
/// `MeshNetwork` only stores links that already passed the marginal-SNR floor,
/// so this is the "whatever the map is drawing" policy. Analyses that want a
/// stricter definition of usable raise `minimum_margin_db_tenths`.
pub fn permissive_policy() -> LinkPolicy {
    LinkPolicy {
        minimum_margin_db_tenths: i16::MIN,
        minimum_success_ppm: 0,
        minimum_phy_rate_bps: 0,
        require_enabled_radios: false,
    }
}

/// A policy that requires at least `margin_db` of fade margin.
pub fn margin_policy(margin_db: f64) -> LinkPolicy {
    LinkPolicy {
        minimum_margin_db_tenths: (margin_db * 10.0).round().clamp(-32_768.0, 32_767.0) as i16,
        minimum_success_ppm: 0,
        minimum_phy_rate_bps: 0,
        require_enabled_radios: false,
    }
}

/// Largest node count for which the dense `V * V` edge table is built.
///
/// The table makes an edge probe a single index, which matters in the mutual-graph
/// and backbone passes. It also costs `V^2 * 8` bytes: 0.2 MB at the 150 nodes the
/// analysis plan targets, but 191 MB at 5,000 and 763 MB at 10,000 — and a
/// configured node source imports up to 5,000. Above this bound the table is left
/// empty and [`NetworkSnapshot::find_edge`] binary-searches the sorted adjacency
/// instead, trading one index for a `log2(degree)` probe.
const DENSE_PAIR_TABLE_MAX_NODES: usize = 1024;

/// The dense lookup table, or an empty one when the network is too large for it
/// to be worth the memory.
fn dense_pair_table(node_count: usize, edges: &[AnalysisEdge]) -> Vec<Option<EdgeIx>> {
    if node_count > DENSE_PAIR_TABLE_MAX_NODES {
        return Vec::new();
    }
    let mut table = vec![None; node_count * node_count];
    for edge in edges {
        table[usize::from(edge.from) * node_count + usize::from(edge.to)] = Some(edge.ix);
    }
    table
}

pub(super) fn site_label(site: u32) -> String {
    format!("ridgecast:site:{site}")
}

fn is_included(node: &NodeProfile, options: &SnapshotOptions) -> bool {
    if !options.include_disabled && !node.enabled {
        return false;
    }
    if !options.include_hidden && node.hidden {
        return false;
    }
    if !options.include_markers && node.node_type == NodeType::Marker {
        return false;
    }
    true
}

/// Builds the analysis snapshot and the warnings describing what had to be
/// modeled or dropped to produce it.
///
/// Nodes are ordered by project ID so that dense indices — and therefore every
/// tie-break that falls through to node order — are stable across runs and
/// independent of `MeshNetwork`'s internal storage order.
pub fn build_snapshot(
    mesh: &MeshNetwork,
    options: &SnapshotOptions,
) -> (NetworkSnapshot, Vec<AnalysisWarning>) {
    build_snapshot_cancellable(mesh, options, &super::jobs::CancellationToken::default())
        .expect("an unshared cancellation token cannot cancel a snapshot")
}

/// Builds the same snapshot on cancellable workers. Sorts and dense-table
/// allocation are bounded; cancellation is checked during the unbounded node,
/// authored-input and link passes and before/after the bounded phases.
pub fn build_snapshot_cancellable(
    mesh: &MeshNetwork,
    options: &SnapshotOptions,
    cancel: &super::jobs::CancellationToken,
) -> Result<(NetworkSnapshot, Vec<AnalysisWarning>), super::jobs::AnalysisError> {
    let check_cancel = || {
        if cancel.is_canceled() {
            Err(super::jobs::AnalysisError::Canceled)
        } else {
            Ok(())
        }
    };
    check_cancel()?;
    let mut warnings = Vec::new();

    let mut profiles = Vec::new();
    for node in mesh.nodes() {
        check_cancel()?;
        if is_included(node, options) {
            profiles.push(node);
        }
    }
    profiles.sort_by_key(|a| a.id);
    check_cancel()?;
    // `NodeIx` is u16: nodes past the cap are dropped, highest project ID first, and the
    // result says so rather than reading as an analysis of the whole network.
    let node_limit = usize::from(NodeIx::MAX);
    if profiles.len() > node_limit {
        warnings.push(AnalysisWarning::NodesTruncated {
            dropped: profiles.len() - node_limit,
            limit: node_limit,
        });
        profiles.truncate(node_limit);
    }

    let node_count = profiles.len();
    let mut index_of: HashMap<crate::graph::models::NodeId, NodeIx> =
        HashMap::with_capacity(node_count);
    let mut nodes = Vec::with_capacity(node_count);
    let mut node_project_ids = Vec::with_capacity(node_count);

    let mut tx_delay = Vec::with_capacity(node_count);
    for (ix, profile) in profiles.iter().enumerate() {
        tx_delay.push(
            profile
                .system_id
                .as_deref()
                .and_then(|id| mesh.get_system(id))
                .and_then(|system| system.lora)
                .and_then(|radio| radio.latency_ms()),
        );
        check_cancel()?;
        let ix = ix as NodeIx;
        index_of.insert(profile.id, ix);
        node_project_ids.push(profile.id);
        let mut risks = profile.shared_risk_groups.clone();
        if let Some(site) = profile.radio.site {
            risks.push(site_label(site));
        }
        let mut radio = profile.radio;
        if radio.access.is_none() {
            radio.access = profile.repeater_record(mesh).map(|r| r.access);
        }
        nodes.push(AnalysisNode {
            node_type: profile.node_type.clone(),
            radio,
            ix,
            project_id: profile.id,
            display_name: profile.active_name().to_string(),
            enabled: profile.enabled,
            is_marker: profile.node_type == NodeType::Marker,
            is_backbone: profile.is_backbone,
            shared_risk_groups: Arc::from(risks),
        });
    }

    // Deduplication is keyed by ordered pair. A map rather than the dense table
    // because the table is only affordable for small networks — see
    // `DENSE_PAIR_TABLE_MAX_NODES` above.
    let tuned = nodes
        .iter()
        .any(|n| n.radio.frequency_hz.is_some() || n.radio.follow_peer || n.radio.site.is_some());
    let mut edge_of_pair: HashMap<(NodeIx, NodeIx), EdgeIx> = HashMap::new();
    let mut edges: Vec<AnalysisEdge> = Vec::new();
    let mut dropped = 0usize;
    let mut duplicates = 0usize;
    let mut missing_rate = 0usize;
    let no_risk_groups: Arc<[String]> = Arc::from(Vec::new());
    let mut authored = HashMap::new();
    for input in mesh.config.directed_link_assumptions.iter() {
        check_cancel()?;
        authored.insert((input.source_id, input.target_id), input);
    }

    for link in mesh.links() {
        check_cancel()?;
        let (Some(&from), Some(&to)) =
            (index_of.get(&link.source_id), index_of.get(&link.target_id))
        else {
            dropped += 1;
            continue;
        };
        let src = nodes[usize::from(from)].radio;
        let dst = nodes[usize::from(to)].radio;
        let Some(mhz) = src.pair_mhz(dst, mesh.frequency_mhz) else {
            dropped += 1;
            continue;
        };
        if from == to {
            dropped += 1;
            continue;
        }

        // `DirectedLink::snr_db` is the margin above the effective noise floor.
        let margin_db = link.snr_db as f32;

        // Recalculating one node's links leaves the rest untouched, so the same
        // ordered pair can appear twice. Keep the stronger prediction and say so.
        if let Some(&existing_ix) = edge_of_pair.get(&(from, to)) {
            duplicates += 1;
            let existing = &mut edges[existing_ix as usize];
            if margin_db > existing.rx_margin_db {
                existing.rx_margin_db = margin_db;
                existing.rx_power_dbm = link.rsl_dbm as f32;
                existing.success_probability = options.success_model.apply(margin_db);
            }
            continue;
        }

        let input = authored.get(&(link.source_id, link.target_id));
        let rate = input
            .and_then(|v| v.phy_rate_bps)
            .or(options.nominal_phy_rate_bps)
            .filter(|v| v.is_finite() && *v > 0.0);
        let latency = input
            .and_then(|v| v.latency_ms)
            .or(options.latency_ms_per_hop)
            // Explicit delays, including zero, already include transmission.
            .or(tx_delay[usize::from(from)])
            .filter(|v| v.is_finite() && *v >= 0.0);
        let channel = input
            .and_then(|v| v.channel_id.clone())
            .or_else(|| tuned.then(|| format!("{:.0} Hz", mhz * 1e6)))
            .or_else(|| options.channel_id.clone());
        if rate.is_none() {
            missing_rate += 1;
        }

        let ix = edges.len() as EdgeIx;
        edge_of_pair.insert((from, to), ix);
        edges.push(AnalysisEdge {
            ix,
            from,
            to,
            rx_power_dbm: link.rsl_dbm as f32,
            rx_margin_db: margin_db,
            success_probability: options.success_model.apply(margin_db),
            // 0.0 and NaN are the "unavailable" sentinels downstream code checks for.
            phy_rate_bps: rate.unwrap_or(0.0),
            protocol_efficiency: options.protocol_efficiency,
            latency_ms: latency.unwrap_or(f32::NAN),
            channel_id: channel,
            radio_id_from: input
                .and_then(|v| v.radio_id_from.as_ref())
                .map(|label| format!("{}:{label}", link.source_id))
                .or_else(|| tuned.then(|| format!("radio:{}", link.source_id))),
            radio_id_to: input
                .and_then(|v| v.radio_id_to.as_ref())
                .map(|label| format!("{}:{label}", link.target_id))
                .or_else(|| tuned.then(|| format!("radio:{}", link.target_id))),
            shared_risk_groups: Arc::clone(&no_risk_groups),
        });
    }

    let mut outgoing: Vec<Vec<EdgeIx>> = vec![Vec::new(); node_count];
    let mut incoming: Vec<Vec<EdgeIx>> = vec![Vec::new(); node_count];
    for edge in &edges {
        check_cancel()?;
        outgoing[usize::from(edge.from)].push(edge.ix);
        incoming[usize::from(edge.to)].push(edge.ix);
    }
    // Sorting by the far endpoint makes traversal order a property of the graph
    // rather than of link insertion order, which is what keeps route tie-breaks
    // and flow decomposition reproducible.
    for (ix, list) in outgoing.iter_mut().enumerate() {
        check_cancel()?;
        list.sort_by_key(|&e| (edges[e as usize].to, e));
        debug_assert!(list.iter().all(|&e| edges[e as usize].from == ix as NodeIx));
    }
    for list in incoming.iter_mut() {
        check_cancel()?;
        list.sort_by_key(|&e| (edges[e as usize].from, e));
    }

    let asymmetric = edges
        .iter()
        .filter(|e| !edge_of_pair.contains_key(&(e.to, e.from)))
        .count();
    if asymmetric > 0 {
        warnings.push(AnalysisWarning::AsymmetricLinks { count: asymmetric });
    }
    if dropped > 0 {
        warnings.push(AnalysisWarning::DanglingLinksDropped { count: dropped });
    }
    if duplicates > 0 {
        warnings.push(AnalysisWarning::DuplicateLinksCollapsed { count: duplicates });
    }
    if missing_rate > 0 {
        warnings.push(AnalysisWarning::PhyRateMissing {
            edges: missing_rate,
        });
    }
    match options.success_model {
        SuccessProbabilityModel::Unmodeled if !edges.is_empty() => {
            warnings.push(AnalysisWarning::SuccessProbabilityMissing);
        }
        SuccessProbabilityModel::FadeMarginLogistic { .. }
        | SuccessProbabilityModel::FadeMarginLogisticWithCeiling { .. }
            if !edges.is_empty() =>
        {
            warnings.push(AnalysisWarning::SuccessProbabilityModeled {
                model: options.success_model.describe(),
            });
        }
        _ => {}
    }
    if edges.iter().any(|edge| edge.channel_id.is_none()) {
        warnings.push(AnalysisWarning::ChannelPlanMissing);
    }
    if nodes.iter().all(|n| n.shared_risk_groups.is_empty()) && node_count > 0 {
        push_unique(&mut warnings, AnalysisWarning::SharedRiskMetadataMissing);
    }

    // Built before `edges` is moved into the snapshot.
    check_cancel()?;
    let edge_by_pair = dense_pair_table(node_count, &edges);
    check_cancel()?;
    let latency_modeled = edges.iter().any(|edge| edge.latency_ms.is_finite());

    let snapshot = NetworkSnapshot {
        revision: options.revision,
        nodes: Arc::from(nodes),
        edges: Arc::from(edges),
        outgoing: Arc::from(
            outgoing
                .into_iter()
                .map(Arc::from)
                .collect::<Vec<Arc<[EdgeIx]>>>(),
        ),
        incoming: Arc::from(
            incoming
                .into_iter()
                .map(Arc::from)
                .collect::<Vec<Arc<[EdgeIx]>>>(),
        ),
        edge_by_pair: Arc::from(edge_by_pair),
        node_project_ids: Arc::from(node_project_ids),
        latency_modeled,
    };

    Ok((snapshot, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::DirectedLink;

    fn node(id: u32) -> NodeProfile {
        NodeProfile {
            id,
            ..NodeProfile::default()
        }
    }

    #[test]
    fn canceled_snapshot_preparation_does_not_publish_partial_inputs() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(7));
        let cancel = super::super::jobs::CancellationToken::default();
        cancel.cancel();
        assert!(matches!(
            build_snapshot_cancellable(&mesh, &SnapshotOptions::default(), &cancel),
            Err(super::super::jobs::AnalysisError::Canceled)
        ));
        let uncanceled = super::super::jobs::CancellationToken::default();
        let (snapshot, _) =
            build_snapshot_cancellable(&mesh, &SnapshotOptions::default(), &uncanceled).unwrap();
        assert_eq!(&*snapshot.node_project_ids, &[7]);
    }

    fn link(from: u32, to: u32, snr: f64) -> DirectedLink {
        DirectedLink {
            source_id: from,
            target_id: to,
            path_loss_db: 120.0,
            snr_db: snr,
            rsl_dbm: -90.0 + snr,
            receiver_noise: None,
            provenance: Default::default(),
        }
    }

    #[test]
    fn dense_indices_follow_project_id_order_regardless_of_insertion_order() {
        let mut mesh = MeshNetwork::new();
        for id in [3, 1, 2] {
            mesh.add_node(node(id));
        }
        let (snapshot, _) = build_snapshot(&mesh, &SnapshotOptions::default());
        assert_eq!(&*snapshot.node_project_ids, &[1, 2, 3]);
        assert_eq!(snapshot.nodes[1].ix, 1);
    }

    #[test]
    fn adjacency_holds_edge_indices_and_agrees_with_the_pair_table() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1));
        mesh.add_node(node(2));
        mesh.add_link(link(1, 2, 15.0));
        mesh.add_link(link(2, 1, 12.0));

        let (snapshot, _) = build_snapshot(&mesh, &SnapshotOptions::default());
        assert_eq!(snapshot.edges.len(), 2);
        for edge in snapshot.edges.iter() {
            assert!(snapshot.outgoing[usize::from(edge.from)].contains(&edge.ix));
            assert!(snapshot.incoming[usize::from(edge.to)].contains(&edge.ix));
            assert_eq!(
                snapshot.edge_by_pair[snapshot.pair_offset(edge.from, edge.to)],
                Some(edge.ix)
            );
        }
    }

    #[test]
    fn multi_radio_chain_has_channel_reuse_and_no_site_loopback() {
        let mut mesh = MeshNetwork::new();
        for id in 0..=8 {
            let mut n = node(id);
            n.radio.site = matches!(id, 0 | 8).then_some(12);
            n.radio.frequency_hz = Some(905_000_000 + (id as u64 / 2) * 1_000_000);
            n.radio.follow_peer = id % 2 == 1;
            n.radio.access = Some(crate::graph::repeater::Access::Ctcss(1000));
            mesh.add_node(n);
        }
        let mut sibling = mesh.get_node(8).unwrap().clone();
        sibling.radio.frequency_hz = Some(905_000_000);
        sibling.lat = 47.0;
        mesh.update_node(8, sibling);
        assert_eq!(mesh.get_node(0).unwrap().lat, 47.);
        mesh.add_link(link(0, 8, 15.));
        mesh.add_link(link(0, 2, 15.));
        assert_eq!(mesh.links().count(), 0);
        for i in 0..6 {
            mesh.add_link(link(i, i + 1, 18.));
        }
        let (snapshot, _) = build_snapshot(
            &mesh,
            &SnapshotOptions {
                nominal_phy_rate_bps: Some(10000.),
                ..Default::default()
            },
        );
        assert_eq!(
            snapshot.nodes[0].shared_risk_groups,
            snapshot.nodes[8].shared_risk_groups
        );
        assert!(snapshot.nodes[0].radio.access.is_some());
        let result = crate::analysis::throughput::estimate_route_throughput(
            &snapshot,
            &[0, 1, 2, 3, 4, 5],
            &Default::default(),
            &Default::default(),
        );
        assert!(result.interference_aware_bps.unwrap() > result.serial_bps.unwrap());
    }

    #[test]
    fn a_one_way_link_is_reported_rather_than_quietly_symmetrized() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1));
        mesh.add_node(node(2));
        mesh.add_link(link(1, 2, 15.0));

        let (snapshot, warnings) = build_snapshot(&mesh, &SnapshotOptions::default());
        assert_eq!(snapshot.edges.len(), 1);
        assert!(warnings.contains(&AnalysisWarning::AsymmetricLinks { count: 1 }));
    }

    #[test]
    fn duplicate_pairs_collapse_to_the_strongest_prediction() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1));
        mesh.add_node(node(2));
        mesh.add_link(link(1, 2, 5.0));
        mesh.add_link(link(1, 2, 21.0));

        let (snapshot, warnings) = build_snapshot(&mesh, &SnapshotOptions::default());
        assert_eq!(snapshot.edges.len(), 1);
        assert_eq!(snapshot.edges[0].rx_margin_db, 21.0);
        assert!(warnings.contains(&AnalysisWarning::DuplicateLinksCollapsed { count: 1 }));
    }

    #[test]
    fn nodes_beyond_the_index_limit_are_reported_not_dropped_silently() {
        let limit = usize::from(NodeIx::MAX);
        let mut mesh = MeshNetwork::new();
        for id in 1..=(limit as u32 + 3) {
            mesh.add_node(node(id));
        }
        let (snapshot, warnings) = build_snapshot(&mesh, &SnapshotOptions::default());
        assert_eq!(snapshot.nodes.len(), limit);
        assert!(warnings.contains(&AnalysisWarning::NodesTruncated { dropped: 3, limit }));
    }

    #[test]
    fn markers_and_disabled_nodes_stay_out_of_the_graph_by_default() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1));
        mesh.add_node(NodeProfile {
            node_type: NodeType::Marker,
            ..node(3)
        });
        mesh.add_node(NodeProfile {
            enabled: false,
            ..node(2)
        });
        // Links to excluded nodes must not survive as dangling indices.
        mesh.add_link(link(1, 3, 20.0));

        let (snapshot, warnings) = build_snapshot(&mesh, &SnapshotOptions::default());
        assert_eq!(&*snapshot.node_project_ids, &[1]);
        assert!(snapshot.edges.is_empty());
        assert!(warnings.contains(&AnalysisWarning::DanglingLinksDropped { count: 1 }));

        let all = SnapshotOptions {
            include_disabled: true,
            include_markers: true,
            ..SnapshotOptions::default()
        };
        let (snapshot, _) = build_snapshot(&mesh, &all);
        assert_eq!(snapshot.nodes.len(), 3);
        assert!(
            !snapshot
                .nodes
                .iter()
                .find(|n| n.project_id == 2)
                .unwrap()
                .enabled
        );
    }

    #[test]
    fn modeled_success_probability_rises_with_margin_and_is_declared() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1));
        mesh.add_node(node(2));
        mesh.add_node(node(3));
        mesh.add_link(link(1, 2, 0.0));
        mesh.add_link(link(2, 3, 20.0));

        let (snapshot, warnings) = build_snapshot(&mesh, &SnapshotOptions::default());
        let weak = snapshot
            .edges
            .iter()
            .find(|e| e.rx_margin_db == 0.0)
            .unwrap();
        let strong = snapshot
            .edges
            .iter()
            .find(|e| e.rx_margin_db == 20.0)
            .unwrap();
        assert!(weak.success_probability < 0.1);
        assert!(strong.success_probability > 0.99);
        assert!(
            warnings
                .iter()
                .any(|w| matches!(w, AnalysisWarning::SuccessProbabilityModeled { .. }))
        );
        // An unavailable PHY rate is reported, not replaced with a plausible number.
        assert_eq!(strong.phy_rate_bps, 0.0);
        assert!(warnings.contains(&AnalysisWarning::PhyRateMissing { edges: 2 }));
    }

    #[test]
    fn a_margin_policy_rejects_links_below_its_floor() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1));
        mesh.add_node(node(2));
        mesh.add_link(link(1, 2, 7.5));

        let (snapshot, _) = build_snapshot(&mesh, &SnapshotOptions::default());
        let edge = &snapshot.edges[0];
        assert!(permissive_policy().accepts(edge));
        assert!(margin_policy(7.0).accepts(edge));
        assert!(!margin_policy(10.0).accepts(edge));
    }

    #[test]
    fn authored_directed_inputs_survive_serialization_and_override_uniform_inputs() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1));
        mesh.add_node(node(2));
        mesh.add_link(link(1, 2, 20.0));
        mesh.add_link(link(2, 1, 20.0));
        mesh.config = serde_json::from_value(serde_json::json!({
            "directed_link_assumptions": [{"source_id": 1, "target_id": 2,
                "phy_rate_bps": 1200.0, "latency_ms": 0.0, "channel_id": "A",
                "radio_id_from": "radio0", "radio_id_to": "radio0"}]
        }))
        .unwrap();
        let serialized = serde_json::to_string(&mesh.config).unwrap();
        mesh.config = serde_json::from_str(&serialized).unwrap();
        let (snapshot, _) = build_snapshot(
            &mesh,
            &SnapshotOptions {
                nominal_phy_rate_bps: Some(9600.0),
                latency_ms_per_hop: Some(5.0),
                ..SnapshotOptions::default()
            },
        );
        let forward = &snapshot.edges[snapshot.find_edge(0, 1).unwrap() as usize];
        let reverse = &snapshot.edges[snapshot.find_edge(1, 0).unwrap() as usize];
        assert_eq!(forward.phy_rate_bps, 1200.0);
        assert_eq!(forward.latency_ms, 0.0);
        assert_eq!(reverse.phy_rate_bps, 9600.0);
        assert_eq!(reverse.latency_ms, 5.0);
        assert_eq!(forward.channel_id.as_deref(), Some("A"));
        assert_ne!(forward.radio_id_from, forward.radio_id_to);
    }

    #[test]
    fn lowest_latency_prefers_fast_relays_and_explicit_delays_take_precedence() {
        use crate::analysis::routing::{RouteObjective, RouteRequest, find_best_route};
        use crate::graph::{lora::LoRaPhy, models::SystemProfile};
        let mut mesh = MeshNetwork::new();
        for (id, phy) in [("slow", LoRaPhy::MESHTASTIC), ("fast", LoRaPhy::MESHCORE)] {
            mesh.add_system(SystemProfile {
                id: id.into(),
                lora: Some(phy),
                ..Default::default()
            });
        }
        for id in 1..=4 {
            let mut site = node(id);
            site.system_id = Some(if id == 2 { "slow" } else { "fast" }.into());
            mesh.add_node(site);
        }
        for (a, b) in [(1, 2), (2, 4), (1, 3), (3, 4)] {
            mesh.add_link(link(a, b, 20.));
        }
        let request = RouteRequest {
            source: 0,
            destination: 3,
            policy: permissive_policy(),
            objective: RouteObjective::LowestLatency,
            minimum_margin_db_tenths: None,
            avoid_nodes: vec![],
            avoid_risk_groups: vec![],
        };
        let (snapshot, _) = build_snapshot(&mesh, &SnapshotOptions::default());
        let route = find_best_route(&snapshot, &request).unwrap();
        assert_eq!(route.nodes, [0, 2, 3]);
        assert_eq!(
            route.total_latency_ms,
            Some(2. * f64::from(LoRaPhy::MESHCORE.latency_ms().unwrap()))
        );
        mesh.config.directed_link_assumptions = serde_json::from_value(serde_json::json!([
            {"source_id":2,"target_id":4,"latency_ms":0.0}
        ]))
        .unwrap();
        let (snapshot, _) = build_snapshot(
            &mesh,
            &SnapshotOptions {
                latency_ms_per_hop: Some(8.),
                ..Default::default()
            },
        );
        let route = find_best_route(&snapshot, &request).unwrap();
        assert_eq!(route.nodes, [0, 1, 3]);
        assert_eq!(route.total_latency_ms, Some(8.));
    }

    #[test]
    fn network_inputs_partial_latency_does_not_create_zero_cost_shortcuts() {
        use crate::analysis::routing::{RouteObjective, RouteRequest, find_best_route};
        let mut mesh = MeshNetwork::new();
        for id in 1..=3 {
            mesh.add_node(node(id));
        }
        for (a, b) in [(1, 2), (2, 3), (1, 3)] {
            mesh.add_link(link(a, b, 20.0));
        }
        mesh.config.directed_link_assumptions = serde_json::from_value(serde_json::json!([
            {"source_id":1,"target_id":2,"latency_ms":2.0},
            {"source_id":2,"target_id":3,"latency_ms":3.0}
        ]))
        .unwrap();
        let (snapshot, _) = build_snapshot(&mesh, &SnapshotOptions::default());
        let request = RouteRequest {
            source: 0,
            destination: 2,
            policy: permissive_policy(),
            objective: RouteObjective::LowestLatency,
            minimum_margin_db_tenths: None,
            avoid_nodes: vec![],
            avoid_risk_groups: vec![],
        };
        let route = find_best_route(&snapshot, &request).unwrap();
        assert_eq!(route.nodes, vec![0, 1, 2]);
        assert_eq!(route.total_latency_ms, Some(5.0));
        let hops = find_best_route(
            &snapshot,
            &RouteRequest {
                objective: RouteObjective::FewestHops,
                ..request.clone()
            },
        )
        .unwrap();
        assert_eq!(hops.total_latency_ms, None);
        std::sync::Arc::make_mut(&mut mesh.config.directed_link_assumptions).push(
            crate::analysis::assumptions::DirectedLinkAssumption {
                source_id: 1,
                target_id: 3,
                latency_ms: Some(0.0),
                ..Default::default()
            },
        );
        let (snapshot, _) = build_snapshot(&mesh, &SnapshotOptions::default());
        assert_eq!(
            find_best_route(&snapshot, &request)
                .unwrap()
                .total_latency_ms,
            Some(0.0)
        );
    }

    #[test]
    fn network_inputs_rate_overrides_keep_explicit_unknown_and_invalid_inputs_unavailable() {
        let mut mesh = MeshNetwork::new();
        for id in 1..=3 {
            mesh.add_node(node(id));
        }
        mesh.add_link(link(1, 2, 20.0));
        mesh.add_link(link(2, 3, 20.0));
        mesh.config.directed_link_assumptions =
            vec![crate::analysis::assumptions::DirectedLinkAssumption {
                source_id: 1,
                target_id: 2,
                phy_rate_bps: Some(0.0),
                ..Default::default()
            }]
            .into();
        let (snapshot, warnings) = build_snapshot(
            &mesh,
            &SnapshotOptions {
                nominal_phy_rate_bps: Some(9600.0),
                ..Default::default()
            },
        );
        assert_eq!(snapshot.edges[0].phy_rate_bps, 0.0);
        assert_eq!(snapshot.edges[1].phy_rate_bps, 9600.0);
        assert!(warnings.contains(&AnalysisWarning::PhyRateMissing { edges: 1 }));
        let input = &mut std::sync::Arc::make_mut(&mut mesh.config.directed_link_assumptions)[0];
        input.phy_rate_bps = Some(-1.0);
        assert!(input.validate().is_err());
        input.phy_rate_bps = Some(f64::NAN);
        assert!(input.validate().is_err());
        input.phy_rate_bps = None;
        input.latency_ms = Some(-1.0);
        assert!(input.validate().is_err());
        input.latency_ms = Some(f32::INFINITY);
        assert!(input.validate().is_err());
    }
}

/// The dense pair table is skipped above `DENSE_PAIR_TABLE_MAX_NODES`, so the
/// binary-search fallback is the path every large network takes and no other
/// test reaches. These check the two agree and that the bound actually bites.
#[cfg(test)]
mod pair_lookup_tests {
    use super::*;
    use crate::graph::models::DirectedLink;

    fn mesh_with(node_count: usize, links: &[(usize, usize)]) -> MeshNetwork {
        let mut mesh = MeshNetwork::new();
        for i in 0..node_count {
            mesh.add_node(NodeProfile {
                // Project IDs equal the loop index, so the dense indices match
                // the IDs in the assertions below.
                id: i as u32,
                ..NodeProfile::default()
            });
        }
        for &(from, to) in links {
            mesh.add_link(DirectedLink {
                source_id: from as u32,
                target_id: to as u32,
                path_loss_db: 120.0,
                snr_db: 15.0,
                rsl_dbm: -85.0,
                receiver_noise: None,
                provenance: Default::default(),
            });
        }
        mesh
    }

    #[test]
    fn a_small_network_keeps_the_dense_table() {
        let mesh = mesh_with(8, &[(0, 1), (1, 2), (2, 0)]);
        let (snapshot, _) = build_snapshot(&mesh, &SnapshotOptions::default());
        assert!(!snapshot.edge_by_pair.is_empty());
        assert_eq!(snapshot.edge_by_pair.len(), 8 * 8);
    }

    #[test]
    fn a_large_network_skips_the_dense_table_entirely() {
        let node_count = DENSE_PAIR_TABLE_MAX_NODES + 1;
        let links: Vec<(usize, usize)> = (0..node_count - 1).map(|i| (i, i + 1)).collect();
        let mesh = mesh_with(node_count, &links);
        let (snapshot, _) = build_snapshot(&mesh, &SnapshotOptions::default());

        // The table would be over eight megabytes here and is not built at all.
        assert!(snapshot.edge_by_pair.is_empty());
        assert_eq!(snapshot.nodes.len(), node_count);
        assert_eq!(snapshot.edges.len(), node_count - 1);
    }

    #[test]
    fn find_edge_agrees_whether_or_not_the_table_exists() {
        // The same topology either side of the threshold: a chain plus a few
        // chords, so both present and absent pairs are exercised.
        for node_count in [16usize, DENSE_PAIR_TABLE_MAX_NODES + 8] {
            let mut links: Vec<(usize, usize)> = (0..node_count - 1).map(|i| (i, i + 1)).collect();
            links.extend((0..node_count - 4).step_by(3).map(|i| (i, i + 4)));
            // A few reverse links, so the graph is not purely one-directional.
            links.extend((0..node_count - 1).step_by(5).map(|i| (i + 1, i)));

            let mesh = mesh_with(node_count, &links);
            let (snapshot, _) = build_snapshot(&mesh, &SnapshotOptions::default());
            let dense = !snapshot.edge_by_pair.is_empty();
            assert_eq!(dense, node_count <= DENSE_PAIR_TABLE_MAX_NODES);

            // Every edge the graph holds must be findable, in the right direction.
            for edge in snapshot.edges.iter() {
                assert_eq!(
                    snapshot.find_edge(edge.from, edge.to),
                    Some(edge.ix),
                    "{node_count} nodes: edge {} -> {} not found",
                    edge.from,
                    edge.to
                );
            }

            // And every absent pair must report absent. Checking all pairs is
            // quadratic, so sample a spread of them instead.
            let mut checked_absent = 0;
            // Roughly a dozen samples per axis whatever the size, so the small
            // case is not under-sampled and the large one stays quick.
            let stride = (node_count / 12).max(1);
            for from in (0..node_count as NodeIx).step_by(stride) {
                for to in (0..node_count as NodeIx).step_by(stride) {
                    let present = snapshot
                        .edges
                        .iter()
                        .any(|edge| edge.from == from && edge.to == to);
                    let found = snapshot.find_edge(from, to);
                    if present {
                        assert!(found.is_some(), "{node_count} nodes: {from} -> {to}");
                    } else {
                        assert!(
                            found.is_none(),
                            "{node_count} nodes: {from} -> {to} reported an edge that does not exist"
                        );
                        checked_absent += 1;
                    }
                }
            }
            assert!(checked_absent > 10, "too few absent pairs sampled");
        }
    }

    /// The mutual-graph pass runs entirely through `find_edge`, so it has to
    /// produce the same answer on both sides of the threshold.
    #[test]
    fn the_mutual_graph_is_the_same_with_and_without_the_table() {
        use crate::analysis::sweep::mutual_neighbors;

        let build = |node_count: usize| {
            let mut links: Vec<(usize, usize)> = Vec::new();
            for i in 0..8 {
                links.push((i, i + 1));
                links.push((i + 1, i)); // mutual
            }
            links.push((0, 5)); // one-way only
            let mesh = mesh_with(node_count, &links);
            let (snapshot, _) = build_snapshot(&mesh, &SnapshotOptions::default());
            mutual_neighbors(&snapshot, &permissive_policy())
                .into_iter()
                .take(10)
                .collect::<Vec<_>>()
        };

        let small = build(16);
        let large = build(DENSE_PAIR_TABLE_MAX_NODES + 8);
        assert_eq!(small, large);
        // The one-way link must not appear in either.
        assert!(!small[0].contains(&5));
    }
}
