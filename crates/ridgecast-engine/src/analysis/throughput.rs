//! End-to-end throughput estimation. See docs/concepts/network-analysis.md.
//!
//! Three models of increasing pessimism run over the same route, and all three
//! are reported together. None of them is a packet-level simulation, and the
//! result says so: a half-duplex multi-hop radio network's real capacity depends
//! on MAC behavior this module does not model.
//!
//! - **Bottleneck** is an upper bound: the slowest hop, as if hops never
//!   contended with one another.
//! - **Serial shared airtime** assumes every hop competes for one medium, which
//!   is the right answer for a single-radio single-channel chain.
//! - **Interference-aware** groups hops into contention domains and takes the
//!   tightest domain, which sits between the other two when channel reuse or
//!   spatial separation lets some hops run concurrently.

use std::time::{Duration, Instant};

use super::jobs::CancellationToken;
use super::snapshot::{AnalysisEdge, EdgeIx, NetworkSnapshot, NodeIx};
use super::warnings::{AnalysisWarning, push_unique};

/// Frame timing and sizing used to turn a PHY rate into payload goodput.
#[derive(Clone, Debug)]
pub struct PacketProfile {
    pub payload_bytes: u32,
    /// PHY, MAC, and network header/trailer bytes carried with each payload.
    pub overhead_bytes: u32,
    /// Fixed preamble and PHY header time, independent of rate.
    pub preamble_seconds: f64,
    pub ack_airtime_seconds: f64,
    pub interframe_seconds: f64,
    /// Average time lost to backoff and deferral before a transmission starts.
    pub expected_contention_seconds: f64,
}

impl Default for PacketProfile {
    /// A 1500-byte payload with modest framing overhead. Deliberately generic:
    /// RidgeCast does not model a specific MAC, so these are stated assumptions
    /// rather than measurements, and every result carrying them is warned.
    fn default() -> Self {
        Self {
            payload_bytes: 1500,
            overhead_bytes: 64,
            preamble_seconds: 20e-6,
            ack_airtime_seconds: 30e-6,
            interframe_seconds: 30e-6,
            expected_contention_seconds: 60e-6,
        }
    }
}

impl PacketProfile {
    pub fn payload_bits(&self) -> f64 {
        f64::from(self.payload_bytes) * 8.0
    }

    pub fn total_transmitted_bits(&self) -> f64 {
        f64::from(self.payload_bytes + self.overhead_bytes) * 8.0
    }

    /// Per-frame time that does not scale with the PHY rate.
    fn fixed_overhead_seconds(&self) -> f64 {
        self.preamble_seconds
            + self.ack_airtime_seconds
            + self.interframe_seconds
            + self.expected_contention_seconds
    }
}

/// Which model produced [`ThroughputResult::estimated_bps`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThroughputModel {
    BottleneckUpperBound,
    SerialSharedAirtime,
    InterferenceAware,
}

#[derive(Clone, Debug)]
pub struct ThroughputRequest {
    pub model: ThroughputModel,
    pub packet: PacketProfile,
    /// Enumerate maximal cliques exactly instead of using the polynomial
    /// contention-domain approximation. Off by default: the enumeration is
    /// exponential in the worst case.
    pub exact_contention: bool,
    /// Refuse exact mode above this hop count.
    pub exact_hop_limit: usize,
    /// Wall-clock budget for exact mode.
    pub exact_timeout: Duration,
}

impl Default for ThroughputRequest {
    fn default() -> Self {
        Self {
            model: ThroughputModel::InterferenceAware,
            packet: PacketProfile::default(),
            exact_contention: false,
            exact_hop_limit: 30,
            exact_timeout: Duration::from_millis(250),
        }
    }
}

/// Per-hop airtime accounting, so a user can see where the time goes rather
/// than only what the total was.
#[derive(Clone, Debug)]
pub struct HopAirtime {
    pub edge: EdgeIx,
    pub from: NodeIx,
    pub to: NodeIx,
    /// Payload bits per second this hop can carry on its own.
    pub goodput_bps: Option<f64>,
    /// Seconds of medium time one payload costs, including retries.
    pub expected_airtime_seconds: Option<f64>,
    /// Expected transmissions per delivered frame, `1.0` when never retried.
    pub expected_attempts: f64,
}

