//! End-to-end packet delivery probability estimation.
//!
//! Models packet propagation across a wireless mesh in three stages:
//!
//! 1. **Origin ingress**: Each eligible receiver hears the packet directly from
//!    the origin (either a virtual map point with configurable radio hardware or
//!    an existing network node) with probability `p_0(i)` derived from directional
//!    fade margin via [`SuccessProbabilityModel`].
//! 2. **Relay graph reachability**: Only repeaters (and an existing-node origin)
//!    forward packets over policy-accepted snapshot links. Exact edge-conditioned
//!    s-t reachability computes `P_node(i)` without double-counting shared upstream
//!    links or reinforcing directed cycles.
//! 3. **Final delivery**: A single target uses the same link-conditioned solver.
//!    Coverage hexels condition their final hops on joint relay reception across this same graph.

use super::builder::SuccessProbabilityModel;
use super::jobs::{AnalysisError, CancellationToken};
use super::snapshot::{LinkPolicy, NetworkSnapshot, NodeIx};
use crate::engine::site_finder::{
    GRID_LAT_M_PER_DEG, GRID_LON_M_PER_DEG, hex_cell_polygon, hex_to_latlon_global,
    latlon_to_hex_global,
};
use crate::engine::terrain::{GeoPoint, RasterBounds, TerrainFootprint};
use crate::graph::models::{NodeId, NodeType};
use crate::jobs::{BestUnitCoverage, CoverageNodeMargin, CoverageNodeSummary, HexCell};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

mod hex_relay;
pub use hex_relay::HexRelayMethod;
#[cfg(test)]
use hex_relay::HexRelayOutcomes;
use hex_relay::{HexRelayEvaluator, HexRelayGraph};
pub mod routes;
#[cfg(test)]
mod validation_tests;

/// Deliveries simulated when exact factoring gives up on a dense network. See
/// [`monte_carlo_reachability`].
const MONTE_CARLO_TRIALS: usize = 100_000;

/// Fixed so the same network always reports the same estimate.
const MONTE_CARLO_SEED: u64 = 0x5EED_F00D_71DE_C0DE;

/// Maximum frontier-factoring steps spent on a single `(source, target)` reachability query
/// before the node is marked approximate and estimated by simulation instead. The factoring's
/// own leftover result is a lower bound built from edge-disjoint paths, which never
/// overestimates but can sit far below the truth on a dense mesh.
const MAX_FACTORING_STEPS: usize = 25_000;

/// Maximum recursion depth of the factoring solver. Each level holds several edge vectors, so an
/// unbounded chain of pivots could overflow the worker's stack and abort the whole app (which
/// cannot be caught). Beyond this depth the solver uses the approximate fallback instead.
const MAX_FACTORING_DEPTH: usize = 2_000;

/// Stack size for threads that run the reachability solver, sized with generous headroom over
/// the maximum factoring depth, including unoptimized builds.
pub const SOLVER_THREAD_STACK_BYTES: usize = 64 * 1024 * 1024;

/// Maximum number of hexels materialized inside a Target Circle before coarsening the lattice
/// step size so memory and UI rendering stay responsive even for large circles.
pub const MAX_TARGET_CIRCLE_HEXES: usize = 40_000;

/// Describes where a packet starts.
#[derive(Clone, Debug, PartialEq)]
pub enum PacketOriginInput {
    /// Any user-chosen coordinate on the map with a synthetic radio profile.
    VirtualMapPoint {
        lat: f64,
        lon: f64,
        display_name: String,
    },
    /// An existing node in the active network project.
    ExistingNode {
        node_id: NodeId,
        display_name: String,
    },
}

impl PacketOriginInput {
    pub fn display_name(&self) -> &str {
        match self {
            Self::VirtualMapPoint { display_name, .. }
            | Self::ExistingNode { display_name, .. } => display_name,
        }
    }
}

/// First-hop observation from the origin transmitter to one candidate network node.
#[derive(Clone, Debug)]
pub struct IngressObservation {
    pub node_ix: NodeIx,
    pub node_id: NodeId,
    pub display_name: String,
    pub node_type: NodeType,
    pub can_relay: bool,
    pub is_origin_node: bool,
    pub margin_db: Option<f32>,
    pub distance_m: f64,
    pub policy_accepted: bool,
    pub rejection_reason: Option<String>,
    pub ingress_prob: f32,
}

/// Reachability summary for a single network node across stages 1 and 2.
#[derive(Clone, Debug)]
pub struct NodeDeliveryRow {
    pub node_ix: NodeIx,
    pub node_id: NodeId,
    pub display_name: String,
    pub node_type: NodeType,
    pub can_relay: bool,
    pub is_origin_node: bool,
    pub direct_ingress_prob: f32,
    pub total_rx_prob: f32,
    pub direct_margin_db: Option<f32>,
    pub direct_distance_m: f64,
    pub best_hop_count: Option<usize>,
    pub exact_reachability: bool,
}

/// Stage 2 relay-graph reachability output.
#[derive(Clone, Debug)]
pub struct RelayReachabilityResult {
    pub node_rows: Vec<NodeDeliveryRow>,
    pub repeater_probs: HashMap<NodeId, f32>,
    pub exact_graph: bool,
    pub(crate) hex_graph: HexRelayGraph,
}

#[cfg(any(test, feature = "test-support"))]
impl RelayReachabilityResult {
    /// Synthetic report rows without an evaluated relay graph for presentation tests.
    pub fn test_report(
        node_rows: Vec<NodeDeliveryRow>,
        repeater_probs: HashMap<NodeId, f32>,
    ) -> Self {
        Self {
            node_rows,
            repeater_probs,
            exact_graph: true,
            hex_graph: Default::default(),
        }
    }
}

/// Single repeater's contribution to an evaluated hexel.
#[derive(Clone, Debug)]
pub struct HexelRepeaterContribution {
    pub node_id: NodeId,
    pub display_name: String,
    pub repeater_rx_prob: f32,
    pub margin_db: f32,
    pub link_prob: f32,
    pub combined_contribution: f32,
}

/// Counts of evaluated hexels grouped by combined RX probability band.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProbabilityBandCounts {
    pub p90_plus: usize,
    pub p50_to_90: usize,
    pub p10_to_50: usize,
    pub p0_to_10: usize,
    pub zero: usize,
    pub unavailable_offline: usize,
}

impl ProbabilityBandCounts {
    fn record_prob(&mut self, prob: f64) {
        if prob <= 0.0 {
            self.zero += 1;
        } else if prob >= 0.90 {
            self.p90_plus += 1;
        } else if prob >= 0.50 {
            self.p50_to_90 += 1;
        } else if prob >= 0.10 {
            self.p10_to_50 += 1;
        } else {
            self.p0_to_10 += 1;
        }
    }
}

/// Per-repeater summary over the Target Circle (or network-wide) hexel set.
#[derive(Clone, Debug)]
pub struct CircleRepeaterSummary {
    pub node_id: NodeId,
    pub display_name: String,
    pub repeater_rx_prob: f32,
    pub hexels_covered: usize,
    pub mean_contribution: f64,
    pub max_contribution: f64,
}

/// Stage 3 evaluated hexel summary across either Network-Wide or Target Circle scope.
#[derive(Clone)]
pub struct HexelDeliverySummary {
    pub overlay_cells: Arc<Vec<HexCell>>,
    pub relay_method: HexRelayMethod,
    pub grid_resolution_m: f64,
    pub total_evaluated_hexes: usize,
    pub reached_hexes: usize,
    pub area_evaluated_km2: f64,
    pub area_reached_km2: f64,
    pub mean_prob_all: f64,
    pub mean_prob_reached: Option<f64>,
    pub median_prob_all: Option<f64>,
    pub min_prob_all: Option<f64>,
    pub max_prob_all: Option<f64>,
    pub bands: ProbabilityBandCounts,
    pub repeater_summaries: Vec<CircleRepeaterSummary>,
}

impl std::fmt::Debug for HexelDeliverySummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HexelDeliverySummary")
            .field("overlay_cells_len", &self.overlay_cells.len())
            .field("grid_resolution_m", &self.grid_resolution_m)
            .field("total_evaluated_hexes", &self.total_evaluated_hexes)
            .field("reached_hexes", &self.reached_hexes)
            .field("mean_prob_all", &self.mean_prob_all)
            .finish()
    }
}

/// Repeater contribution breakdown for a Two-Point Single Target Point query.
#[derive(Clone, Debug)]
pub struct PointRepeaterRow {
    pub node_id: NodeId,
    pub display_name: String,
    pub repeater_rx_prob: f32,
    pub tx_margin_db: Option<f32>,
    pub distance_m: f64,
    pub policy_accepted: bool,
    pub rejection_reason: Option<String>,
    pub link_prob: f32,
    pub combined_contribution: f32,
}

/// Full outcome for Two-Point Single Target Point delivery.
#[derive(Clone, Debug)]
pub struct PointDeliveryOutcome {
    pub repeater_rows: Vec<PointRepeaterRow>,
    pub prob_via_repeaters: f64,
    pub direct_margin_db: Option<f64>,
    pub direct_distance_m: f64,
    pub direct_policy_accepted: bool,
    pub direct_rejection_reason: Option<String>,
    pub direct_prob: Option<f64>,
    pub direct_deduplicated_as_origin_repeater: bool,
    pub combined_prob: f64,
    pub exact_point_reachability: bool,
}