#[derive(Clone, Debug)]
pub struct ThroughputResult {
    pub model: ThroughputModel,
    /// The estimate for the requested model. `None` when an input the model
    /// needs is unavailable — never zero standing in for "unknown".
    pub estimated_bps: Option<f64>,
    /// Model 1. Optimistic.
    pub bottleneck_bps: Option<f64>,
    /// Model 2. Conservative.
    pub serial_bps: Option<f64>,
    /// Model 3, when it could be computed.
    pub interference_aware_bps: Option<f64>,
    /// Hop that limits the bottleneck bound.
    pub limiting_edge: Option<EdgeIx>,
    /// Hops making up the tightest contention domain, for map highlighting.
    pub limiting_domain: Vec<EdgeIx>,
    pub per_hop: Vec<HopAirtime>,
    /// Exact mode did not finish (too many hops, out of time, or cancelled) and fell back to the
    /// approximation. The `ExactModeAborted` warning says which.
    pub timed_out: bool,
    pub warnings: Vec<AnalysisWarning>,
}

/// Payload bits per second one link can carry, accounting for framing overhead
/// and expected retransmissions.
///
/// Returns `None` when the PHY rate is unavailable, so a missing input surfaces
/// as "not available" rather than as a throughput of zero.
pub fn estimate_link_goodput(edge: &AnalysisEdge, packet: &PacketProfile) -> Option<f64> {
    let (_, goodput) = link_airtime_and_goodput(edge, packet);
    goodput
}

/// `(expected airtime per delivered payload, goodput)` for one link.
fn link_airtime_and_goodput(
    edge: &AnalysisEdge,
    packet: &PacketProfile,
) -> (Option<f64>, Option<f64>) {
    if edge.phy_rate_bps <= 0.0 {
        return (None, None);
    }
    // The floors keep a zero success probability or efficiency from producing infinite airtime;
    // such a link reports a tiny goodput rather than an unavailable one.
    let success = f64::from(edge.success_probability).clamp(1e-6, 1.0);
    let attempts = 1.0 / success;
    let efficiency = f64::from(edge.protocol_efficiency).clamp(1e-3, 1.0);

    let transmit_seconds = packet.total_transmitted_bits() / edge.phy_rate_bps;
    let expected_airtime =
        attempts * (transmit_seconds + packet.fixed_overhead_seconds()) / efficiency;
    if expected_airtime <= 0.0 {
        return (None, None);
    }
    (
        Some(expected_airtime),
        Some(packet.payload_bits() / expected_airtime),
    )
}

/// Mean transmissions per delivered frame (geometric retries), using the same success floor as
/// [`link_airtime_and_goodput`].
fn expected_attempts(edge: &AnalysisEdge) -> f64 {
    1.0 / f64::from(edge.success_probability).clamp(1e-6, 1.0)
}

/// Two hops conflict when they cannot transmit at the same time.
///
/// Sharing an endpoint is the half-duplex case: one radio cannot transmit and
/// receive simultaneously. Sharing a named radio is the explicit case. Sharing
/// a channel — or having no channel plan at all, which is RidgeCast's current
/// state — is the conservative case: unknown channels are assumed to collide,
/// because assuming reuse would inflate the estimate.
fn hops_conflict(a: &AnalysisEdge, b: &AnalysisEdge) -> bool {
    #[cfg(test)]
    no_channel_tests::record_pair();
    if a.from == b.from || a.from == b.to || a.to == b.from || a.to == b.to {
        return true;
    }
    let shares_radio = |x: &Option<String>, y: &Option<String>| match (x, y) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    };
    if shares_radio(&a.radio_id_from, &b.radio_id_from)
        || shares_radio(&a.radio_id_from, &b.radio_id_to)
        || shares_radio(&a.radio_id_to, &b.radio_id_from)
        || shares_radio(&a.radio_id_to, &b.radio_id_to)
    {
        return true;
    }
    match (&a.channel_id, &b.channel_id) {
        (Some(a), Some(b)) => a == b,
        // No channel plan: assume they collide.
        _ => true,
    }
}

/// Capacity of a set of hops that must share one medium: their airtimes add, so
/// the reciprocals of their goodputs add. `None` if any hop's goodput is unknown or zero.
fn domain_capacity(hops: &[usize], goodputs: &[Option<f64>]) -> Option<f64> {
    let mut inverse_sum = 0.0;
    for &hop in hops {
        let goodput = goodputs[hop]?;
        if goodput <= 0.0 {
            return None;
        }
        inverse_sum += 1.0 / goodput;
    }
    if inverse_sum > 0.0 {
        Some(1.0 / inverse_sum)
    } else {
        None
    }
}

/// Closed neighborhoods in the conflict graph, minus any that are a strict
/// subset of another. Polynomial, deterministic, and never optimistic relative
/// to the true maximal cliques (a neighborhood is a superset of any clique in it,
/// so its capacity can only be lower).
fn contention_domains(conflicts: &[Vec<bool>]) -> Vec<Vec<usize>> {
    let hop_count = conflicts.len();
    let mut domains: Vec<Vec<usize>> = (0..hop_count)
        .map(|hop| {
            let mut domain = vec![hop];
            domain.extend((0..hop_count).filter(|&other| other != hop && conflicts[hop][other]));
            domain.sort_unstable();
            domain
        })
        .collect();

    domains.sort();
    domains.dedup();
    let all = domains.clone();
    domains.retain(|domain| {
        !all.iter()
            .any(|other| other.len() > domain.len() && domain.iter().all(|hop| other.contains(hop)))
    });
    domains
}

/// Bron-Kerbosch with pivoting, bounded by time and by a cancellation token.
///
/// Returns `None` if the budget ran out (or the token fired), in which case the caller keeps the
/// approximation rather than reporting a partial enumeration as exact. `conflicts` must be
/// symmetric with a false diagonal. The deadline is polled on every recursive call.
fn maximal_cliques_bounded(
    conflicts: &[Vec<bool>],
    deadline: Instant,
    cancel: &CancellationToken,
) -> Option<Vec<Vec<usize>>> {
    let hop_count = conflicts.len();
    let mut cliques = Vec::new();
    let mut current = Vec::new();
    let candidates: Vec<usize> = (0..hop_count).collect();

    fn expand(
        conflicts: &[Vec<bool>],
        current: &mut Vec<usize>,
        candidates: Vec<usize>,
        excluded: Vec<usize>,
        cliques: &mut Vec<Vec<usize>>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> bool {
        if Instant::now() >= deadline || cancel.is_canceled() {
            return false;
        }
        if candidates.is_empty() && excluded.is_empty() {
            let mut clique = current.clone();
            clique.sort_unstable();
            cliques.push(clique);
            return true;
        }

        // Pivot on the vertex covering the most candidates, which is what keeps
        // the recursion from exploring every subset of a dense neighborhood.
        let pivot = candidates
            .iter()
            .chain(excluded.iter())
            .copied()
            .max_by_key(|&p| candidates.iter().filter(|&&c| conflicts[p][c]).count());

        // Bron-Kerbosch visits `P \ N(pivot)`, which includes the pivot itself:
        // the diagonal of `conflicts` is false, so this filter keeps it. Dropping
        // the pivot here would leave a clique that is adjacent to everything
        // unreported, and a complete conflict graph would yield no cliques at all.
        let to_visit: Vec<usize> = match pivot {
            Some(p) => candidates
                .iter()
                .copied()
                .filter(|&c| !conflicts[p][c])
                .collect(),
            None => candidates.clone(),
        };

        let mut candidates = candidates;
        let mut excluded = excluded;
        for vertex in to_visit {
            let next_candidates: Vec<usize> = candidates
                .iter()
                .copied()
                .filter(|&c| c != vertex && conflicts[vertex][c])
                .collect();
            let next_excluded: Vec<usize> = excluded
                .iter()
                .copied()
                .filter(|&e| conflicts[vertex][e])
                .collect();

            current.push(vertex);
            let completed = expand(
                conflicts,
                current,
                next_candidates,
                next_excluded,
                cliques,
                deadline,
                cancel,
            );
            current.pop();
            if !completed {
                return false;
            }

            candidates.retain(|&c| c != vertex);
            excluded.push(vertex);
        }
        true
    }

    let completed = expand(
        conflicts,
        &mut current,
        candidates,
        Vec::new(),
        &mut cliques,
        deadline,
        cancel,
    );
    completed.then_some(cliques)
}

/// Estimates throughput over an ordered list of route edges.
///
/// `O(H)` without a channel plan in nonexact mode; otherwise `O(H²)` to build
/// the conflict graph, with additional bounded enumeration in exact mode. Never
/// parallelized: one route is far too small, and the exact mode's recursion is
/// bounded rather than distributed.
///
/// `route_edges` are snapshot edge indices in route order; indices outside the snapshot are
/// skipped silently. An empty route, or one with an unavailable PHY rate, yields `None`
/// estimates plus warnings rather than zeros. Exact mode failures (too many hops, timeout, or
/// cancellation) keep the approximate domains and set `timed_out`.
pub fn estimate_route_throughput(
    snapshot: &NetworkSnapshot,
    route_edges: &[EdgeIx],
    request: &ThroughputRequest,
    cancel: &CancellationToken,
) -> ThroughputResult {
    let mut warnings = vec![AnalysisWarning::ThroughputIsEstimate];

    let edges: Vec<&AnalysisEdge> = route_edges
        .iter()
        .filter_map(|&ix| snapshot.edges.get(ix as usize))
        .collect();

    if edges.is_empty() {
        return ThroughputResult {
            model: request.model,
            estimated_bps: None,
            bottleneck_bps: None,
            serial_bps: None,
            interference_aware_bps: None,
            limiting_edge: None,
            limiting_domain: Vec::new(),
            per_hop: Vec::new(),
            timed_out: false,
            warnings,
        };
    }

    let mut goodputs: Vec<Option<f64>> = Vec::with_capacity(edges.len());
    let mut per_hop = Vec::with_capacity(edges.len());
    let mut missing_rate = 0usize;

    for edge in &edges {
        let (airtime, goodput) = link_airtime_and_goodput(edge, &request.packet);
        if goodput.is_none() {
            missing_rate += 1;
        }
        goodputs.push(goodput);
        per_hop.push(HopAirtime {
            edge: edge.ix,
            from: edge.from,
            to: edge.to,
            goodput_bps: goodput,
            expected_airtime_seconds: airtime,
            expected_attempts: expected_attempts(edge),
        });
        if edge.channel_id.is_none() {
            push_unique(&mut warnings, AnalysisWarning::ChannelPlanMissing);
        }
        if edge.radio_id_from.is_none() || edge.radio_id_to.is_none() {
            push_unique(&mut warnings, AnalysisWarning::InterferenceModelMissing);
        }
    }
    if missing_rate > 0 {
        warnings.push(AnalysisWarning::PhyRateMissing {
            edges: missing_rate,
        });
    }

    // Model 1: the slowest hop, ignoring contention entirely.
    let mut bottleneck_bps: Option<f64> = None;
    let mut limiting_edge = None;
    if goodputs.iter().all(Option::is_some) {
        for (index, goodput) in goodputs.iter().enumerate() {
            let goodput = goodput.expect("checked above");
            if bottleneck_bps.is_none_or(|best| goodput < best) {
                bottleneck_bps = Some(goodput);
                limiting_edge = Some(edges[index].ix);
            }
        }
    }

    // Model 2: every hop shares one medium.
    let all_hops: Vec<usize> = (0..edges.len()).collect();
    let serial_bps = domain_capacity(&all_hops, &goodputs);

    // Model 3: only conflicting hops share a medium.
    let mut timed_out = false;
    let domains = if !request.exact_contention && edges.iter().all(|edge| edge.channel_id.is_none())
    {
        // Every pair conflicts under the conservative unknown-channel rule.
        // Its only domain is all hops, in the same ascending summation order.
        // Exact mode retains its existing cancellation, timeout and hop limits.
        vec![all_hops]
    } else {
        let mut conflicts = vec![vec![false; edges.len()]; edges.len()];
        for a in 0..edges.len() {
            for b in (a + 1)..edges.len() {
                let clash = hops_conflict(edges[a], edges[b]);
                conflicts[a][b] = clash;
                conflicts[b][a] = clash;
            }
        }
        let mut domains = contention_domains(&conflicts);
        if request.exact_contention {
            if edges.len() > request.exact_hop_limit {
                timed_out = true;
                warnings.push(AnalysisWarning::ExactModeAborted {
                    reason: format!(
                        "route has {} hops, above the exact-mode limit of {}",
                        edges.len(),
                        request.exact_hop_limit
                    ),
                });
            } else {
                match maximal_cliques_bounded(
                    &conflicts,
                    Instant::now() + request.exact_timeout,
                    cancel,
                ) {
                    Some(cliques) if !cliques.is_empty() => domains = cliques,
                    // `None` also means the token fired. `timed_out` stays set either way,
                    // because it means "exact did not finish"; the warning says which.
                    _ => {
                        timed_out = true;
                        let reason = if cancel.is_canceled() {
                            "maximal-clique enumeration was cancelled"
                        } else {
                            "maximal-clique enumeration exceeded its time budget"
                        };
                        warnings.push(AnalysisWarning::ExactModeAborted {
                            reason: reason.to_string(),
                        });
                    }
                }
            }
        }
        domains
    };

    let mut interference_aware_bps: Option<f64> = None;
    let mut limiting_domain = Vec::new();
    for domain in &domains {
        let Some(capacity) = domain_capacity(domain, &goodputs) else {
            interference_aware_bps = None;
            limiting_domain.clear();
            break;
        };
        if interference_aware_bps.is_none_or(|best| capacity < best) {
            interference_aware_bps = Some(capacity);
            limiting_domain = domain.iter().map(|&hop| edges[hop].ix).collect();
        }
    }

    let estimated_bps = match request.model {
        ThroughputModel::BottleneckUpperBound => bottleneck_bps,
        ThroughputModel::SerialSharedAirtime => serial_bps,
        ThroughputModel::InterferenceAware => interference_aware_bps,
    };

    ThroughputResult {
        model: request.model,
        estimated_bps,
        bottleneck_bps,
        serial_bps,
        interference_aware_bps,
        limiting_edge,
        limiting_domain,
        per_hop,
        timed_out,
        warnings,
    }
}

#[cfg(test)]
#[path = "throughput_no_channel_tests.rs"]
mod no_channel_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::fixtures::SnapshotBuilder;
    use std::sync::Arc;

    /// A snapshot whose route edges carry explicit radio and channel identity,
    /// which the topology fixtures deliberately leave unset.
    fn route_snapshot(hops: usize, rate_bps: f64) -> (NetworkSnapshot, Vec<EdgeIx>) {
        let path: Vec<NodeIx> = (0..=hops as NodeIx).collect();
        let mut builder = SnapshotBuilder::with_nodes(hops + 1);
        for pair in path.windows(2) {
            builder = builder.directed(pair[0], pair[1], 20.0);
        }
        let mut snapshot = builder.build();

        let mut edges: Vec<AnalysisEdge> = snapshot.edges.to_vec();
        for edge in edges.iter_mut() {
            edge.phy_rate_bps = rate_bps;
            edge.channel_id = Some("ch1".to_string());
            edge.radio_id_from = Some(format!("radio{}", edge.from));
            edge.radio_id_to = Some(format!("radio{}", edge.to));
        }
        let route: Vec<EdgeIx> = edges.iter().map(|e| e.ix).collect();
        snapshot.edges = Arc::from(edges);
        (snapshot, route)
    }

    fn packet() -> PacketProfile {
        // Strip the fixed overheads so the arithmetic in these tests is about
        // the models rather than about framing constants.
        PacketProfile {
            payload_bytes: 1000,
            overhead_bytes: 0,
            preamble_seconds: 0.0,
            ack_airtime_seconds: 0.0,
            interframe_seconds: 0.0,
            expected_contention_seconds: 0.0,
        }
    }

    fn request(model: ThroughputModel) -> ThroughputRequest {
        ThroughputRequest {
            model,
            packet: packet(),
            ..ThroughputRequest::default()
        }
    }

    #[test]
    fn a_single_hop_delivers_close_to_its_phy_rate() {
        let (snapshot, route) = route_snapshot(1, 1_000_000.0);
        let result = estimate_route_throughput(
            &snapshot,
            &route,
            &request(ThroughputModel::BottleneckUpperBound),
            &CancellationToken::default(),
        );
        assert!((result.estimated_bps.unwrap() - 1_000_000.0).abs() < 1.0);
        // With one hop there is nothing to contend with, so all three agree.
        assert!((result.serial_bps.unwrap() - 1_000_000.0).abs() < 1.0);
        assert!((result.interference_aware_bps.unwrap() - 1_000_000.0).abs() < 1.0);
    }

    #[test]
    fn an_equal_rate_serial_path_delivers_about_rate_over_hops() {
        for hops in [2usize, 3, 5] {
            let (snapshot, route) = route_snapshot(hops, 1_000_000.0);
            let result = estimate_route_throughput(
                &snapshot,
                &route,
                &request(ThroughputModel::SerialSharedAirtime),
                &CancellationToken::default(),
            );
            let expected = 1_000_000.0 / hops as f64;
            assert!(
                (result.estimated_bps.unwrap() - expected).abs() < 1.0,
                "{hops} hops"
            );
            // The optimistic bound stays at the single-link rate.
            assert!((result.bottleneck_bps.unwrap() - 1_000_000.0).abs() < 1.0);
        }
    }

    #[test]
    fn retransmissions_reduce_goodput_in_proportion_to_attempts() {
        let (mut snapshot, route) = route_snapshot(1, 1_000_000.0);
        let mut edges = snapshot.edges.to_vec();
        edges[0].success_probability = 0.5;
        snapshot.edges = Arc::from(edges);

        let result = estimate_route_throughput(
            &snapshot,
            &route,
            &request(ThroughputModel::BottleneckUpperBound),
            &CancellationToken::default(),
        );
        assert!((result.estimated_bps.unwrap() - 500_000.0).abs() < 1.0);
        assert!((result.per_hop[0].expected_attempts - 2.0).abs() < 1e-9);
    }

    #[test]
    fn hops_on_different_channels_and_radios_may_reuse_airtime() {
        // A 4-hop chain on four separate channels. Adjacent hops still share a
        // relay radio and cannot run at once, so the tightest domain is three
        // hops rather than four: channel diversity helps, half duplex still binds.
        let (mut snapshot, route) = route_snapshot(4, 1_000_000.0);
        let mut edges = snapshot.edges.to_vec();
        for (index, edge) in edges.iter_mut().enumerate() {
            edge.channel_id = Some(format!("ch{index}"));
        }
        snapshot.edges = Arc::from(edges);

        let result = estimate_route_throughput(
            &snapshot,
            &route,
            &request(ThroughputModel::InterferenceAware),
            &CancellationToken::default(),
        );
        let interference = result.interference_aware_bps.unwrap();
        let serial = result.serial_bps.unwrap();
        assert!(
            interference > serial,
            "channel reuse should beat one shared medium: {interference} vs {serial}"
        );
        assert!((interference - 1_000_000.0 / 3.0).abs() < 1.0);
        assert!(interference <= result.bottleneck_bps.unwrap() + 1.0);
        assert_eq!(result.limiting_domain.len(), 3);
    }

    #[test]
    fn the_default_approximation_is_never_optimiztic_against_exact_cliques() {
        // Alternating channels on a 4-hop chain. Closed neighborhoods collapse
        // to one four-hop domain, while the true maximal cliques are three hops
        // wide. The approximation is allowed to be pessimistic; it must not be
        // the other way around.
        let (mut snapshot, route) = route_snapshot(4, 1_000_000.0);
        let mut edges = snapshot.edges.to_vec();
        for (index, edge) in edges.iter_mut().enumerate() {
            edge.channel_id = Some(if index % 2 == 0 { "ch1" } else { "ch2" }.to_string());
        }
        snapshot.edges = Arc::from(edges);

        let approximate = estimate_route_throughput(
            &snapshot,
            &route,
            &request(ThroughputModel::InterferenceAware),
            &CancellationToken::default(),
        );
        let exact = estimate_route_throughput(
            &snapshot,
            &route,
            &ThroughputRequest {
                packet: packet(),
                exact_contention: true,
                exact_timeout: Duration::from_secs(5),
                ..ThroughputRequest::default()
            },
            &CancellationToken::default(),
        );

        assert!(!exact.timed_out);
        let approximate = approximate.interference_aware_bps.unwrap();
        let exact = exact.interference_aware_bps.unwrap();
        assert!(
            approximate <= exact + 1.0,
            "approximation {approximate} must not exceed exact {exact}"
        );
        assert!((approximate - 250_000.0).abs() < 1.0);
        assert!((exact - 1_000_000.0 / 3.0).abs() < 1.0);
    }

    #[test]
    fn hops_sharing_an_endpoint_always_conflict_even_on_separate_channels() {
        let (mut snapshot, route) = route_snapshot(2, 1_000_000.0);
        let mut edges = snapshot.edges.to_vec();
        edges[0].channel_id = Some("ch1".to_string());
        edges[1].channel_id = Some("ch2".to_string());
        snapshot.edges = Arc::from(edges);

        let result = estimate_route_throughput(
            &snapshot,
            &route,
            &request(ThroughputModel::InterferenceAware),
            &CancellationToken::default(),
        );
        // Both hops touch the middle node, so its radio cannot do both at once.
        assert!((result.interference_aware_bps.unwrap() - 500_000.0).abs() < 1.0);
        assert_eq!(result.limiting_domain.len(), 2);
    }

    #[test]
    fn a_missing_phy_rate_reports_not_available_rather_than_zero() {
        let (snapshot, route) = route_snapshot(2, 0.0);
        let result = estimate_route_throughput(
            &snapshot,
            &route,
            &request(ThroughputModel::SerialSharedAirtime),
            &CancellationToken::default(),
        );
        assert_eq!(result.estimated_bps, None);
        assert_eq!(result.bottleneck_bps, None);
        assert_eq!(result.interference_aware_bps, None);
        assert!(result.per_hop.iter().all(|hop| hop.goodput_bps.is_none()));
        assert!(
            result
                .warnings
                .contains(&AnalysisWarning::PhyRateMissing { edges: 2 })
        );
    }

    #[test]
    fn every_result_declares_that_it_is_an_estimate() {
        let (snapshot, route) = route_snapshot(3, 1_000_000.0);
        let result = estimate_route_throughput(
            &snapshot,
            &route,
            &request(ThroughputModel::InterferenceAware),
            &CancellationToken::default(),
        );
        assert!(
            result
                .warnings
                .contains(&AnalysisWarning::ThroughputIsEstimate)
        );
    }

    #[test]
    fn exact_mode_refuses_routes_longer_than_its_hop_limit() {
        let (snapshot, route) = route_snapshot(8, 1_000_000.0);
        let result = estimate_route_throughput(
            &snapshot,
            &route,
            &ThroughputRequest {
                packet: packet(),
                exact_contention: true,
                exact_hop_limit: 4,
                ..ThroughputRequest::default()
            },
            &CancellationToken::default(),
        );
        assert!(result.timed_out);
        // It still answers, using the polynomial approximation.
        assert!(result.interference_aware_bps.is_some());
        assert!(
            result
                .warnings
                .iter()
                .any(|w| matches!(w, AnalysisWarning::ExactModeAborted { .. }))
        );
    }

    #[test]
    fn exact_mode_honors_cancellation_and_still_returns_a_bound() {
        let (snapshot, route) = route_snapshot(6, 1_000_000.0);
        let cancel = CancellationToken::default();
        cancel.cancel();
        let result = estimate_route_throughput(
            &snapshot,
            &route,
            &ThroughputRequest {
                packet: packet(),
                exact_contention: true,
                ..ThroughputRequest::default()
            },
            &cancel,
        );
        assert!(result.timed_out);
        assert!(result.interference_aware_bps.is_some());
        assert!(result.warnings.iter().any(|warning| matches!(
            warning,
            AnalysisWarning::ExactModeAborted { reason } if reason.contains("cancelled")
        )));
    }

    #[test]
    fn exact_mode_agrees_with_the_approximation_on_a_serial_chain() {
        // Every hop conflicts with every other, so the only maximal clique is
        // the whole route and both methods must land on the serial estimate.
        let (snapshot, route) = route_snapshot(3, 1_000_000.0);
        let exact = estimate_route_throughput(
            &snapshot,
            &route,
            &ThroughputRequest {
                packet: packet(),
                exact_contention: true,
                exact_timeout: Duration::from_secs(5),
                ..ThroughputRequest::default()
            },
            &CancellationToken::default(),
        );
        assert!(!exact.timed_out);
        let expected = 1_000_000.0 / 3.0;
        assert!((exact.interference_aware_bps.unwrap() - expected).abs() < 1.0);
    }

    #[test]
    fn an_empty_route_produces_no_estimate_and_no_panic() {
        let (snapshot, _) = route_snapshot(2, 1_000_000.0);
        let result = estimate_route_throughput(
            &snapshot,
            &[],
            &request(ThroughputModel::InterferenceAware),
            &CancellationToken::default(),
        );
        assert_eq!(result.estimated_bps, None);
        assert!(result.per_hop.is_empty());
    }

    #[test]
    fn the_three_models_stay_ordered() {
        let (snapshot, route) = route_snapshot(4, 2_000_000.0);
        let result = estimate_route_throughput(
            &snapshot,
            &route,
            &request(ThroughputModel::InterferenceAware),
            &CancellationToken::default(),
        );
        let bottleneck = result.bottleneck_bps.unwrap();
        let interference = result.interference_aware_bps.unwrap();
        let serial = result.serial_bps.unwrap();
        assert!(serial <= interference + 1.0);
        assert!(interference <= bottleneck + 1.0);
    }
}