/// Converts a directional fade margin into a single-hop packet success probability.
pub fn hop_probability(
    prob_model: SuccessProbabilityModel,
    margin_db: f32,
    minimum_margin_db: f32,
) -> f32 {
    if !margin_db.is_finite() || margin_db < minimum_margin_db {
        return 0.0;
    }
    let p = prob_model.apply(margin_db);
    if p.is_finite() {
        p.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Estimates a nominal grid radius from physical circle area. Use the
/// location-aware helper when a circle's coordinates are available.
pub fn effective_circle_hex_resolution_m(requested_res_m: f64, circle_radius_m: f64) -> f64 {
    let base = requested_res_m.max(10.0);
    if !circle_radius_m.is_finite() || circle_radius_m <= 0.0 {
        return base;
    }
    let hex_area = 1.5 * 3.0_f64.sqrt() * base * base;
    let circle_area = std::f64::consts::PI * circle_radius_m * circle_radius_m;
    let est_hexes = circle_area / hex_area.max(1.0);
    if est_hexes <= MAX_TARGET_CIRCLE_HEXES as f64 {
        base
    } else {
        let scale = (est_hexes / MAX_TARGET_CIRCLE_HEXES as f64).sqrt();
        (base * scale * 1.05).ceil()
    }
}

pub fn effective_circle_hex_resolution_at(requested_res_m: f64, circle: (f64, f64, f64)) -> f64 {
    let mut resolution = effective_circle_hex_resolution_m(requested_res_m, circle.2);
    let bounds = circle_footprint(circle).bounds();
    loop {
        let candidates = circle_candidate_count(&bounds, resolution);
        if candidates <= MAX_TARGET_CIRCLE_HEXES as f64 {
            return resolution;
        }
        let scale = (candidates / MAX_TARGET_CIRCLE_HEXES as f64).sqrt();
        resolution = (resolution * scale.max(1.05)).ceil();
    }
}

fn circle_footprint((lat, lon, radius_m): (f64, f64, f64)) -> TerrainFootprint {
    TerrainFootprint::Circle {
        center: GeoPoint { lat, lon },
        radius_m,
    }
}

/// An upper bound on the axial grid rectangle examined for each geographic box.
/// It is independent of grid alignment, so it also holds if Coverage coarsens the grid.
fn circle_candidate_count(bounds: &[RasterBounds], resolution: f64) -> f64 {
    bounds
        .iter()
        .map(|bounds| {
            let width = (bounds.east - bounds.west) * GRID_LON_M_PER_DEG;
            let height = (bounds.north - bounds.south) * GRID_LAT_M_PER_DEG;
            let q_span = (width / 3.0_f64.sqrt() + height / 3.0) / resolution;
            let r_span = (height * 2.0 / 3.0) / resolution;
            (q_span.ceil() + 5.0) * (r_span.ceil() + 5.0)
        })
        .sum()
}

/// Color ramp for packet delivery probability `[0.0, 1.0]`.
pub fn probability_color_rgba(prob: f64, reached: bool) -> (u8, u8, u8, u8) {
    if !reached || !prob.is_finite() || prob <= 0.0 {
        return (70, 82, 98, 89);
    }
    let p = prob.clamp(0.0, 1.0);
    let lerp = |a: f64, b: f64, t: f64| -> u8 { (a + (b - a) * t).round().clamp(0.0, 255.0) as u8 };
    let lerp_rgba =
        |c0: (f64, f64, f64, f64), c1: (f64, f64, f64, f64), t: f64| -> (u8, u8, u8, u8) {
            (
                lerp(c0.0, c1.0, t),
                lerp(c0.1, c1.1, t),
                lerp(c0.2, c1.2, t),
                lerp(c0.3, c1.3, t),
            )
        };

    if p >= 0.90 {
        let t = (p - 0.90) / 0.10;
        lerp_rgba((34.0, 197.0, 94.0, 231.0), (16.0, 224.0, 128.0, 255.0), t)
    } else if p >= 0.50 {
        let t = (p - 0.50) / 0.40;
        lerp_rgba((234.0, 179.0, 8.0, 219.0), (34.0, 197.0, 94.0, 231.0), t)
    } else if p >= 0.10 {
        let t = (p - 0.10) / 0.40;
        lerp_rgba((249.0, 115.0, 22.0, 208.0), (234.0, 179.0, 8.0, 219.0), t)
    } else {
        let t = (p / 0.10).clamp(0.0, 1.0);
        lerp_rgba((220.0, 53.0, 53.0, 184.0), (249.0, 115.0, 22.0, 208.0), t)
    }
}

/// Computes stage-2 node reachability probabilities over the relay graph.
///
/// Only nodes with `can_relay == true` (enabled repeaters, plus the origin node itself if
/// `origin_node_id` is `Some`) forward packets along policy-accepted snapshot edges. Non-relay
/// receiver nodes still receive `total_rx_prob` from incoming edges, without forwarding further.
///
/// When `origin_node_id` is `Some(origin_id)`:
/// - Virtual source connects solely to `origin_ix` with probability `1.0`.
/// - Origin's direct outgoing edges `(origin_ix -> j)` already live inside `snapshot` and supply
///   first-hop probabilities cleanly without double-counting `(s, j)` beside `(origin_ix, j)`.
/// - `ingress_observations` should still include `origin_ix`'s direct links for display in the
///   ingress breakdown table; this routine automatically deduplicates them against `snapshot`.
pub fn compute_node_reachability(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    node_types: &HashMap<NodeId, NodeType>,
    origin_node_id: Option<NodeId>,
    ingress_observations: &[IngressObservation],
    cancel: &CancellationToken,
) -> Result<RelayReachabilityResult, AnalysisError> {
    compute_node_reachability_with_terminal(
        snapshot,
        policy,
        node_types,
        origin_node_id,
        None,
        ingress_observations,
        cancel,
    )
}

pub fn compute_node_reachability_with_terminal(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    node_types: &HashMap<NodeId, NodeType>,
    origin_node_id: Option<NodeId>,
    terminal_node_id: Option<NodeId>,
    ingress_observations: &[IngressObservation],
    cancel: &CancellationToken,
) -> Result<RelayReachabilityResult, AnalysisError> {
    let n = snapshot.nodes.len();
    let virtual_source = n;

    let origin_ix = origin_node_id.and_then(|id| {
        snapshot
            .nodes
            .iter()
            .position(|node| node.project_id == id)
            .map(|idx| idx as NodeIx)
    });

    let mut obs_by_ix: Vec<Option<&IngressObservation>> = vec![None; n];
    for obs in ingress_observations {
        if let Some(slot) = obs_by_ix.get_mut(usize::from(obs.node_ix)) {
            *slot = Some(obs);
        }
    }

    let mut can_relay = vec![false; n];
    for (idx, node) in snapshot.nodes.iter().enumerate() {
        let node_type = node_types
            .get(&node.project_id)
            .cloned()
            .unwrap_or(if node.is_backbone {
                NodeType::Repeater
            } else {
                NodeType::User
            });
        let is_origin = origin_ix == Some(node.ix);
        can_relay[idx] = node.enabled
            && (is_origin
                || (node_type == NodeType::Repeater && Some(node.project_id) != terminal_node_id));
    }

    // Build master directed graph over vertices 0..=n (virtual_source = n).
    let mut all_edges: Vec<DirEdge> = Vec::new();
    if let Some(o_ix) = origin_ix {
        let o_idx = usize::from(o_ix);
        if snapshot.nodes.get(o_idx).is_some_and(|node| node.enabled) {
            all_edges.push(DirEdge {
                from: virtual_source,
                to: o_idx,
                prob: 1.0,
            });
        }
    } else {
        for (idx, obs_opt) in obs_by_ix.iter().enumerate() {
            if let Some(obs) = obs_opt
                && obs.policy_accepted
                && obs.ingress_prob > 0.0
                && snapshot.nodes[idx].enabled
            {
                all_edges.push(DirEdge {
                    from: virtual_source,
                    to: idx,
                    prob: f64::from(obs.ingress_prob).clamp(0.0, 1.0),
                });
            }
        }
    }

    for edge in snapshot.edges.iter() {
        if cancel.is_canceled() {
            return Err(AnalysisError::Canceled);
        }
        let from_idx = usize::from(edge.from);
        let to_idx = usize::from(edge.to);
        if edge.from == edge.to || !can_relay[from_idx] || !snapshot.nodes[to_idx].enabled {
            continue;
        }
        if !policy.accepts(edge) {
            continue;
        }
        let prob = f64::from(edge.success_probability).clamp(0.0, 1.0);
        if prob > 0.0 {
            all_edges.push(DirEdge {
                from: from_idx,
                to: to_idx,
                prob,
            });
        }
    }

    // Hop distance (BFS over positive-probability edges from virtual_source).
    let mut out_adj: Vec<Vec<usize>> = vec![Vec::new(); n + 1];
    for edge in &all_edges {
        out_adj[edge.from].push(edge.to);
    }
    let mut dist_from_s: Vec<Option<usize>> = vec![None; n + 1];
    let mut queue = VecDeque::new();
    dist_from_s[virtual_source] = Some(0);
    queue.push_back(virtual_source);
    while let Some(u) = queue.pop_front() {
        let d = dist_from_s[u].unwrap_or(0);
        for &v in &out_adj[u] {
            if dist_from_s[v].is_none() {
                dist_from_s[v] = Some(d + 1);
                queue.push_back(v);
            }
        }
    }

    let mut node_rows = Vec::with_capacity(n);
    let mut repeater_probs = HashMap::new();
    let mut exact_graph = true;
    // Monte Carlo reachability of every vertex, computed the first time a node needs it.
    let mut sampled: Option<Vec<f64>> = None;

    for (idx, node) in snapshot.nodes.iter().enumerate() {
        if cancel.is_canceled() {
            return Err(AnalysisError::Canceled);
        }
        let node_type = node_types
            .get(&node.project_id)
            .cloned()
            .unwrap_or(if node.is_backbone {
                NodeType::Repeater
            } else {
                NodeType::User
            });
        let is_origin = origin_ix == Some(node.ix);
        let obs = obs_by_ix[idx];
        let direct_ingress_prob = if is_origin {
            1.0
        } else {
            obs.map_or(0.0, |row| row.ingress_prob)
        };
        let direct_margin_db = obs.and_then(|row| row.margin_db);
        let direct_distance_m = obs.map_or(0.0, |row| row.distance_m);

        // Edge count from virtual_source counts virtual->first_receiver as 1 hop; for ExistingNode
        // we inserted virtual_source -> origin_ix (prob 1.0), so true hop count is BFS_depth - 1.
        let best_hop_count = dist_from_s[idx].map(|d| {
            if origin_ix.is_some() {
                d.saturating_sub(1)
            } else {
                d
            }
        });

        let (total_rx_prob_f64, exact_node) = if !node.enabled || dist_from_s[idx].is_none() {
            (0.0, true)
        } else if is_origin {
            (1.0, true)
        } else {
            let (solved, exact) =
                exact_s_t_reachability(n + 1, virtual_source, idx, &all_edges, cancel)?;
            if exact {
                (solved, true)
            } else {
                // Exact factoring ran out of budget, so `solved` is only a lower bound and can
                // sit far below the truth on a dense mesh. Estimate instead; one simulation
                // serves every such node, so it runs once. The bound still wins when the
                // estimate is noisier than it is (very unlikely deliveries).
                if sampled.is_none() {
                    sampled = Some(monte_carlo_reachability(
                        n + 1,
                        virtual_source,
                        &all_edges,
                        cancel,
                    )?);
                }
                let estimate = sampled.as_ref().map_or(0.0, |all| all[idx]);
                (estimate.max(solved), false)
            }
        };
        if !exact_node {
            exact_graph = false;
        }
        let total_rx_prob = (total_rx_prob_f64 as f32).clamp(0.0, 1.0);

        if can_relay[idx] && total_rx_prob > 0.0 {
            repeater_probs.insert(node.project_id, total_rx_prob);
        }

        node_rows.push(NodeDeliveryRow {
            node_ix: node.ix,
            node_id: node.project_id,
            display_name: node.display_name.clone(),
            node_type,
            can_relay: can_relay[idx],
            is_origin_node: is_origin,
            direct_ingress_prob,
            total_rx_prob,
            direct_margin_db,
            direct_distance_m,
            best_hop_count,
            exact_reachability: exact_node,
        });
    }

    node_rows.sort_by(|a, b| {
        b.total_rx_prob
            .total_cmp(&a.total_rx_prob)
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    // Non-forwarding receivers cannot lead to a final transmission in an area run.
    all_edges.retain(|edge| can_relay[edge.to] && dist_from_s[edge.from].is_some());
    Ok(RelayReachabilityResult {
        hex_graph: HexRelayGraph {
            source: virtual_source,
            edges: all_edges,
        },
        node_rows,
        repeater_probs,
        exact_graph,
    })
}

/// Candidate repeater link inputs for Single Target Point delivery evaluation.
#[derive(Clone, Debug)]
pub struct PointRepeaterCandidate {
    pub node_id: NodeId,
    pub display_name: String,
    pub repeater_rx_prob: f32,
    pub tx_margin_db: Option<f32>,
    pub distance_m: f64,
    pub accepted: bool,
    pub rejection_reason: Option<String>,
}

/// Optional direct origin-to-target path evaluation for Single Target Point mode.
#[derive(Clone, Debug)]
pub struct DirectLinkObservation {
    pub margin_db: Option<f64>,
    pub distance_m: f64,
    pub accepted: bool,
    pub rejection_reason: Option<String>,
}

/// Evaluates covering repeaters at a single target point `(tx = repeater, rx = target)`
/// and optionally combines the direct origin-to-target path.
pub fn evaluate_point_repeaters(
    repeater_links: &[PointRepeaterCandidate],
    prob_model: SuccessProbabilityModel,
    minimum_margin_db: f32,
    minimum_success_prob: f32,
    origin_node_id: Option<NodeId>,
    direct_link: Option<DirectLinkObservation>,
) -> PointDeliveryOutcome {
    let mut repeater_rows = Vec::with_capacity(repeater_links.len());
    let mut prob_via_repeaters = 0.0;
    let mut origin_is_evaluated_repeater = false;

    for candidate in repeater_links {
        if origin_node_id == Some(candidate.node_id) {
            origin_is_evaluated_repeater = true;
        }
        let link_prob = if candidate.accepted {
            candidate
                .tx_margin_db
                .map(|m| {
                    let p = hop_probability(prob_model, m, minimum_margin_db);
                    if p >= minimum_success_prob { p } else { 0.0 }
                })
                .unwrap_or(0.0)
        } else {
            0.0
        };
        let combined_contribution =
            (f64::from(candidate.repeater_rx_prob) * f64::from(link_prob)).clamp(0.0, 1.0) as f32;
        prob_via_repeaters =
            independent_union(prob_via_repeaters, f64::from(combined_contribution));
        repeater_rows.push(PointRepeaterRow {
            node_id: candidate.node_id,
            display_name: candidate.display_name.clone(),
            repeater_rx_prob: candidate.repeater_rx_prob,
            tx_margin_db: candidate.tx_margin_db,
            distance_m: candidate.distance_m,
            policy_accepted: candidate.accepted,
            rejection_reason: candidate.rejection_reason.clone(),
            link_prob,
            combined_contribution,
        });
    }

    repeater_rows.sort_by(|a, b| {
        b.combined_contribution
            .total_cmp(&a.combined_contribution)
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    let (
        direct_margin_db,
        direct_distance_m,
        direct_policy_accepted,
        direct_rejection_reason,
        direct_prob,
    ) = match direct_link {
        Some(obs) => {
            let p = if obs.accepted {
                obs.margin_db.map(|m| {
                    let p_hop = f64::from(hop_probability(prob_model, m as f32, minimum_margin_db));
                    if p_hop >= f64::from(minimum_success_prob) {
                        p_hop
                    } else {
                        0.0
                    }
                })
            } else {
                Some(0.0)
            };
            (
                obs.margin_db,
                obs.distance_m,
                obs.accepted,
                obs.rejection_reason,
                p,
            )
        }
        None => (None, 0.0, false, None, None),
    };

    // If origin is itself a repeater evaluated inside `repeater_rows` with `repeater_rx_prob == 1.0`,
    // its direct transmission is already present in `prob_via_repeaters` and must not be added twice.
    let direct_deduplicated = origin_is_evaluated_repeater && direct_prob.is_some();
    let combined_prob = if direct_deduplicated {
        prob_via_repeaters
    } else {
        combine_point_direct(prob_via_repeaters, direct_prob)
    };

    PointDeliveryOutcome {
        repeater_rows,
        prob_via_repeaters,
        direct_margin_db,
        direct_distance_m,
        direct_policy_accepted,
        direct_rejection_reason,
        direct_prob,
        direct_deduplicated_as_origin_repeater: direct_deduplicated,
        combined_prob,
        exact_point_reachability: false,
    }
}

/// Combines independent repeater path probability with an optional direct path probability.
pub fn combine_point_direct(prob_via_repeaters: f64, direct_prob: Option<f64>) -> f64 {
    independent_union(
        prob_via_repeaters.clamp(0.0, 1.0),
        direct_prob.unwrap_or(0.0).clamp(0.0, 1.0),
    )
}

/// Probability that at least one of two independent events occurs.
fn independent_union(a: f64, b: f64) -> f64 {
    a + (1.0 - a) * b
}

/// Evaluates individual repeater contributions for one covered `HexCell`.
pub fn hexel_repeater_contributions(
    best_unit: &BestUnitCoverage,
    repeater_probs: &HashMap<NodeId, f32>,
    prob_model: SuccessProbabilityModel,
    minimum_margin_db: f32,
    minimum_success_prob: f32,
) -> Vec<HexelRepeaterContribution> {
    let mut contributors = Vec::with_capacity(best_unit.margins.len());

    for margin in &best_unit.margins {
        let Some(node_summary) = best_unit.nodes.get(margin.node_index as usize) else {
            continue;
        };
        let repeater_rx_prob = repeater_probs.get(&node_summary.id).copied().unwrap_or(0.0);
        if repeater_rx_prob <= 0.0 {
            continue;
        }
        let raw_link_prob = hop_probability(prob_model, margin.fade_margin_db, minimum_margin_db);
        let link_prob = if raw_link_prob >= minimum_success_prob {
            raw_link_prob
        } else {
            0.0
        };
        let contribution =
            (f64::from(repeater_rx_prob) * f64::from(link_prob)).clamp(0.0, 1.0) as f32;
        contributors.push(HexelRepeaterContribution {
            node_id: node_summary.id,
            display_name: node_summary.name.clone(),
            repeater_rx_prob,
            margin_db: margin.fade_margin_db,
            link_prob,
            combined_contribution: contribution,
        });
    }

    contributors.sort_by(|a, b| {
        b.combined_contribution
            .total_cmp(&a.combined_contribution)
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    contributors
}

/// Policy and optional target-circle scope passed to [`evaluate_hexel_delivery`].
#[derive(Clone, Copy, Debug)]
pub struct HexelDeliveryOptions {
    pub prob_model: SuccessProbabilityModel,
    pub minimum_margin_db: f32,
    pub minimum_success_prob: f32,
    pub circle: Option<(f64, f64, f64)>,
}

struct HexelEvalAccum {
    overlay_cells: Vec<HexCell>,
    bands: ProbabilityBandCounts,
    all_probs: Vec<f64>,
    reached_probs: Vec<f64>,
    area_evaluated_km2: f64,
    area_reached_km2: f64,
    rep_accum: HashMap<NodeId, (String, usize, f64, f64)>,
}

impl HexelEvalAccum {
    fn new(capacity: usize) -> Self {
        Self {
            overlay_cells: Vec::with_capacity(capacity),
            bands: ProbabilityBandCounts::default(),
            all_probs: Vec::with_capacity(capacity),
            reached_probs: Vec::new(),
            area_evaluated_km2: 0.0,
            area_reached_km2: 0.0,
            rep_accum: HashMap::new(),
        }
    }

    fn push_cell(
        &mut self,
        cell: &HexCell,
        polygon: Vec<(f64, f64)>,
        options: &HexelDeliveryOptions,
        repeater_probs: &HashMap<NodeId, f32>,
        outcomes: &mut HexRelayEvaluator<'_>,
        cancel: &CancellationToken,
    ) -> Result<(), AnalysisError> {
        if cell.unavailable_offline {
            self.bands.unavailable_offline += 1;
            self.overlay_cells.push(HexCell {
                polygon,
                ..cell.clone()
            });
            return Ok(());
        }
        let area = polygon_area_km2(&polygon);
        let contributors = if let Some(best_unit) = &cell.best_unit {
            hexel_repeater_contributions(
                best_unit,
                repeater_probs,
                options.prob_model,
                options.minimum_margin_db,
                options.minimum_success_prob,
            )
        } else {
            Vec::new()
        };
        let p_hex = outcomes.delivery(&contributors, cancel)?;
        let reached = p_hex > 0.0;
        self.bands.record_prob(p_hex);
        self.all_probs.push(p_hex);
        self.area_evaluated_km2 += area;
        if reached {
            self.reached_probs.push(p_hex);
            self.area_reached_km2 += area;
            for c in &contributors {
                let p = f64::from(c.combined_contribution);
                if p <= 0.0 {
                    continue;
                }
                let entry = self
                    .rep_accum
                    .entry(c.node_id)
                    .or_insert_with(|| (c.display_name.clone(), 0, 0.0, 0.0));
                entry.1 += 1;
                entry.2 += p;
                entry.3 = entry.3.max(p);
            }
        }
        self.overlay_cells.push(HexCell {
            polygon,
            color_rgba: probability_color_rgba(p_hex, reached),
            snr_db: p_hex * 100.0,
            unavailable_offline: false,
            best_unit: cell.best_unit.clone(),
        });
        Ok(())
    }

    fn push_unreached_circle_cell(&mut self, poly: Vec<(f64, f64)>) {
        let area = polygon_area_km2(&poly);
        self.bands.record_prob(0.0);
        self.all_probs.push(0.0);
        self.area_evaluated_km2 += area;
        self.overlay_cells.push(HexCell {
            polygon: poly,
            color_rgba: probability_color_rgba(0.0, false),
            snr_db: 0.0,
            unavailable_offline: false,
            best_unit: None,
        });
    }
}

/// East and west copies of the global lattice may overlap after wrapping a
/// circle across the date line. Keep one margin per transmitter in that cell.
fn merge_circle_cell(cell: &mut Cow<'_, HexCell>, incoming: &HexCell) {
    if incoming.unavailable_offline {
        return;
    }
    if cell.unavailable_offline || cell.best_unit.is_none() {
        *cell.to_mut() = incoming.clone();
        return;
    }
    let (Some(current), Some(incoming)) = (&cell.best_unit, &incoming.best_unit) else {
        return;
    };
    let mut by_node = BTreeMap::<NodeId, (&CoverageNodeSummary, f32)>::new();
    for coverage in [current, incoming] {
        for margin in &coverage.margins {
            if let Some(node) = coverage.nodes.get(margin.node_index as usize) {
                by_node
                    .entry(node.id)
                    .and_modify(|(_, current)| *current = current.max(margin.fade_margin_db))
                    .or_insert((node, margin.fade_margin_db));
            }
        }
    }
    let mut nodes = Vec::with_capacity(by_node.len());
    let mut margins = Vec::with_capacity(by_node.len());
    for (node, fade_margin_db) in by_node.into_values() {
        margins.push(CoverageNodeMargin {
            node_index: nodes.len() as u32,
            fade_margin_db,
        });
        nodes.push(node.clone());
    }
    if let Some(winner) = margins
        .iter()
        .max_by(|a, b| a.fade_margin_db.total_cmp(&b.fade_margin_db))
    {
        cell.to_mut().best_unit = Some(BestUnitCoverage {
            winner_index: winner.node_index,
            nodes: nodes.into(),
            margins,
            directional_margins: Vec::new(),
        });
    }
}

/// Combines repeater coverage cells with stage-2 repeater reachability probabilities across
/// either the whole network (`options.circle == None`) or all global-lattice hexels inside a
/// drawn target circle (`options.circle == Some((lat, lon, radius_m))`).
pub fn evaluate_hexel_delivery(
    raw_cells: &[HexCell],
    actual_grid_resolution_m: f64,
    reachability: &RelayReachabilityResult,
    repeater_names: &HashMap<NodeId, String>,
    options: &HexelDeliveryOptions,
    cancel: &CancellationToken,
) -> Result<HexelDeliverySummary, AnalysisError> {
    let repeater_probs = &reachability.repeater_probs;
    let mut outcomes = HexRelayEvaluator {
        reachability,
        outcomes: None,
    };
    let grid_res_m = actual_grid_resolution_m.max(10.0);
    let mut accum = HexelEvalAccum::new(if options.circle.is_some() {
        raw_cells.len().min(MAX_TARGET_CIRCLE_HEXES)
    } else {
        raw_cells.len()
    });

    if let Some((circle_lat, circle_lon, circle_radius_m)) = options.circle {
        let footprint = circle_footprint((circle_lat, circle_lon, circle_radius_m));
        let bounds = footprint.bounds();
        if circle_candidate_count(&bounds, grid_res_m) > MAX_TARGET_CIRCLE_HEXES as f64 {
            return Err(AnalysisError::InvalidInput(
                "The target circle needs a coarser hex grid.".into(),
            ));
        }
        let mut cell_by_qr: HashMap<(i32, i32), Cow<'_, HexCell>> = HashMap::new();
        for cell in raw_cells {
            if cancel.is_canceled() {
                return Err(AnalysisError::Canceled);
            }
            let (clat, clon) = cell.center();
            let canonical_lon = (clon + 180.0).rem_euclid(360.0) - 180.0;
            let (mut q, r) = latlon_to_hex_global(clat, canonical_lon, grid_res_m);
            let (_, grid_lon) = hex_to_latlon_global(q, r, grid_res_m);
            // Rounding near the seam can cross it again. Move to the adjacent
            // center inside the same canonical world.
            if grid_lon >= 180.0 {
                q -= 1;
            } else if grid_lon < -180.0 {
                q += 1;
            }
            let qr = (q, r);
            let (lat, lon) = hex_to_latlon_global(qr.0, qr.1, grid_res_m);
            if (-180.0..180.0).contains(&lon) && footprint.contains_point(GeoPoint { lat, lon }) {
                cell_by_qr
                    .entry(qr)
                    .and_modify(|stored| merge_circle_cell(stored, cell))
                    .or_insert(Cow::Borrowed(cell));
            }
        }

        for (q, r) in enumerate_circle_hexes(circle_lat, circle_lon, circle_radius_m, grid_res_m) {
            if cancel.is_canceled() {
                return Err(AnalysisError::Canceled);
            }
            let polygon = hex_cell_polygon(q, r, grid_res_m).to_vec();
            if let Some(cell) = cell_by_qr.get(&(q, r)) {
                accum.push_cell(
                    cell,
                    polygon,
                    options,
                    repeater_probs,
                    &mut outcomes,
                    cancel,
                )?;
            } else {
                accum.push_unreached_circle_cell(polygon);
            }
        }
    } else {
        for cell in raw_cells {
            if cancel.is_canceled() {
                return Err(AnalysisError::Canceled);
            }
            accum.push_cell(
                cell,
                cell.polygon.clone(),
                options,
                repeater_probs,
                &mut outcomes,
                cancel,
            )?;
        }
    }

    let HexelEvalAccum {
        overlay_cells,
        bands,
        mut all_probs,
        reached_probs,
        area_evaluated_km2,
        area_reached_km2,
        rep_accum,
    } = accum;

    let total_evaluated_hexes = all_probs.len();
    let reached_hexes = reached_probs.len();
    let mean_prob_all = if all_probs.is_empty() {
        0.0
    } else {
        all_probs.iter().sum::<f64>() / all_probs.len() as f64
    };
    let mean_prob_reached = if reached_probs.is_empty() {
        None
    } else {
        Some(reached_probs.iter().sum::<f64>() / reached_probs.len() as f64)
    };

    all_probs.sort_by(f64::total_cmp);
    let min_prob_all = all_probs.first().copied();
    let max_prob_all = all_probs.last().copied();
    let median_prob_all = if all_probs.is_empty() {
        None
    } else {
        let mid = all_probs.len() / 2;
        if all_probs.len() % 2 == 1 {
            Some(all_probs[mid])
        } else {
            Some((all_probs[mid - 1] + all_probs[mid]) * 0.5)
        }
    };

    let mut repeater_summaries = Vec::new();
    for (node_id, &p_node) in repeater_probs {
        if let Some((name, hexels_covered, sum_contrib, max_contrib)) = rep_accum.get(node_id) {
            let denom = total_evaluated_hexes.max(1) as f64;
            repeater_summaries.push(CircleRepeaterSummary {
                node_id: *node_id,
                display_name: name.clone(),
                repeater_rx_prob: p_node,
                hexels_covered: *hexels_covered,
                mean_contribution: *sum_contrib / denom,
                max_contribution: *max_contrib,
            });
        } else if let Some(name) = repeater_names.get(node_id) {
            repeater_summaries.push(CircleRepeaterSummary {
                node_id: *node_id,
                display_name: name.clone(),
                repeater_rx_prob: p_node,
                hexels_covered: 0,
                mean_contribution: 0.0,
                max_contribution: 0.0,
            });
        }
    }

    repeater_summaries.sort_by(|a, b| {
        b.mean_contribution
            .total_cmp(&a.mean_contribution)
            .then_with(|| b.hexels_covered.cmp(&a.hexels_covered))
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    Ok(HexelDeliverySummary {
        relay_method: outcomes.method(),
        overlay_cells: Arc::new(overlay_cells),
        grid_resolution_m: grid_res_m,
        total_evaluated_hexes,
        reached_hexes,
        area_evaluated_km2,
        area_reached_km2,
        mean_prob_all,
        mean_prob_reached,
        median_prob_all,
        min_prob_all,
        max_prob_all,
        bands,
        repeater_summaries,
    })
}

/// Enumerates all global-grid hex indices `(q, r)` whose centers lie within `radius_m`
/// of `(center_lat, center_lon)`.
pub fn enumerate_circle_hexes(
    center_lat: f64,
    center_lon: f64,
    radius_m: f64,
    res_m: f64,
) -> Vec<(i32, i32)> {
    if !center_lat.is_finite()
        || !center_lon.is_finite()
        || !radius_m.is_finite()
        || radius_m < 0.0
        || !res_m.is_finite()
        || res_m <= 0.0
    {
        return Vec::new();
    }
    let mut result = Vec::new();
    let footprint = circle_footprint((center_lat, center_lon, radius_m));
    for bounds in footprint.bounds() {
        // q increases eastward and decreases northward, while r increases northward.
        let (q_min, r_max) = latlon_to_hex_global(bounds.north, bounds.west, res_m);
        let (q_max, r_min) = latlon_to_hex_global(bounds.south, bounds.east, res_m);
        for r in r_min.saturating_sub(1)..=r_max.saturating_add(1) {
            for q in q_min.saturating_sub(1)..=q_max.saturating_add(1) {
                let (lat, lon) = hex_to_latlon_global(q, r, res_m);
                if (bounds.west..=bounds.east).contains(&lon)
                    && lon < 180.0
                    && (bounds.south..=bounds.north).contains(&lat)
                    && footprint.contains_point(GeoPoint { lat, lon })
                {
                    result.push((q, r));
                }
            }
        }
    }
    result
}

/// Equirectangular shoelace area of a polygon in square kilometers.
pub fn polygon_area_km2(polygon: &[(f64, f64)]) -> f64 {
    if polygon.len() < 3 {
        return 0.0;
    }
    let mean_lat = polygon.iter().map(|point| point.0).sum::<f64>() / polygon.len() as f64;
    let lon_scale = 111_320.0 * mean_lat.to_radians().cos();
    let lat_scale = 111_320.0;
    let origin = polygon[0];
    let mut twice_area = 0.0;
    for index in 0..polygon.len() {
        let a = polygon[index];
        let b = polygon[(index + 1) % polygon.len()];
        twice_area += (a.1 - origin.1) * lon_scale * (b.0 - origin.0) * lat_scale
            - (b.1 - origin.1) * lon_scale * (a.0 - origin.0) * lat_scale;
    }
    twice_area.abs() / 2.0 / 1_000_000.0
}

#[derive(Clone, Copy, Debug)]
struct DirEdge {
    from: usize,
    to: usize,
    prob: f64,
}

/// Max-heap entry for the best-path search (largest success probability first).
#[derive(Clone, Copy, PartialEq)]
struct BestFirst {
    prob: f64,
    vertex: usize,
}

impl Eq for BestFirst {}

impl Ord for BestFirst {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.prob
            .total_cmp(&other.prob)
            .then_with(|| other.vertex.cmp(&self.vertex))
    }
}

impl PartialOrd for BestFirst {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Small deterministic generator for the Monte Carlo estimate (SplitMix64). A fixed seed makes
/// the same network give the same answer on every run.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)`.
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Probability that every vertex hears a packet that starts at `source`, estimated by simulating
/// [`MONTE_CARLO_TRIALS`] deliveries. Each link succeeds or fails independently once per
/// trial; packets flood outward over the links that succeeded. Standard error is at most
/// `0.5 / sqrt(trials)`, about 0.16 percentage points, and unlike a bound it is not biased.
///
/// A link is only drawn when its sender was reached and its receiver was not yet, so a trial
/// costs far less than drawing every link. Polls `cancel` every 1,024 trials.
fn monte_carlo_reachability(
    num_vertices: usize,
    source: usize,
    edges: &[DirEdge],
    cancel: &CancellationToken,
) -> Result<Vec<f64>, AnalysisError> {
    let mut out_links: Vec<Vec<(usize, f64)>> = vec![Vec::new(); num_vertices];
    for edge in edges {
        if edge.from != edge.to && edge.to != source {
            out_links[edge.from].push((edge.to, edge.prob));
        }
    }
    let mut rng = SplitMix64(MONTE_CARLO_SEED);
    let mut hits = vec![0u32; num_vertices];
    let mut heard = vec![false; num_vertices];
    let mut frontier = Vec::with_capacity(num_vertices);
    for trial in 0..MONTE_CARLO_TRIALS {
        if trial % 1_024 == 0 && cancel.is_canceled() {
            return Err(AnalysisError::Canceled);
        }
        heard.fill(false);
        heard[source] = true;
        frontier.clear();
        frontier.push(source);
        while let Some(vertex) = frontier.pop() {
            for &(next, prob) in &out_links[vertex] {
                if !heard[next] && rng.unit() < prob {
                    heard[next] = true;
                    frontier.push(next);
                }
            }
        }
        for (vertex, was_heard) in heard.iter().enumerate() {
            hits[vertex] += u32::from(*was_heard);
        }
    }
    Ok(hits
        .into_iter()
        .map(|count| f64::from(count) / MONTE_CARLO_TRIALS as f64)
        .collect())
}

#[derive(Default)]
struct FactorStats {
    steps: usize,
    depth: usize,
}

/// Exact edge-conditioned s-t reachability in a general directed graph using:
/// 1. Forward/backward reachability pruning,
/// 2. Direct `(source, target)` peeling, parallel edge merging, `p = 1.0` contraction, and
///    degree-2 series reduction,
/// 3. Disjoint internal-component product decomposition,
/// 4. Frontier Shannon factoring on outgoing edges from `source` (within `MAX_FACTORING_STEPS`).
fn exact_s_t_reachability(
    num_vertices: usize,
    source: usize,
    target: usize,
    edges: &[DirEdge],
    cancel: &CancellationToken,
) -> Result<(f64, bool), AnalysisError> {
    if source == target {
        return Ok((1.0, true));
    }
    let mut stats = FactorStats::default();
    solve_subproblem(
        num_vertices,
        source,
        target,
        edges.to_vec(),
        cancel,
        &mut stats,
    )
}

/// Tracks recursion depth around [`solve_subproblem_inner`] so deep pivot chains degrade to the
/// approximation instead of overflowing the stack.
fn solve_subproblem(
    num_vertices: usize,
    source: usize,
    target: usize,
    edges: Vec<DirEdge>,
    cancel: &CancellationToken,
    stats: &mut FactorStats,
) -> Result<(f64, bool), AnalysisError> {
    if cancel.is_canceled() {
        return Err(AnalysisError::Canceled);
    }
    if stats.depth >= MAX_FACTORING_DEPTH {
        return Ok((
            disjoint_paths_lower_bound(num_vertices, source, target, &edges, cancel)?,
            false,
        ));
    }
    stats.depth += 1;
    let result = solve_subproblem_inner(num_vertices, source, target, edges, cancel, stats);
    stats.depth -= 1;
    result
}

fn solve_subproblem_inner(
    num_vertices: usize,
    source: usize,
    target: usize,
    mut edges: Vec<DirEdge>,
    cancel: &CancellationToken,
    stats: &mut FactorStats,
) -> Result<(f64, bool), AnalysisError> {
    if cancel.is_canceled() {
        return Err(AnalysisError::Canceled);
    }
    if stats.steps >= MAX_FACTORING_STEPS {
        return Ok((
            disjoint_paths_lower_bound(num_vertices, source, target, &edges, cancel)?,
            false,
        ));
    }
    stats.steps += 1;

    let mut direct_peel = 0.0_f64;

    loop {
        if cancel.is_canceled() {
            return Err(AnalysisError::Canceled);
        }
        sanitize_and_merge(source, target, &mut edges);
        if edges.is_empty() {
            return Ok((direct_peel.clamp(0.0, 1.0), true));
        }

        // Peel any direct (source -> target) edge immediately.
        if let Some(pos) = edges
            .iter()
            .position(|edge| edge.from == source && edge.to == target)
        {
            let p_st = edges.swap_remove(pos).prob;
            direct_peel = independent_union(direct_peel, p_st);
            if direct_peel >= 1.0 {
                return Ok((1.0, true));
            }
            continue;
        }

        // Contract deterministic edges leaving source: (source -> u) with p == 1.0.
        if let Some(edge) = edges
            .iter()
            .find(|edge| edge.from == source && edge.prob >= 1.0)
            .copied()
        {
            contract_into_source(source, edge.to, &mut edges);
            continue;
        }

        // Contract deterministic edges entering target: (u -> target) with p == 1.0.
        if let Some(edge) = edges
            .iter()
            .find(|edge| edge.to == target && edge.prob >= 1.0)
            .copied()
        {
            contract_into_target(target, edge.from, &mut edges);
            continue;
        }

        // Prune to vertices both reachable from `source` and able to reach `target`.
        prune_to_st(num_vertices, source, target, &mut edges);
        if edges.is_empty() {
            return Ok((direct_peel.clamp(0.0, 1.0), true));
        }

        // Series reduction on any internal vertex with in_deg == 1 and out_deg == 1.
        if let Some((u, in_edge, out_edge)) =
            find_series_vertex(num_vertices, source, target, &edges)
        {
            edges.retain(|e| e.from != u && e.to != u);
            if in_edge.from != out_edge.to
                && in_edge.from != target
                && out_edge.to != source
                && in_edge.prob * out_edge.prob > 0.0
            {
                edges.push(DirEdge {
                    from: in_edge.from,
                    to: out_edge.to,
                    prob: in_edge.prob * out_edge.prob,
                });
            }
            continue;
        }

        break;
    }

    // Decompose into edge-disjoint internal components if possible.
    let components = split_internal_components(num_vertices, source, target, &edges);
    if components.len() >= 2 {
        let mut combined = direct_peel;
        let mut all_exact = true;
        for comp in components {
            let (p_comp, exact_comp) =
                solve_subproblem(num_vertices, source, target, comp, cancel, stats)?;
            all_exact &= exact_comp;
            combined = independent_union(combined, p_comp);
        }
        return Ok((combined, all_exact));
    }

    // Frontier Shannon factoring: pick an edge leaving `source` to pivot on.
    let pivot = pick_source_pivot(num_vertices, source, &edges);
    let Some(pivot) = pivot else {
        return Ok((direct_peel.clamp(0.0, 1.0), true));
    };

    let mut on_edges = Vec::with_capacity(edges.len());
    let mut off_edges = Vec::with_capacity(edges.len());
    for &e in &edges {
        if e.from == pivot.from && e.to == pivot.to {
            continue;
        }
        on_edges.push(e);
        off_edges.push(e);
    }
    contract_into_source(source, pivot.to, &mut on_edges);

    let (p_on, exact_on) = solve_subproblem(num_vertices, source, target, on_edges, cancel, stats)?;
    let (p_off, exact_off) =
        solve_subproblem(num_vertices, source, target, off_edges, cancel, stats)?;

    let p_sub = pivot.prob * p_on + (1.0 - pivot.prob) * p_off;
    let combined = independent_union(direct_peel, p_sub);
    Ok((combined.clamp(0.0, 1.0), exact_on && exact_off))
}

fn sanitize_and_merge(source: usize, target: usize, edges: &mut Vec<DirEdge>) {
    edges.retain(|e| {
        e.from != e.to && e.to != source && e.from != target && e.prob.is_finite() && e.prob > 0.0
    });
    if edges.len() <= 1 {
        return;
    }
    edges.sort_unstable_by_key(|e| (e.from, e.to));
    let mut write = 0usize;
    let mut read = 0usize;
    while read < edges.len() {
        let (from, to) = (edges[read].from, edges[read].to);
        let mut prob = edges[read].prob.clamp(0.0, 1.0);
        read += 1;
        while read < edges.len() && edges[read].from == from && edges[read].to == to {
            prob = independent_union(prob, edges[read].prob.clamp(0.0, 1.0));
            read += 1;
        }
        edges[write] = DirEdge { from, to, prob };
        write += 1;
    }
    edges.truncate(write);
}

fn contract_into_source(source: usize, contracted: usize, edges: &mut [DirEdge]) {
    for edge in edges.iter_mut() {
        if edge.from == contracted {
            edge.from = source;
        }
        if edge.to == contracted {
            edge.to = source;
        }
    }
}

fn contract_into_target(target: usize, contracted: usize, edges: &mut [DirEdge]) {
    for edge in edges.iter_mut() {
        if edge.to == contracted {
            edge.to = target;
        } else if edge.from == contracted {
            // Once `contracted` reaches `target` with prob 1, continuing past it adds no value.
            edge.prob = 0.0;
        }
    }
}

fn prune_to_st(num_vertices: usize, source: usize, target: usize, edges: &mut Vec<DirEdge>) {
    let mut outgoing = vec![Vec::new(); num_vertices];
    let mut incoming = vec![Vec::new(); num_vertices];
    for edge in edges.iter() {
        outgoing[edge.from].push(edge.to);
        incoming[edge.to].push(edge.from);
    }
    let mut forward = vec![false; num_vertices];
    let mut backward = vec![false; num_vertices];
    let mut queue = VecDeque::new();

    forward[source] = true;
    queue.push_back(source);
    while let Some(u) = queue.pop_front() {
        for &v in &outgoing[u] {
            if !forward[v] {
                forward[v] = true;
                queue.push_back(v);
            }
        }
    }
    if !forward[target] {
        edges.clear();
        return;
    }

    backward[target] = true;
    queue.push_back(target);
    while let Some(v) = queue.pop_front() {
        for &u in &incoming[v] {
            if !backward[u] {
                backward[u] = true;
                queue.push_back(u);
            }
        }
    }

    edges.retain(|edge| {
        forward[edge.from] && backward[edge.from] && forward[edge.to] && backward[edge.to]
    });
}

fn find_series_vertex(
    num_vertices: usize,
    source: usize,
    target: usize,
    edges: &[DirEdge],
) -> Option<(usize, DirEdge, DirEdge)> {
    let mut in_deg = vec![0usize; num_vertices];
    let mut out_deg = vec![0usize; num_vertices];
    let mut last_in: Vec<Option<DirEdge>> = vec![None; num_vertices];
    let mut last_out: Vec<Option<DirEdge>> = vec![None; num_vertices];

    for &edge in edges {
        out_deg[edge.from] += 1;
        in_deg[edge.to] += 1;
        last_out[edge.from] = Some(edge);
        last_in[edge.to] = Some(edge);
    }

    for v in 0..num_vertices {
        if v != source && v != target && in_deg[v] == 1 && out_deg[v] == 1 {
            return Some((v, last_in[v]?, last_out[v]?));
        }
    }
    None
}

fn split_internal_components(
    num_vertices: usize,
    source: usize,
    target: usize,
    edges: &[DirEdge],
) -> Vec<Vec<DirEdge>> {
    let mut parent: Vec<usize> = (0..num_vertices).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    fn union(parent: &mut [usize], a: usize, b: usize) {
        let ra = find(parent, a);
        let rb = find(parent, b);
        if ra != rb {
            parent[rb] = ra;
        }
    }

    for &edge in edges {
        if edge.from != source && edge.from != target && edge.to != source && edge.to != target {
            union(&mut parent, edge.from, edge.to);
        }
    }

    let mut groups: HashMap<usize, Vec<DirEdge>> = HashMap::new();
    for &edge in edges {
        let internal = if edge.from != source && edge.from != target {
            edge.from
        } else {
            edge.to
        };
        let root = find(&mut parent, internal);
        groups.entry(root).or_default().push(edge);
    }

    let mut out: Vec<(usize, Vec<DirEdge>)> = groups.into_iter().collect();
    out.sort_by_key(|(root, _)| *root);
    out.into_iter().map(|(_, es)| es).collect()
}

fn pick_source_pivot(num_vertices: usize, source: usize, edges: &[DirEdge]) -> Option<DirEdge> {
    let mut degree = vec![0usize; num_vertices];
    for &edge in edges {
        degree[edge.from] += 1;
        degree[edge.to] += 1;
    }
    edges
        .iter()
        .filter(|edge| edge.from == source)
        .copied()
        .max_by(|a, b| {
            degree[a.to]
                .cmp(&degree[b.to])
                .then_with(|| a.prob.total_cmp(&b.prob))
                .then_with(|| a.to.cmp(&b.to))
        })
}

/// Lower bound used if factoring exceeds [`MAX_FACTORING_STEPS`] or [`MAX_FACTORING_DEPTH`].
///
/// Takes the most likely path, removes its links, and repeats. Paths that share no link succeed
/// independently, so `1 - product(1 - p_path)` is the exact probability that at least one of them
/// delivers. The real graph has more paths than these, so the true probability can only be
/// higher: this never overstates delivery.
fn disjoint_paths_lower_bound(
    num_vertices: usize,
    source: usize,
    target: usize,
    edges: &[DirEdge],
    cancel: &CancellationToken,
) -> Result<f64, AnalysisError> {
    let mut out_links: Vec<Vec<usize>> = vec![Vec::new(); num_vertices];
    for (ix, edge) in edges.iter().enumerate() {
        out_links[edge.from].push(ix);
    }
    let mut used = vec![false; edges.len()];
    let mut combined = 0.0;
    // Every pass removes at least one link, so this ends.
    while let Some((prob, path)) = best_unused_path(&out_links, edges, &used, source, target) {
        if cancel.is_canceled() {
            return Err(AnalysisError::Canceled);
        }
        combined = independent_union(combined, prob);
        for ix in path {
            used[ix] = true;
        }
    }
    Ok(combined)
}

/// The most likely `source -> target` path over links not yet `used`, as its probability and the
/// indices of its links.
fn best_unused_path(
    out_links: &[Vec<usize>],
    edges: &[DirEdge],
    used: &[bool],
    source: usize,
    target: usize,
) -> Option<(f64, Vec<usize>)> {
    let n = out_links.len();
    let mut prob = vec![0.0_f64; n];
    let mut via: Vec<Option<usize>> = vec![None; n];
    let mut settled = vec![false; n];
    let mut heap = std::collections::BinaryHeap::new();
    prob[source] = 1.0;
    heap.push(BestFirst {
        prob: 1.0,
        vertex: source,
    });
    while let Some(BestFirst { vertex, .. }) = heap.pop() {
        if std::mem::replace(&mut settled[vertex], true) {
            continue;
        }
        if vertex == target {
            break;
        }
        for &ix in &out_links[vertex] {
            let edge = edges[ix];
            let candidate = prob[vertex] * edge.prob;
            if !used[ix] && !settled[edge.to] && candidate > prob[edge.to] {
                prob[edge.to] = candidate;
                via[edge.to] = Some(ix);
                heap.push(BestFirst {
                    prob: candidate,
                    vertex: edge.to,
                });
            }
        }
    }
    if !settled[target] || prob[target] <= 0.0 {
        return None;
    }
    let mut path = Vec::new();
    let mut at = target;
    while at != source {
        let ix = via[at]?;
        path.push(ix);
        at = edges[ix].from;
    }
    Some((prob[target], path))
}

/// Helper for tests and headless callers to build [`CoverageNodeSummary`] slices.
pub fn coverage_node_summary(id: NodeId, name: impl Into<String>) -> CoverageNodeSummary {
    CoverageNodeSummary {
        id,
        name: name.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::fixtures::{SnapshotBuilder, at_least};
    use crate::graph::models::NodeType;

    fn default_prob_model() -> SuccessProbabilityModel {
        SuccessProbabilityModel::FadeMarginLogistic {
            midpoint_db: 3.0,
            steepness: 1.0,
        }
    }

    #[test]
    fn solver_degrades_to_the_approximation_at_the_depth_cap() {
        // source 0 -> {1, 2} -> target 3: needs factoring to solve exactly.
        let edges = vec![
            DirEdge {
                from: 0,
                to: 1,
                prob: 0.5,
            },
            DirEdge {
                from: 0,
                to: 2,
                prob: 0.5,
            },
            DirEdge {
                from: 1,
                to: 3,
                prob: 0.5,
            },
            DirEdge {
                from: 2,
                to: 3,
                prob: 0.5,
            },
            DirEdge {
                from: 1,
                to: 2,
                prob: 0.5,
            },
        ];
        let cancel = CancellationToken::new();
        let mut stats = FactorStats::default();
        let (exact_p, exact) =
            solve_subproblem(4, 0, 3, edges.clone(), &cancel, &mut stats).unwrap();
        assert!(exact);
        assert_eq!(stats.depth, 0, "depth must unwind after solving");

        let mut capped = FactorStats {
            steps: 0,
            depth: MAX_FACTORING_DEPTH,
        };
        let (approx_p, exact) = solve_subproblem(4, 0, 3, edges, &cancel, &mut capped).unwrap();
        assert!(!exact, "a capped solve must be flagged approximate");
        assert_eq!(capped.steps, 0, "a capped solve must not recurse");
        assert!(
            approx_p <= exact_p + 1e-9,
            "the fallback must never overstate delivery: {approx_p} vs exact {exact_p}"
        );
        // Two edge-disjoint routes (0-1-3 and 0-2-3) at 0.25 each.
        assert!((approx_p - (1.0 - 0.75 * 0.75)).abs() < 1e-9);
    }

    #[test]
    fn simulation_agrees_with_the_exact_solver_and_repeats_exactly() {
        // Wheatstone bridge with a back link: 0 -> {1, 2}, 1 <-> 2, {1, 2} -> 3.
        let edges = [
            (0, 1, 0.6),
            (0, 2, 0.5),
            (1, 2, 0.7),
            (2, 1, 0.4),
            (1, 3, 0.55),
            (2, 3, 0.65),
        ]
        .map(|(from, to, prob)| DirEdge { from, to, prob });
        let cancel = CancellationToken::new();
        let (exact, solved_exactly) = exact_s_t_reachability(4, 0, 3, &edges, &cancel).unwrap();
        assert!(solved_exactly);

        let first = monte_carlo_reachability(4, 0, &edges, &cancel).unwrap();
        let second = monte_carlo_reachability(4, 0, &edges, &cancel).unwrap();
        assert_eq!(first, second, "a fixed seed must repeat exactly");
        let noise = (exact * (1.0 - exact) / MONTE_CARLO_TRIALS as f64).sqrt();
        assert!(
            (first[3] - exact).abs() < 5.0 * noise,
            "simulated {} vs exact {exact}",
            first[3]
        );
        assert_eq!(first[0], 1.0, "the source always hears itself");
    }

    #[test]
    fn a_canceled_simulation_stops() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let edge = [DirEdge {
            from: 0,
            to: 1,
            prob: 0.5,
        }];
        assert!(matches!(
            monte_carlo_reachability(2, 0, &edge, &cancel),
            Err(AnalysisError::Canceled)
        ));
    }

    /// A chain `0 -> 1 -> ... -> links.len()` whose first node hears the transmission at 100%.
    fn chain_reachability(link_probs: &[f32]) -> RelayReachabilityResult {
        let links: Vec<(u16, u16, f32)> = link_probs
            .iter()
            .enumerate()
            .map(|(i, &p)| (i as u16, i as u16 + 1, p))
            .collect();
        let snap = build_prob_snapshot(link_probs.len() + 1, &links);
        let types: HashMap<NodeId, NodeType> = snap
            .nodes
            .iter()
            .map(|n| (n.project_id, NodeType::Repeater))
            .collect();
        let obs = vec![make_obs(
            0,
            snap.nodes[0].project_id,
            "R0",
            NodeType::Repeater,
            Some(10.0),
            1.0,
            false,
        )];
        compute_node_reachability(
            &snap,
            &at_least(-100.0),
            &types,
            None,
            &obs,
            &CancellationToken::new(),
        )
        .unwrap()
    }

    fn reach_of(result: &RelayReachabilityResult, node: usize) -> Option<f32> {
        result
            .node_rows
            .iter()
            .find(|row| row.node_ix as usize == node)
            .map(|row| row.total_rx_prob)
            .filter(|p| *p > 0.0)
    }

    #[test]
    fn weak_chain_keeps_its_full_probability() {
        // Node k is reached with 0.5^k: node 6 is 1.56%, node 7 is 0.78%, node 8 is 0.39%.
        let res = chain_reachability(&[0.5; 8]);
        for (node, expected) in [(6, 0.015_625), (7, 0.007_812_5), (8, 0.003_906_25)] {
            let got = reach_of(&res, node).expect("a weak node is still reported");
            assert!((got - expected).abs() < 1e-6, "node {node}: {got}");
        }
        assert!(res.exact_graph);
    }

    #[test]
    fn graph_does_not_impose_a_firmware_hop_limit() {
        let res = chain_reachability(&[0.999; 66]);
        let got = reach_of(&res, 66).unwrap();
        assert!((got - 0.999_f32.powi(66)).abs() < 1e-6);
        assert_eq!(
            res.node_rows
                .iter()
                .find(|row| row.node_ix == 66)
                .unwrap()
                .best_hop_count,
            Some(67)
        );
    }

    #[test]
    fn weak_alternatives_behind_a_shared_link_have_a_meaningful_combined_probability() {
        let mut links = Vec::new();
        let target = 21;
        for branch in 1..target {
            links.push((0, branch, 0.1));
            links.push((branch, target, 0.1));
        }
        let snap = build_prob_snapshot(usize::from(target) + 1, &links);
        let obs = vec![make_obs(
            0,
            snap.nodes[0].project_id,
            "Ingress",
            NodeType::Repeater,
            Some(10.0),
            0.9,
            false,
        )];
        let res = compute_node_reachability(
            &snap,
            &at_least(-100.0),
            &HashMap::new(),
            None,
            &obs,
            &CancellationToken::new(),
        )
        .unwrap();
        let expected = 0.9 * (1.0 - 0.99_f32.powi(20));
        let got = reach_of(&res, usize::from(target)).unwrap_or(0.0);
        assert!(
            (got - expected).abs() < 1e-6,
            "got {got}, expected {expected}"
        );
        assert!(res.exact_graph);
    }

    #[test]
    fn accepted_tiny_hop_preserves_its_probability() {
        let res = chain_reachability(&[1e-20]);
        let got = reach_of(&res, 1).unwrap_or(0.0);
        assert!((got / 1e-20 - 1.0).abs() < 1e-6, "got {got:e}");
    }

    #[test]
    fn packet_single_point_conditions_on_shared_ingress_and_treats_target_as_terminal() {
        use super::routes::{PacketRouteGraph, RouteExit};

        let snapshot = build_prob_snapshot(4, &[(0, 1, 1.0), (0, 2, 1.0), (3, 2, 1.0)]);
        let ingress = [(0, 0.5), (3, 0.2)].map(|(idx, prob)| {
            let node = &snapshot.nodes[idx];
            make_obs(
                node.ix,
                node.project_id,
                &node.display_name,
                NodeType::Repeater,
                Some(3.0),
                prob,
                false,
            )
        });
        let policy = at_least(-100.0);
        let cancel = CancellationToken::new();
        let target = snapshot.nodes[3].project_id;
        let reach = compute_node_reachability_with_terminal(
            &snapshot,
            &policy,
            &HashMap::new(),
            None,
            Some(target),
            &ingress,
            &cancel,
        )
        .unwrap();
        assert_eq!(reach_of(&reach, 3), Some(0.2));
        assert_eq!(reach_of(&reach, 2), Some(0.5));
        let exits = [
            Some(snapshot.nodes[1].project_id),
            Some(snapshot.nodes[2].project_id),
            None,
        ]
        .map(|node_id| RouteExit {
            node_id,
            probability: 0.5,
            representative_probability: 0.5,
            margin_db: 3.0,
            coords: (0.0, 0.0),
        });
        let graph = PacketRouteGraph::new(
            &snapshot,
            &policy,
            &reach,
            Some(target),
            &ingress,
            &exits,
            &cancel,
        )
        .unwrap();
        let (via_repeaters, exact) = graph.point_repeater_probability(&cancel).unwrap();
        assert!(exact);
        assert!((via_repeaters - 0.375).abs() < 1e-12);
        assert!((combine_point_direct(via_repeaters, Some(0.5)) - 0.6875).abs() < 1e-12);
    }

    #[test]
    fn packet_circle_grid_is_bounded_at_high_latitudes_and_crosses_the_dateline() {
        for circle in [
            (45.0, 0.0, 200_000.0),
            (80.0, 179.5, 200_000.0),
            (89.0, -179.5, 200_000.0),
        ] {
            let grid = effective_circle_hex_resolution_at(10.0, circle);
            let cells = enumerate_circle_hexes(circle.0, circle.1, circle.2, grid);
            assert!(!cells.is_empty());
            assert!(cells.len() <= MAX_TARGET_CIRCLE_HEXES);
            assert!(cells.iter().all(|&(q, r)| {
                let (lat, lon) = hex_to_latlon_global(q, r, grid);
                (-90.0..=90.0).contains(&lat) && (-180.0..180.0).contains(&lon)
            }));
        }

        let resolution = 1_000.0;
        let circle = (0.0, 179.95, 20_000.0);
        let (q, r) = latlon_to_hex_global(0.0, -179.95, resolution);
        let unavailable = HexCell {
            polygon: hex_cell_polygon(q, r, resolution).to_vec(),
            color_rgba: (120, 40, 200, 255),
            snr_db: 0.0,
            unavailable_offline: true,
            best_unit: None,
        };
        let summary = evaluate_hexel_delivery(
            &[unavailable],
            resolution,
            &chain_reachability(&[]),
            &HashMap::new(),
            &HexelDeliveryOptions {
                prob_model: default_prob_model(),
                minimum_margin_db: 0.0,
                minimum_success_prob: 0.0,
                circle: Some(circle),
            },
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(summary.bands.unavailable_offline, 1);
        assert!(
            summary
                .overlay_cells
                .iter()
                .any(|cell| cell.center().1 > 179.9)
        );
        assert!(
            summary
                .overlay_cells
                .iter()
                .any(|cell| cell.center().1 < -179.9)
        );
    }

    #[test]
    fn shared_ingress_is_counted_once() {
        let snap = build_prob_snapshot(4, &[(0, 1, 0.9), (0, 2, 0.7), (1, 3, 0.6), (2, 3, 0.5)]);
        let types: HashMap<NodeId, NodeType> = snap
            .nodes
            .iter()
            .map(|n| (n.project_id, NodeType::Repeater))
            .collect();
        let obs = vec![make_obs(
            0,
            snap.nodes[0].project_id,
            "R1",
            NodeType::Repeater,
            Some(5.0),
            0.8,
            false,
        )];
        let res = compute_node_reachability(
            &snap,
            &at_least(-100.0),
            &types,
            None,
            &obs,
            &CancellationToken::new(),
        )
        .unwrap();
        let r4 = res.repeater_probs[&snap.nodes[3].project_id];
        assert!((r4 - 0.5608).abs() < 1e-5, "got {r4}");
    }

    #[test]
    fn packet_routes_rank_complete_delivery_and_keep_alternatives_for_a_pair() {
        use super::routes::{PacketRouteGraph, RouteExit, RouteFilter};

        let snapshot = build_prob_snapshot(
            7,
            &[
                (0, 2, 0.2),
                (2, 0, 1.0),
                (0, 4, 1.0),
                (4, 2, 1.0),
                (1, 2, 0.9),
                (1, 3, 0.8),
                (3, 2, 0.8),
                (2, 1, 1.0),
                (1, 5, 0.5),
                (6, 2, 1.0),
            ],
        );
        let ingress = [(0, 0.99), (1, 0.80), (5, 0.15), (6, 0.01)].map(|(ix, prob)| {
            let node = &snapshot.nodes[ix];
            make_obs(
                node.ix,
                node.project_id,
                &node.display_name,
                NodeType::Repeater,
                Some(10.0),
                prob,
                false,
            )
        });
        let cancel = CancellationToken::new();
        let reachability = compute_node_reachability(
            &snapshot,
            &crate::analysis::fixtures::any_link(),
            &HashMap::from([(snapshot.nodes[4].project_id, NodeType::User)]),
            None,
            &ingress,
            &cancel,
        )
        .unwrap();
        let exits = [2, 5].map(|ix| RouteExit {
            node_id: Some(snapshot.nodes[ix].project_id),
            probability: 0.9,
            representative_probability: 0.9,
            margin_db: 12.0,
            coords: (47.0, -122.0),
        });
        let graph = PacketRouteGraph::new(
            &snapshot,
            &crate::analysis::fixtures::any_link(),
            &reachability,
            None,
            &ingress,
            &exits,
            &cancel,
        )
        .unwrap();
        let id = |ix: usize| snapshot.nodes[ix].project_id;
        let (entry, exit) = graph.rank_endpoints(&cancel).unwrap();
        assert_eq!(
            entry.iter().map(|row| row.node_id).collect::<Vec<_>>(),
            [id(1), id(0), id(5), id(6)]
        );
        assert_eq!(
            exit.iter().map(|row| row.node_id).collect::<Vec<_>>(),
            [id(2), id(5)]
        );

        let routes = graph.routes(RouteFilter::default(), &cancel).unwrap();
        assert_eq!(routes.paths[0].repeaters, [id(1), id(2)]);
        assert!((routes.paths[0].probability - 0.648).abs() < 1e-6);
        let pair = graph
            .routes(
                RouteFilter {
                    entry: Some(id(1)),
                    exit: Some(id(2)),
                },
                &cancel,
            )
            .unwrap();
        assert_eq!(
            pair.paths
                .iter()
                .map(|route| route.repeaters.clone())
                .collect::<Vec<_>>(),
            [vec![id(1), id(2)], vec![id(1), id(3), id(2)]]
        );
        assert!((pair.paths[1].probability - 0.4608).abs() < 1e-6);
        let same = graph
            .routes(
                RouteFilter {
                    entry: Some(id(5)),
                    exit: Some(id(5)),
                },
                &cancel,
            )
            .unwrap();
        assert_eq!(same.paths[0].repeaters, [id(5)]);
    }

    fn build_prob_snapshot(node_count: usize, links: &[(u16, u16, f32)]) -> NetworkSnapshot {
        let mut b = SnapshotBuilder::with_nodes(node_count);
        for i in 0..node_count as NodeIx {
            b = b.backbone(i);
        }
        for &(u, v, _) in links {
            b = b.directed(u, v, 10.0);
        }
        let mut snap = b.build();
        let mut edges = snap.edges.to_vec();
        for &(u, v, prob) in links {
            if let Some(edge_ix) = snap.find_edge(u, v) {
                edges[edge_ix as usize].success_probability = prob;
            }
        }
        snap.edges = std::sync::Arc::from(edges);
        snap
    }

    fn make_obs(
        ix: NodeIx,
        id: NodeId,
        name: &str,
        node_type: NodeType,
        margin_db: Option<f32>,
        prob: f32,
        is_origin_node: bool,
    ) -> IngressObservation {
        let can_relay = node_type == NodeType::Repeater || is_origin_node;
        IngressObservation {
            node_ix: ix,
            node_id: id,
            display_name: name.to_string(),
            node_type,
            can_relay,
            is_origin_node,
            margin_db,
            distance_m: 1000.0,
            policy_accepted: margin_db.is_some() || is_origin_node,
            rejection_reason: None,
            ingress_prob: prob,
        }
    }

    #[test]
    fn hop_probability_respects_threshold_and_logistic_curve() {
        let model = default_prob_model();
        assert_eq!(hop_probability(model, -0.1, 0.0), 0.0);
        assert_eq!(hop_probability(model, f32::NAN, 0.0), 0.0);

        let at_mid = hop_probability(model, 3.0, 0.0);
        assert!((at_mid - 0.5).abs() < 1e-6);

        let strong = hop_probability(model, 20.0, 0.0);
        assert!(strong > 0.9999);
    }

    #[test]
    fn shared_upstream_diamond_does_not_double_count_bottleneck() {
        // Virtual origin -> R1 (0.8), R1 -> R2 (0.9), R1 -> R3 (0.7), R2 -> R4 (0.6), R3 -> R4 (0.5).
        // Exact P(R4) = 0.8 * (1 - (1 - 0.9*0.6)*(1 - 0.7*0.5)) = 0.8 * (1 - 0.46*0.65) = 0.5608.
        let snap = build_prob_snapshot(4, &[(0, 1, 0.9), (0, 2, 0.7), (1, 3, 0.6), (2, 3, 0.5)]);

        let types: HashMap<NodeId, NodeType> = snap
            .nodes
            .iter()
            .map(|n| (n.project_id, NodeType::Repeater))
            .collect();
        let obs = vec![make_obs(
            0,
            snap.nodes[0].project_id,
            "R1",
            NodeType::Repeater,
            Some(5.0),
            0.8,
            false,
        )];

        let res = compute_node_reachability(
            &snap,
            &at_least(-100.0),
            &types,
            None,
            &obs,
            &CancellationToken::new(),
        )
        .unwrap();

        assert!(res.exact_graph);
        let r4_prob = res.repeater_probs[&snap.nodes[3].project_id];
        assert!(
            (r4_prob - 0.5608).abs() < 1e-5,
            "expected exact 0.5608, got {r4_prob}"
        );
    }

    #[test]
    fn cycle_between_repeaters_does_not_inflate_reachability() {
        // O -> R1 (0.5), O -> R2 (0.5), R1 <-> R2 (0.8 each), R1 -> R3 (1.0).
        // R3 gets packet iff R1 gets it; R1 gets it via O->R1 OR (O->R1 fails AND O->R2->R1):
        // P(R3) = 0.5 + 0.5 * (0.5 * 0.8) = 0.7.
        let snap = build_prob_snapshot(3, &[(0, 1, 0.8), (1, 0, 0.8), (0, 2, 1.0)]);

        let types: HashMap<NodeId, NodeType> = snap
            .nodes
            .iter()
            .map(|n| (n.project_id, NodeType::Repeater))
            .collect();
        let obs = vec![
            make_obs(
                0,
                snap.nodes[0].project_id,
                "R1",
                NodeType::Repeater,
                Some(3.0),
                0.5,
                false,
            ),
            make_obs(
                1,
                snap.nodes[1].project_id,
                "R2",
                NodeType::Repeater,
                Some(3.0),
                0.5,
                false,
            ),
        ];

        let res = compute_node_reachability(
            &snap,
            &at_least(-100.0),
            &types,
            None,
            &obs,
            &CancellationToken::new(),
        )
        .unwrap();

        assert!(res.exact_graph);
        let r3_prob = res.repeater_probs[&snap.nodes[2].project_id];
        assert!(
            (r3_prob - 0.7).abs() < 1e-5,
            "expected exact 0.7, got {r3_prob}"
        );
    }

    #[test]
    fn wheatstone_bridge_computes_exact_reliability() {
        // Virtual O -> R0 (0.5), O -> R1 (0.5), R0 <-> R1 (0.8), R0 -> R2 (0.6), R1 -> R2 (0.4).
        let snap = build_prob_snapshot(3, &[(0, 1, 0.8), (1, 0, 0.8), (0, 2, 0.6), (1, 2, 0.4)]);

        let types: HashMap<NodeId, NodeType> = snap
            .nodes
            .iter()
            .map(|n| (n.project_id, NodeType::Repeater))
            .collect();
        let obs = vec![
            make_obs(
                0,
                snap.nodes[0].project_id,
                "R0",
                NodeType::Repeater,
                Some(3.0),
                0.5,
                false,
            ),
            make_obs(
                1,
                snap.nodes[1].project_id,
                "R1",
                NodeType::Repeater,
                Some(3.0),
                0.5,
                false,
            ),
        ];
        let res = compute_node_reachability(
            &snap,
            &at_least(-100.0),
            &types,
            None,
            &obs,
            &CancellationToken::new(),
        )
        .unwrap();

        // Brute-force truth over 6 edges:
        let probs = [0.5_f64, 0.5, 0.8, 0.8, 0.6, 0.4];
        let mut expected = 0.0_f64;
        for mask in 0..(1 << 6) {
            let mut p_state = 1.0;
            for (bit, &edge_p) in probs.iter().enumerate() {
                if (mask & (1 << bit)) != 0 {
                    p_state *= edge_p;
                } else {
                    p_state *= 1.0 - edge_p;
                }
            }
            let s0 = (mask & 1) != 0;
            let s1 = (mask & 2) != 0;
            let e01 = (mask & 4) != 0;
            let e10 = (mask & 8) != 0;
            let e02 = (mask & 16) != 0;
            let e12 = (mask & 32) != 0;
            let r0 = s0 || (s1 && e10);
            let r1 = s1 || (s0 && e01);
            let r2 = (r0 && e02) || (r1 && e12);
            if r2 {
                expected += p_state;
            }
        }

        let got = f64::from(res.repeater_probs[&snap.nodes[2].project_id]);
        assert!(
            (got - expected).abs() < 1e-5,
            "Wheatstone expected {expected:.6}, got {got:.6}"
        );
    }

    #[test]
    fn user_node_receives_but_never_relays_onward() {
        // Origin U0 (User) -> U1 (User, prob 0.9) -> R2 (Repeater, prob 0.9)
        // Also U0 -> R3 (Repeater, prob 0.8) -> U1 (User, prob 0.5).
        // U1 must NOT forward to R2, so R2 stays 0.0; U1 receives via U0 (0.9) or R3 (0.8*0.5=0.4):
        // P(U1) = 1 - (1 - 0.9)*(1 - 0.4) = 0.94.
        let snap = build_prob_snapshot(4, &[(0, 1, 0.9), (1, 2, 0.9), (0, 3, 0.8), (3, 1, 0.5)]);

        let mut types = HashMap::new();
        types.insert(snap.nodes[0].project_id, NodeType::User);
        types.insert(snap.nodes[1].project_id, NodeType::User);
        types.insert(snap.nodes[2].project_id, NodeType::Repeater);
        types.insert(snap.nodes[3].project_id, NodeType::Repeater);

        let res = compute_node_reachability(
            &snap,
            &at_least(-100.0),
            &types,
            Some(snap.nodes[0].project_id),
            &[],
            &CancellationToken::new(),
        )
        .unwrap();

        let row_map: HashMap<NodeId, &NodeDeliveryRow> =
            res.node_rows.iter().map(|r| (r.node_id, r)).collect();
        assert!((row_map[&snap.nodes[0].project_id].total_rx_prob - 1.0).abs() < 1e-6);
        assert_eq!(row_map[&snap.nodes[0].project_id].best_hop_count, Some(0));
        assert!((row_map[&snap.nodes[1].project_id].total_rx_prob - 0.94).abs() < 1e-5);
        assert!((row_map[&snap.nodes[2].project_id].total_rx_prob).abs() < 1e-6);
        assert!(!res.repeater_probs.contains_key(&snap.nodes[1].project_id));
        assert!(res.repeater_probs.contains_key(&snap.nodes[0].project_id));
    }

    #[test]
    fn shared_relay_ingress_caps_map_and_circle_probability() {
        let reach = chain_reachability(&[0.8, 1.0]);
        let names: Vec<_> = [1, 2]
            .map(|ix| {
                reach
                    .node_rows
                    .iter()
                    .find(|row| row.node_ix == ix)
                    .unwrap()
            })
            .into();
        let cell = HexCell {
            polygon: hex_cell_polygon(0, 0, 50.0).to_vec(),
            color_rgba: (0, 0, 0, 255),
            snr_db: 3.0,
            unavailable_offline: false,
            best_unit: Some(BestUnitCoverage {
                nodes: names
                    .iter()
                    .map(|node| coverage_node_summary(node.node_id, &node.display_name))
                    .collect(),
                winner_index: 0,
                directional_margins: Vec::new(),
                margins: (0..2)
                    .map(|node_index| CoverageNodeMargin {
                        node_index,
                        fade_margin_db: 20.0,
                    })
                    .collect(),
            }),
        };
        let (lat, lon) = hex_to_latlon_global(0, 0, 50.0);
        for circle in [None, Some((lat, lon, 150.0))] {
            let options = HexelDeliveryOptions {
                circle,
                minimum_margin_db: 0.0,
                minimum_success_prob: 0.0,
                prob_model: SuccessProbabilityModel::Unmodeled,
            };
            let summary = evaluate_hexel_delivery(
                std::slice::from_ref(&cell),
                50.0,
                &reach,
                &HashMap::new(),
                &options,
                &CancellationToken::new(),
            )
            .unwrap();
            assert!(
                (summary.max_prob_all.unwrap() - 0.8).abs() < 1e-6,
                "{:?}",
                summary.max_prob_all
            );
        }
    }

    #[test]
    fn sampled_hex_relays_share_the_gate_with_few_or_many_exits() {
        let links: Vec<_> = (1..=10).map(|ix| (0, ix, 0.6)).collect();
        let snap = build_prob_snapshot(11, &links);
        let ingress = [make_obs(
            0,
            snap.nodes[0].project_id,
            "Gate",
            NodeType::Repeater,
            Some(3.0),
            0.8,
            false,
        )];
        let cancel = CancellationToken::new();
        let reach = compute_node_reachability(
            &snap,
            &at_least(-100.0),
            &HashMap::new(),
            None,
            &ingress,
            &cancel,
        )
        .unwrap();
        let mut first = HexRelayOutcomes::new(&reach, &cancel).unwrap();
        let mut repeated = HexRelayOutcomes::new(&reach, &cancel).unwrap();
        assert_eq!(first.trials, Some(2048));
        let exits: Vec<_> = snap.nodes[1..]
            .iter()
            .map(|node| HexelRepeaterContribution {
                node_id: node.project_id,
                display_name: node.display_name.clone(),
                link_prob: 0.5,
                margin_db: 3.0,
                repeater_rx_prob: 0.48,
                combined_contribution: 0.24,
            })
            .collect();
        for count in [2, 8, 10] {
            let actual = first.delivery(&exits[..count], &cancel).unwrap();
            assert_eq!(actual, repeated.delivery(&exits[..count], &cancel).unwrap());
            let exact = 0.8 * (1.0 - 0.7_f64.powi(count as i32));
            assert!((actual - exact).abs() < 0.035, "{actual} vs {exact}");
        }
        cancel.cancel();
        assert!(matches!(
            HexRelayOutcomes::new(&reach, &cancel),
            Err(AnalysisError::Canceled)
        ));
    }

    #[test]
    fn hexel_combination_and_target_circle_include_unreached_zeros() {
        use crate::jobs::CoverageNodeMargin;

        let model = default_prob_model();
        let center_lat = 47.6;
        let center_lon = -122.3;
        let res_m = 50.0;
        let (q0, r0) = latlon_to_hex_global(center_lat, center_lon, res_m);
        let (hlat, hlon) = hex_to_latlon_global(q0, r0, res_m);

        let snapshot = build_prob_snapshot(2, &[]);
        let id1 = snapshot.nodes[0].project_id;
        let id2 = snapshot.nodes[1].project_id;
        let ingress = [(id1, 0.8), (id2, 0.5)]
            .into_iter()
            .enumerate()
            .map(|(ix, (id, p))| {
                make_obs(
                    ix as NodeIx,
                    id,
                    "repeater",
                    NodeType::Repeater,
                    Some(3.0),
                    p,
                    false,
                )
            })
            .collect::<Vec<_>>();
        let reachability = compute_node_reachability(
            &snapshot,
            &at_least(-100.0),
            &HashMap::new(),
            None,
            &ingress,
            &CancellationToken::new(),
        )
        .unwrap();
        let mut repeater_names = HashMap::new();
        repeater_names.insert(id1, "Rep A".to_string());
        repeater_names.insert(id2, "Rep B".to_string());

        let nodes = std::sync::Arc::from([
            coverage_node_summary(id1, "Rep A"),
            coverage_node_summary(id2, "Rep B"),
        ]);
        // At margin = 3.0 dB -> link prob = 0.5.
        // R1: 0.8 * 0.5 = 0.4, R2: 0.5 * 0.5 = 0.25 => P_hex = 1 - 0.6 * 0.75 = 0.55.
        let cell = HexCell {
            polygon: hex_cell_polygon(q0, r0, res_m).to_vec(),
            color_rgba: (0, 0, 0, 255),
            snr_db: 3.0,
            unavailable_offline: false,
            best_unit: Some(BestUnitCoverage {
                nodes,
                winner_index: 0,
                margins: vec![
                    CoverageNodeMargin {
                        node_index: 0,
                        fade_margin_db: 3.0,
                    },
                    CoverageNodeMargin {
                        node_index: 1,
                        fade_margin_db: 3.0,
                    },
                ],
                directional_margins: Vec::new(),
            }),
        };

        let options = HexelDeliveryOptions {
            prob_model: model,
            minimum_margin_db: 0.0,
            minimum_success_prob: 0.0,
            circle: Some((hlat, hlon, 150.0)),
        };
        let target_coords = cell.center();
        let cancel = CancellationToken::new();
        let summary = evaluate_hexel_delivery(
            &[cell],
            res_m,
            &reachability,
            &repeater_names,
            &options,
            &cancel,
        )
        .unwrap();

        assert!(summary.total_evaluated_hexes > 1);
        assert_eq!(summary.reached_hexes, 1);
        assert!((summary.max_prob_all.unwrap() - 0.55).abs() < 1e-5);
        assert!((summary.min_prob_all.unwrap() - 0.0).abs() < 1e-6);
        assert!((summary.mean_prob_reached.unwrap() - 0.55).abs() < 1e-5);
        assert!(summary.mean_prob_all < 0.55);
        assert_eq!(summary.bands.zero, summary.total_evaluated_hexes - 1);

        let exits = routes::circle_route_exits(&summary, &options, None, &cancel).unwrap();
        assert_eq!(exits.len(), 2);
        assert_eq!(exits[0].node_id, Some(id1));
        assert_eq!(exits[1].node_id, Some(id2));
        for exit in exits {
            assert_eq!(exit.coords, target_coords);
            assert_eq!(exit.representative_probability, 0.5);
            assert!((exit.probability - 0.5 / summary.total_evaluated_hexes as f64).abs() < 1e-9);
        }
    }

    #[test]
    fn single_point_direct_deduplicates_when_origin_is_evaluated_repeater() {
        let model = default_prob_model();
        let origin_id: NodeId = 1;
        let outcome = evaluate_point_repeaters(
            &[PointRepeaterCandidate {
                node_id: origin_id,
                display_name: "Origin Repeater".to_string(),
                repeater_rx_prob: 1.0,
                tx_margin_db: Some(3.0), // p = 0.5
                distance_m: 500.0,
                accepted: true,
                rejection_reason: None,
            }],
            model,
            0.0,
            0.0,
            Some(origin_id),
            Some(DirectLinkObservation {
                margin_db: Some(3.0),
                distance_m: 500.0,
                accepted: true,
                rejection_reason: None,
            }),
        );
        assert!(outcome.direct_deduplicated_as_origin_repeater);
        assert!((outcome.combined_prob - 0.5).abs() < 1e-5);

        // When origin is NOT an evaluated repeater (virtual point or User node), direct is independent:
        // 1 - (1 - 0.5)*(1 - 0.5) = 0.75.
        let outcome_virtual = evaluate_point_repeaters(
            &[PointRepeaterCandidate {
                node_id: 2,
                display_name: "Other Repeater".to_string(),
                repeater_rx_prob: 1.0,
                tx_margin_db: Some(3.0),
                distance_m: 500.0,
                accepted: true,
                rejection_reason: None,
            }],
            model,
            0.0,
            0.0,
            None,
            Some(DirectLinkObservation {
                margin_db: Some(3.0),
                distance_m: 500.0,
                accepted: true,
                rejection_reason: None,
            }),
        );
        assert!(!outcome_virtual.direct_deduplicated_as_origin_repeater);
        assert!((outcome_virtual.combined_prob - 0.75).abs() < 1e-5);
    }
}