/// Checks the exact contention mode against exhaustive clique enumeration.
///
/// Bron-Kerbosch with pivoting is easy to get wrong in ways that only show on
/// particular graph shapes — the pivot bug that once made it return no cliques
/// at all on a complete graph passed every hand-written example. Comparing
/// against every subset is independent of the implementation.
#[cfg(test)]
mod clique_tests {
    use super::*;
    use std::collections::BTreeSet;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn random_conflicts(rng: &mut Rng, size: usize, density: u64) -> Vec<Vec<bool>> {
        // Draw the upper triangle, then mirror it: a conflict graph has to be
        // symmetric, and the diagonal has to stay clear or every hop would
        // conflict with itself.
        let upper: Vec<Vec<bool>> = (0..size)
            .map(|a| {
                (0..size)
                    .map(|b| b > a && rng.next() % 100 < density)
                    .collect()
            })
            .collect();
        (0..size)
            .map(|a| {
                (0..size)
                    .map(|b| a != b && upper[a.min(b)][a.max(b)])
                    .collect()
            })
            .collect()
    }

    /// Every maximal clique, by testing all subsets.
    fn brute_force_maximal_cliques(conflicts: &[Vec<bool>]) -> BTreeSet<Vec<usize>> {
        let size = conflicts.len();
        let mut cliques = BTreeSet::new();
        for mask in 0u32..(1u32 << size) {
            let members: Vec<usize> = (0..size).filter(|&i| mask & (1 << i) != 0).collect();
            if members.is_empty() {
                continue;
            }
            let is_clique = members
                .iter()
                .enumerate()
                .all(|(i, &a)| members[i + 1..].iter().all(|&b| conflicts[a][b]));
            if !is_clique {
                continue;
            }
            // Maximal means no outside vertex is adjacent to all members.
            let extendable = (0..size)
                .filter(|i| mask & (1 << i) == 0)
                .any(|outside| members.iter().all(|&m| conflicts[outside][m]));
            if !extendable {
                cliques.insert(members);
            }
        }
        cliques
    }

    #[test]
    fn exact_mode_finds_exactly_the_maximal_cliques() {
        let mut rng = Rng(0xC11C_0DE0_0000_0001);
        for density in [10u64, 35, 60, 90] {
            for case in 0..80 {
                let conflicts = random_conflicts(&mut rng, 7, density);
                let found = maximal_cliques_bounded(
                    &conflicts,
                    Instant::now() + Duration::from_secs(10),
                    &CancellationToken::default(),
                )
                .expect("a seven-vertex graph must finish inside ten seconds");

                let found: BTreeSet<Vec<usize>> = found.into_iter().collect();
                let expected = brute_force_maximal_cliques(&conflicts);
                assert_eq!(
                    found, expected,
                    "density {density}, case {case}: clique enumeration disagrees"
                );
            }
        }
    }

    #[test]
    fn a_complete_conflict_graph_yields_one_clique_of_everything() {
        // The shape the pivot bug used to fail on: every hop conflicts with
        // every other, so there is exactly one maximal clique.
        let size = 6;
        let mut conflicts = vec![vec![true; size]; size];
        for (i, row) in conflicts.iter_mut().enumerate() {
            row[i] = false;
        }
        let cliques = maximal_cliques_bounded(
            &conflicts,
            Instant::now() + Duration::from_secs(5),
            &CancellationToken::default(),
        )
        .unwrap();
        assert_eq!(cliques, vec![(0..size).collect::<Vec<_>>()]);
    }

    #[test]
    fn a_conflict_free_graph_yields_one_clique_per_hop() {
        let conflicts = vec![vec![false; 4]; 4];
        let cliques = maximal_cliques_bounded(
            &conflicts,
            Instant::now() + Duration::from_secs(5),
            &CancellationToken::default(),
        )
        .unwrap();
        let cliques: BTreeSet<Vec<usize>> = cliques.into_iter().collect();
        assert_eq!(
            cliques,
            BTreeSet::from([vec![0], vec![1], vec![2], vec![3]])
        );
    }

    /// The polynomial approximation may be pessimistic but must never claim
    /// more capacity than the exact contention domains allow.
    #[test]
    fn the_approximation_never_exceeds_the_exact_domains() {
        let mut rng = Rng(0xC11C_0DE0_0000_0002);
        for case in 0..200 {
            let conflicts = random_conflicts(&mut rng, 6, 45);
            let goodputs: Vec<Option<f64>> = (0..6).map(|_| Some(1_000_000.0)).collect();

            let approximate = contention_domains(&conflicts)
                .iter()
                .filter_map(|domain| domain_capacity(domain, &goodputs))
                .fold(f64::INFINITY, f64::min);
            let exact = maximal_cliques_bounded(
                &conflicts,
                Instant::now() + Duration::from_secs(10),
                &CancellationToken::default(),
            )
            .unwrap()
            .iter()
            .filter_map(|clique| domain_capacity(clique, &goodputs))
            .fold(f64::INFINITY, f64::min);

            assert!(
                approximate <= exact + 1e-6,
                "case {case}: approximation {approximate} exceeds exact {exact}"
            );
        }
    }
}
