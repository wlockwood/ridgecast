//! Service changes on one immutable, all-contributor study. Run on a worker.
//! Reuse only when removing sites cannot change propagation or pairwise links.

use super::{
    assumptions::ServiceObjective,
    coverage::DenseBitSet,
    evidence::{CoverageEvidence, CoverageNeed, ServiceDomain, validate_coverage},
    facilities::{FacilityIndex, FacilityStatus},
    jobs::{AnalysisError, CancellationToken},
    population_weights::PopulationWeights,
    readiness::ServiceStudy,
    service::ServiceTotals,
    service_policy::{ServicePolicy, graph_members},
    snapshot::NetworkSnapshot,
    sweep::ServiceDirection,
};
use crate::graph::models::{NodeId, NodeType};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, sync::Arc};

/// The link stamp comes from the same frozen mesh as the snapshot. A populated
/// legacy or merged graph alone cannot establish that all links were solved.
pub struct ComparisonInputs<'a> {
    pub(super) snapshot: NetworkSnapshot,
    pub(super) link_inputs: Option<String>,
    pub(super) link_receipt: Option<LinkReceipt>,
    /// Derive independently with LinkCache::network_inputs from the current
    /// resolved radios, sampled noise and solve settings on the worker.
    pub(super) expected_link_inputs: String,
    pub proposals: Vec<NodeId>,
    pub policy: ServicePolicy,
    pub coverage: CoverageEvidence<'a>,
    pub need: CoverageNeed,
    pub facilities: Option<FacilityIndex>,
}

mod links;
pub use links::{ComparisonLinks, ComparisonSources, LinkReceipt, LinkResources, check_threshold};

#[derive(Debug, Clone)]
pub struct ComparisonStudy {
    pub service: ServiceStudy,
    pub policy: ServicePolicy,
    pub proposals: Vec<NodeId>,
    pub link_digest: [u8; 32],
    pub link_receipt: Option<LinkReceipt>,
    pub grid_digest: [u8; 32],
    pub population_digest: Option<[u8; 32]>,
    pub facility_digest: Option<[u8; 32]>,
}

pub struct ComparisonBase<'a> {
    snapshot: NetworkSnapshot,
    domain: ServiceDomain<'a>,
    facilities: Option<FacilityIndex>,
    study: Arc<ComparisonStudy>,
    enabled: Vec<bool>,
    baseline: Scenario,
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct BuildOption {
    pub sites: Vec<NodeId>,
}

#[derive(Debug)]
pub struct ChangeMasks {
    pub gained: DenseBitSet,
    pub lost: DenseBitSet,
    /// Known served in both or known unserved in both.
    pub unchanged: DenseBitSet,
    pub indeterminate: DenseBitSet,
    pub remaining_gaps: DenseBitSet,
    pub local_footprint: DenseBitSet,
}

/// Counts are lower bounds when partial. Compare exact totals only, including
/// `exact_cells` and `exact_population`, before claiming a winner.
#[derive(Debug)]
pub struct OptionDelta {
    pub study: Arc<ComparisonStudy>,
    pub sites: Vec<NodeId>,
    pub reconnected: Vec<NodeId>,
    pub disconnected: Vec<NodeId>,
    pub masks: ChangeMasks,
    pub gain: ServiceTotals,
    pub loss: ServiceTotals,
    pub remaining_gaps: ServiceTotals,
    pub local_footprint: ServiceTotals,
    pub facilities: Option<Vec<FacilityStatus>>,
}

struct Scenario {
    connected: Vec<bool>,
    served: DenseBitSet,
    unknown: DenseBitSet,
}

impl<'a> ComparisonBase<'a> {
    pub fn new(
        inputs: ComparisonInputs<'a>,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        cancel.check()?;
        let ComparisonInputs {
            snapshot,
            link_inputs,
            link_receipt,
            expected_link_inputs,
            mut proposals,
            policy,
            coverage,
            need,
            mut facilities,
        } = inputs;
        let (stamp, link_receipt) = if policy.objective == ServiceObjective::Local {
            (String::new(), None)
        } else {
            let stamp = link_inputs
                .filter(|s| !s.trim().is_empty() && s == &expected_link_inputs)
                .ok_or_else(|| {
                    AnalysisError::MissingData(
                        "Solve links for the complete network before comparing scenarios.".into(),
                    )
                })?;
            let receipt = link_receipt.ok_or_else(|| {
                AnalysisError::MissingData("Full pair evidence required. Solve links again.".into())
            })?;
            check_threshold(
                receipt.retention_cutoff_db,
                policy.links.minimum_margin_db_tenths,
            )?;
            (stamp, Some(receipt))
        };
        let n = snapshot.nodes.len();
        if proposals.len() > n
            || snapshot.node_project_ids.len() != n
            || need.contributors != snapshot.node_project_ids
            || coverage.minimum_margin_db_tenths != policy.links.minimum_margin_db_tenths
        {
            return Err(AnalysisError::InvalidInput(
                "Comparison inputs do not match the full study".into(),
            ));
        }
        validate_coverage(&coverage, &need)
            .map_err(|issue| AnalysisError::MissingData(issue.message().into()))?;
        let domain = coverage.domain;
        let index = &domain.grid.index;
        PopulationWeights::validate_alignment(domain.grid.population.as_ref(), Some(index), n)?;
        let masks = policy.site_masks(&snapshot, index)?;
        let valid = |bits: &DenseBitSet| {
            let len = index.cell_count;
            bits.cell_count() == len
                && bits.words.len() == len.div_ceil(64)
                && (len.is_multiple_of(64)
                    || bits.words.last().is_some_and(|w| w >> (len % 64) == 0))
        };
        if domain.cells.len() != index.cell_count
            || domain.ids.len() != index.cell_count
            || index.evidence.as_ref().is_none_or(|e| {
                e.minimum_margin_db_tenths != policy.links.minimum_margin_db_tenths
                    || !Arc::ptr_eq(&e.tx, &domain.missing_tx)
                    || !Arc::ptr_eq(&e.rx, &domain.missing_rx)
            })
            || !domain
                .missing_tx
                .iter()
                .chain(&*domain.missing_rx)
                .all(valid)
            || !masks.iter().all(|mask| valid(mask))
        {
            return Err(AnalysisError::InvalidInput(
                "Comparison masks do not match the study grid".into(),
            ));
        }

        proposals.sort_unstable();
        let mut enabled: Vec<_> = snapshot
            .nodes
            .iter()
            .map(|node| node.enabled && !node.is_marker && node.node_type != NodeType::Marker)
            .collect();
        for &id in &proposals {
            let ix = snapshot
                .node_project_ids
                .binary_search(&id)
                .map_err(|_| AnalysisError::InvalidInput(format!("Unknown proposal {id}")))?;
            if !enabled[ix] {
                return Err(AnalysisError::InvalidInput(format!(
                    "Duplicate or inactive proposal {id}"
                )));
            }
            enabled[ix] = false;
        }
        if policy.objective == ServiceObjective::HubConnected
            && !policy.hubs.iter().any(|id| {
                snapshot
                    .node_project_ids
                    .binary_search(id)
                    .is_ok_and(|i| enabled[i])
            })
        {
            return Err(AnalysisError::MissingData(
                "Connected service needs an active baseline hub".into(),
            ));
        }
        let members = graph_members(&snapshot, &enabled, &policy)?;
        let baseline = scenario(&snapshot, &domain, &policy, members.connected, cancel)?;
        let service = ServiceStudy {
            schema: 2,
            direction: policy.direction,
            minimum_margin_db_tenths: policy.links.minimum_margin_db_tenths,
            contributors: Some(coverage.source.contributors),
            omitted_contributors: vec![],
            receipt: coverage.source.outcome.service,
            extent: Some(domain.extent),
            missing_directions: Some(domain.missing_directions),
        };
        let study = Arc::new(ComparisonStudy {
            service,
            link_receipt,
            link_digest: link_digest(&snapshot, &stamp, link_receipt, cancel)?,
            grid_digest: grid_digest(&domain, coverage.source.radius_m, cancel)?,
            population_digest: domain
                .grid
                .population
                .as_ref()
                .map(|w| w.digest(cancel))
                .transpose()?,
            facility_digest: facilities
                .as_ref()
                .map(|f| facility_digest(f, n, cancel))
                .transpose()?,
            policy,
            proposals,
        });
        // After validating and hashing every resolved site, restrict only RF
        // paths to repeaters. A graph attachment may end at any active radio.
        if let Some(index) = &mut facilities {
            let repeater = |ix: &super::snapshot::NodeIx| {
                snapshot.nodes[usize::from(*ix)].node_type == NodeType::Repeater
            };
            for facility in &mut index.facilities {
                cancel.check()?;
                if !facility.graph_attachment {
                    facility.serving_sites.retain(repeater);
                    facility.unknown_sites.retain(repeater);
                }
            }
        }
        cancel.check()?;
        Ok(Self {
            snapshot,
            domain,
            facilities,
            study,
            enabled,
            baseline,
        })
    }

    pub fn snapshot(&self) -> &NetworkSnapshot {
        &self.snapshot
    }
    pub fn domain(&self) -> &ServiceDomain<'a> {
        &self.domain
    }
    pub fn study(&self) -> &ComparisonStudy {
        &self.study
    }
    pub fn baseline_enabled(&self) -> &[bool] {
        &self.enabled
    }
    /// Reachable graph nodes, including terminals that cannot serve cells.
    pub fn baseline_connected(&self) -> &[bool] {
        &self.baseline.connected
    }
    pub fn baseline_served(&self) -> &DenseBitSet {
        &self.baseline.served
    }
}

fn scenario(
    snapshot: &NetworkSnapshot,
    domain: &ServiceDomain<'_>,
    policy: &ServicePolicy,
    connected: Vec<bool>,
    cancel: &CancellationToken,
) -> Result<Scenario, AnalysisError> {
    let index = &domain.grid.index;
    let masks = policy.site_masks(snapshot, index)?;
    let mut served = DenseBitSet::new(index.cell_count);
    let mut unknown = DenseBitSet::new(index.cell_count);
    for (i, &eligible) in connected.iter().enumerate() {
        if !eligible || snapshot.nodes[i].node_type != NodeType::Repeater {
            continue;
        }
        cancel.check()?;
        served.union_with(&masks[i]);
        if policy.direction != ServiceDirection::Uplink {
            unknown.union_with(&domain.missing_tx[i]);
        }
        if policy.direction != ServiceDirection::Downlink {
            unknown.union_with(&domain.missing_rx[i]);
        }
    }
    unknown.difference_with(&served);
    Ok(Scenario {
        connected,
        served,
        unknown,
    })
}

pub fn evaluate_option(
    base: &ComparisonBase<'_>,
    option: &BuildOption,
    cancel: &CancellationToken,
) -> Result<OptionDelta, AnalysisError> {
    cancel.check()?;
    if option.sites.len() > 2 {
        return Err(AnalysisError::InvalidInput(
            "Choose up to two proposals".into(),
        ));
    }
    let mut enabled = base.enabled.clone();
    for &id in &option.sites {
        let i = base
            .snapshot
            .node_project_ids
            .binary_search(&id)
            .map_err(|_| AnalysisError::InvalidInput(format!("Unknown site {id}")))?;
        if enabled[i] || base.study.proposals.binary_search(&id).is_err() {
            return Err(AnalysisError::InvalidInput(format!(
                "Duplicate or unproposed site {id}"
            )));
        }
        enabled[i] = true;
    }
    evaluate_membership(base, &enabled, cancel)
}

/// Use the same comparison for simultaneous removals. For additions call
/// `evaluate_option`, which checks the shortlist and kit count first.
pub(super) fn evaluate_membership(
    base: &ComparisonBase<'_>,
    enabled: &[bool],
    cancel: &CancellationToken,
) -> Result<OptionDelta, AnalysisError> {
    cancel.check()?;
    let before = &base.baseline;
    let policy = &base.study.policy;
    let domain = &base.domain;
    let members = graph_members(&base.snapshot, enabled, policy)?;
    let after = scenario(&base.snapshot, domain, policy, members.connected, cancel)?;
    let mut local = vec![false; enabled.len()];
    let mut reconnected = Vec::new();
    let mut disconnected = Vec::new();
    let mut sites = Vec::new();
    for (i, node) in base.snapshot.nodes.iter().enumerate() {
        if base.enabled[i] {
            if !before.connected[i] && after.connected[i] {
                reconnected.push(node.project_id);
            }
            if before.connected[i] && !after.connected[i] {
                disconnected.push(node.project_id);
            }
        } else if enabled[i] {
            sites.push(node.project_id);
            local[i] = node.enabled && !node.is_marker && node.node_type == NodeType::Repeater;
        }
    }
    // A proposal's own footprint is independent of its connection to a hub.
    let local = scenario(&base.snapshot, domain, policy, local, cancel)?;
    let before_gaps = gaps(before);
    let remaining_gaps = gaps(&after);
    let mut gained = after.served.clone();
    gained.intersect_with(&before_gaps);
    let mut lost = before.served.clone();
    lost.intersect_with(&remaining_gaps);
    let mut local_footprint = local.served.clone();
    local_footprint.intersect_with(&before_gaps);
    let mut local_unknown = before.unknown.clone();
    local_unknown.intersect_with(&local.served);
    local_unknown.union_with(&local.unknown);
    local_unknown.difference_with(&before.served);
    let mut indeterminate = before.unknown.clone();
    indeterminate.union_with(&after.unknown);
    let mut unchanged = full_set(indeterminate.cell_count());
    unchanged.difference_with(&indeterminate);
    unchanged.difference_with(&gained);
    unchanged.difference_with(&lost);

    let measure = |mask: &DenseBitSet, unknown: &DenseBitSet| {
        ServiceTotals::measure(
            &domain.grid.index,
            mask.count_ones(),
            mask.iter_set_bits(),
            unknown.count_ones() as usize,
            domain.grid.population.as_ref(),
            cancel,
        )
    };
    let mut gain = measure(&gained, &indeterminate)?;
    let mut loss = measure(&lost, &indeterminate)?;
    let mut gaps = measure(&remaining_gaps, &after.unknown)?;
    let footprint = measure(&local_footprint, &local_unknown)?;
    let facilities = if let Some(index) = &base.facilities {
        cancel.check()?;
        let rows = index.statuses(&before.connected, &after.connected);
        let (mut added, mut removed, mut unserved, mut uncertain, mut unknown_after) =
            (0, 0, 0, 0, 0);
        for row in &rows {
            match (row.baseline_served, row.surviving_served) {
                (Some(false), Some(true)) => added += 1,
                (Some(true), Some(false)) => removed += 1,
                (None, _) | (_, None) => uncertain += 1,
                _ => {}
            }
            unserved += usize::from(row.surviving_served == Some(false));
            unknown_after += usize::from(row.surviving_served.is_none());
        }
        gain.set_facilities(rows.len(), uncertain, added);
        loss.set_facilities(rows.len(), uncertain, removed);
        gaps.set_facilities(rows.len(), unknown_after, unserved);
        Some(rows)
    } else {
        None
    };
    cancel.check()?;
    Ok(OptionDelta {
        study: base.study.clone(),
        sites,
        reconnected,
        disconnected,
        masks: ChangeMasks {
            gained,
            lost,
            unchanged,
            indeterminate,
            remaining_gaps,
            local_footprint,
        },
        gain,
        loss,
        remaining_gaps: gaps,
        local_footprint: footprint,
        facilities,
    })
}

fn full_set(count: usize) -> DenseBitSet {
    let mut mask = DenseBitSet::new(count);
    mask.words.fill(u64::MAX);
    if let Some(last) = mask.words.last_mut() {
        *last >>= (64 - count % 64) % 64;
    }
    mask
}

fn gaps(state: &Scenario) -> DenseBitSet {
    let mut gaps = full_set(state.served.cell_count());
    gaps.difference_with(&state.served);
    gaps.difference_with(&state.unknown);
    gaps
}

// Hash the immutable data once on the worker, excluding labels and styles.
// The service receipt identifies the propagation inputs and source data.
fn link_digest(
    graph: &NetworkSnapshot,
    stamp: &str,
    receipt: Option<LinkReceipt>,
    cancel: &CancellationToken,
) -> Result<[u8; 32], AnalysisError> {
    let mut hash = Sha256::new();
    hash.update(Sha256::digest(stamp));
    if let Some(r) = receipt {
        hash.update(r.data_digest);
        hash.update(r.retention_cutoff_db.to_bits().to_le_bytes());
    }
    hash.update((graph.nodes.len() as u64).to_le_bytes());
    for node in graph.nodes.iter() {
        hash.update(node.project_id.to_le_bytes());
        hash.update([
            node.enabled as u8,
            node.is_marker as u8,
            match node.node_type {
                NodeType::Repeater => 0,
                NodeType::User => 1,
                NodeType::Marker => 2,
            },
        ]);
    }
    for (i, e) in graph.edges.iter().enumerate() {
        if i.is_multiple_of(4096) {
            cancel.check()?;
        }
        hash.update(e.from.to_le_bytes());
        hash.update(e.to.to_le_bytes());
        hash.update(e.rx_margin_db.to_le_bytes());
        hash.update(e.success_probability.to_le_bytes());
        hash.update(e.phy_rate_bps.to_le_bytes());
    }
    Ok(hash.finalize().into())
}

fn grid_digest(
    domain: &ServiceDomain<'_>,
    radius_m: f64,
    cancel: &CancellationToken,
) -> Result<[u8; 32], AnalysisError> {
    let mut hash = Sha256::new();
    hash.update(radius_m.to_le_bytes());
    for (i, (q, r)) in domain.ids.iter().enumerate() {
        if i.is_multiple_of(4096) {
            cancel.check()?;
        }
        hash.update(q.to_le_bytes());
        hash.update(r.to_le_bytes());
    }
    Ok(hash.finalize().into())
}

fn facility_digest(
    index: &FacilityIndex,
    nodes: usize,
    cancel: &CancellationToken,
) -> Result<[u8; 32], AnalysisError> {
    if index.facilities.len() > 10_000 {
        return Err(AnalysisError::InvalidInput(
            "Facility inventory exceeds 10000 entries".into(),
        ));
    }
    let mut ids = HashSet::new();
    let mut hash = Sha256::new();
    for f in &index.facilities {
        cancel.check()?;
        if f.id.trim().is_empty() || f.id.len() > 256 || !ids.insert(&f.id) {
            return Err(AnalysisError::InvalidInput(
                "Invalid or duplicate facility ID".into(),
            ));
        }
        hash.update((f.id.len() as u64).to_le_bytes());
        hash.update(&f.id);
        hash.update([
            f.graph_attachment as u8,
            f.unavailable_reason.is_some() as u8,
        ]);
        for sites in [&f.serving_sites, &f.unknown_sites] {
            hash.update((sites.len() as u64).to_le_bytes());
            for &ix in sites {
                if usize::from(ix) >= nodes {
                    return Err(AnalysisError::InvalidInput(
                        "Facility site outside study".into(),
                    ));
                }
                hash.update(ix.to_le_bytes());
            }
        }
    }
    Ok(hash.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::{
        fixtures::SnapshotBuilder, jobs::CancellationToken, population_weights::PopulationWeights,
        service_policy::ForwardingRule, sweep::ServiceDirection,
    };
    use crate::jobs::*;
    use std::sync::Arc;

    // Cell IDs are one-based. The hub, both town relays, hill, two bridges
    // and hub duplicate occupy project IDs 0..=6 respectively.
    fn cells() -> Vec<HexCell> {
        let nodes: Arc<[_]> = (0..7)
            .map(|id| CoverageNodeSummary {
                id,
                name: id.to_string(),
            })
            .collect();
        (1..=17)
            .map(|q| {
                let passes = [
                    q <= 3,
                    (3..=7).contains(&q),
                    (6..=9).contains(&q),
                    q >= 10,
                    q == 2 || q == 4,
                    q == 2 || q == 4,
                    q <= 3,
                ];
                HexCell {
                    polygon: crate::engine::site_finder::hex_cell_polygon(q, 0, 100.).to_vec(),
                    color_rgba: (0, 0, 0, 255),
                    snr_db: 10.,
                    unavailable_offline: false,
                    best_unit: Some(BestUnitCoverage {
                        nodes: nodes.clone(),
                        winner_index: 0,
                        margins: vec![],
                        directional_margins: passes
                            .into_iter()
                            .enumerate()
                            .map(|(i, ok)| {
                                let m = Some(if ok { 10. } else { -10. });
                                CoverageNodeDirectionalMargins {
                                    node_index: i as _,
                                    tx_margin_db: m,
                                    rx_margin_db: m,
                                }
                            })
                            .collect(),
                    }),
                }
            })
            .collect()
    }

    fn inputs(cells: &[HexCell]) -> ComparisonInputs<'_> {
        let snapshot = SnapshotBuilder::with_nodes(7)
            .backbone(0)
            .chain_through(&[0, 4, 1, 2])
            .chain_through(&[0, 5, 1])
            .mutual(0, 6)
            .build();
        let mut input = crate::analysis::fixtures::comparison_inputs(snapshot, cells, vec![1, 2]);
        input.proposals = vec![3, 4, 5, 6];
        input
    }

    fn run(base: &ComparisonBase<'_>, sites: &[u32]) -> OptionDelta {
        evaluate_option(
            base,
            &BuildOption {
                sites: sites.to_vec(),
            },
            &CancellationToken::new(),
        )
        .unwrap()
    }

    #[test]
    fn connected_service_bridge() {
        let cells = cells();
        let base = ComparisonBase::new(inputs(&cells), &CancellationToken::new()).unwrap();
        let current = run(&base, &[]);
        let hill = run(&base, &[3]);
        let bridge = run(&base, &[4]);
        let pair = run(&base, &[4, 5]);
        let hill_gain = hill.gain.exact_cells().unwrap();
        let bridge_gain = bridge.gain.exact_cells().unwrap();
        let redundant_pair_gain = pair.gain.exact_cells().unwrap();
        assert_eq!((hill_gain, bridge_gain, redundant_pair_gain), (0, 6, 6));
        assert_eq!(current.remaining_gaps.exact_cells(), Some(14));
        assert_eq!(hill.local_footprint.exact_cells(), Some(8));
        assert_eq!(bridge.local_footprint.exact_cells(), Some(1));
        assert_eq!(pair.local_footprint.exact_cells(), Some(1));
        assert_eq!(bridge.reconnected, [1, 2]);
        assert_eq!(bridge.gain.facilities_affected, Some(1));
        assert_eq!(pair.gain.exact_population(), Some(6.));
        assert_eq!(bridge.loss.exact_cells(), Some(0));
        assert_eq!(bridge.masks.unchanged.count_ones(), 11);
        assert_eq!(run(&base, &[6]).gain.exact_cells(), Some(0));
    }

    #[test]
    fn connected_service_bridge_offline_retains_a_known_direction() {
        let mut cells = cells();
        cells[3].unavailable_offline = true;
        for p in &mut cells[3].best_unit.as_mut().unwrap().directional_margins {
            p.rx_margin_db = None;
        }
        let mut input = inputs(&cells);
        input.policy.direction = ServiceDirection::Downlink;
        let base = ComparisonBase::new(input, &CancellationToken::new()).unwrap();
        assert_eq!(run(&base, &[4]).gain.exact_cells(), Some(6));
        let mut input = inputs(&cells);
        input.policy.direction = ServiceDirection::Uplink;
        let base = ComparisonBase::new(input, &CancellationToken::new()).unwrap();
        assert!(run(&base, &[4]).masks.indeterminate.get_bit(3));
    }

    #[test]
    fn connected_service_bridge_user_hub_and_explicit_user_transit() {
        let cells = cells();
        let cancel = CancellationToken::new();
        let graph = |forwarding| {
            let mut input = inputs(&cells);
            input.policy.forwarding = forwarding;
            let nodes = Arc::make_mut(&mut input.snapshot.nodes);
            nodes[0].node_type = NodeType::User;
            nodes[4].node_type = NodeType::User;
            ComparisonBase::new(input, &cancel).unwrap()
        };
        let mesh = graph(ForwardingRule::Mesh);
        assert!(mesh.baseline_served().is_empty());
        assert_eq!(run(&mesh, &[4]).gain.exact_cells(), Some(0));
        let relay = graph(ForwardingRule::AllRadios);
        let delta = run(&relay, &[4]);
        assert_eq!(delta.gain.exact_cells(), Some(7));
        assert_eq!(delta.local_footprint.exact_cells(), Some(0));
        assert!(!delta.masks.gained.get_bit(1));
    }

    #[test]
    fn connected_service_bridge_rejects_a_stale_nonempty_stamp() {
        let cells = cells();
        let mut input = inputs(&cells);
        input.link_inputs = Some("stale".into());
        assert!(!input.snapshot.edges.is_empty());
        assert!(ComparisonBase::new(input, &CancellationToken::new()).is_err());
    }

    #[test]
    fn connected_service_bridge_graph_attachments_include_user_endpoints() {
        use crate::analysis::facilities::{Facility, FacilityServiceMode, resolve_inventory};
        use crate::graph::routing::MeshNetwork;
        let cells = cells();
        let cancel = CancellationToken::new();
        let mut input = inputs(&cells);
        let nodes = Arc::make_mut(&mut input.snapshot.nodes);
        nodes[0].node_type = NodeType::User;
        nodes[2].node_type = NodeType::User;
        let mut mesh = MeshNetwork::new();
        let attached = |id: &str, node_id| Facility {
            id: id.into(),
            name: id.into(),
            lat: 0.,
            lon: 0.,
            service: FacilityServiceMode::GraphNode { node_id },
        };
        mesh.config.facilities = Some(vec![attached("hub", 0), attached("town", 2)].into());
        let mut index =
            resolve_inventory(&mesh, &input.snapshot, 0., &cancel, |_, _| unreachable!())
                .unwrap()
                .unwrap();
        let mut rf = input.facilities.take().unwrap().facilities.pop().unwrap();
        rf.serving_sites = vec![0, 2];
        index.facilities.push(rf);
        input.facilities = Some(index);
        let base = ComparisonBase::new(input, &cancel).unwrap();
        let delta = run(&base, &[4]);
        let rows = delta.facilities.unwrap();
        assert_eq!(
            (rows[0].baseline_served, rows[0].surviving_served),
            (Some(true), Some(true))
        );
        assert_eq!(
            (rows[1].baseline_served, rows[1].surviving_served),
            (Some(false), Some(true))
        );
        assert_eq!(
            (rows[2].baseline_served, rows[2].surviving_served),
            (Some(false), Some(false))
        );
        assert_eq!(delta.gain.facilities_affected, Some(1));
        assert_eq!(delta.remaining_gaps.facilities_affected, Some(1));
        assert!(base.baseline_served().is_empty());
        assert!(!delta.masks.gained.get_bit(8));
    }

    #[test]
    fn connected_service_bridge_rejects_stale_links_and_incompatible_studies() {
        let cells = cells();
        let cancel = CancellationToken::new();
        let mut merged = inputs(&cells);
        merged.link_inputs = None;
        assert!(!merged.snapshot.edges.is_empty());
        assert!(ComparisonBase::new(merged, &cancel).is_err());
        let mut subset = inputs(&cells);
        subset.coverage.source.contributors = Arc::from([0, 1, 2, 3, 4]);
        assert!(ComparisonBase::new(subset, &cancel).is_err());
        let mut changed = inputs(&cells);
        changed.need.input_digest[0] += 1;
        assert!(ComparisonBase::new(changed, &cancel).is_err());
        let mut duplicate = inputs(&cells);
        let f = &mut duplicate.facilities.as_mut().unwrap().facilities;
        f.push(f[0].clone());
        assert!(ComparisonBase::new(duplicate, &cancel).is_err());
        let base = ComparisonBase::new(inputs(&cells), &cancel).unwrap();
        for sites in [vec![0], vec![99], vec![4, 4], vec![3, 4, 5]] {
            assert!(evaluate_option(&base, &BuildOption { sites }, &cancel).is_err());
        }
        cancel.cancel();
        assert!(matches!(
            evaluate_option(&base, &BuildOption::default(), &cancel),
            Err(AnalysisError::Canceled)
        ));
    }

    #[test]
    fn connected_service_bridge_local_and_loss_use_deduplicated_weights() {
        let cells = cells();
        let cancel = CancellationToken::new();
        let mut input = inputs(&cells);
        input.policy.hubs.clear();
        input.policy.objective = ServiceObjective::Local;
        let base = ComparisonBase::new(input, &cancel).unwrap();
        assert_eq!(run(&base, &[3]).gain.exact_population(), Some(8.));
        let lost = evaluate_membership(
            &base,
            &[true, false, false, false, false, false, false],
            &cancel,
        )
        .unwrap();
        assert_eq!(lost.disconnected, [1, 2]);
        assert_eq!(lost.loss.exact_population(), Some(6.));
        assert_eq!(lost.loss.facilities_affected, Some(1));
        assert_eq!(lost.remaining_gaps.facilities_affected, Some(1));
        let mut input = inputs(&cells);
        let mut weights = vec![Some(0.); 17];
        weights[3] = None;
        weights[4] = Some(3.);
        input.coverage.domain.grid.population = Some(PopulationWeights::fixture(weights));
        let base = ComparisonBase::new(input, &cancel).unwrap();
        let delta = run(&base, &[4]);
        assert_eq!(delta.gain.known_population, Some(3.));
        assert_eq!(delta.gain.population_missing_cells, Some(1));
        assert_eq!(delta.gain.exact_population(), None);
    }

    #[test]
    fn connected_service_bridge_omissions_leave_gaps_and_loss_unresolved() {
        let mut cells = cells();
        // One missing TX path in the option and no positive service.
        cells[9].best_unit.as_mut().unwrap().directional_margins[4].tx_margin_db = None;
        // An unavailable path overlapping a positive on the same cell.
        cells[4].best_unit.as_mut().unwrap().directional_margins[4].tx_margin_db = None;
        let mut input = inputs(&cells);
        input.facilities = None;
        input.coverage.domain.grid.population = None;
        let base = ComparisonBase::new(input, &CancellationToken::new()).unwrap();
        let delta = run(&base, &[4]);
        assert_eq!(delta.gain.missing_directions, Some(2));
        assert_eq!(delta.gain.affected_cells, Some(6));
        assert!(delta.masks.gained.get_bit(4));
        assert!(delta.masks.indeterminate.get_bit(9));
        assert_eq!(delta.loss.unknown_cells, Some(1));
        assert_eq!(delta.remaining_gaps.affected_cells, Some(7));
        assert_eq!(delta.remaining_gaps.exact_cells(), None);
        assert_eq!(delta.gain.known_population, None);
        assert_eq!(delta.gain.facilities_affected, None);
        assert!(delta.facilities.is_none());

        let mut input = inputs(&cells);
        input.proposals.retain(|&id| id != 4);
        // Removing relay 1 cuts off both town relays. The bridge's
        // unknown TX path prevents claiming cell 5 as a proven loss.
        let base = ComparisonBase::new(input, &CancellationToken::new()).unwrap();
        let mut enabled = base.baseline_enabled().to_vec();
        enabled[1] = false;
        let delta = evaluate_membership(&base, &enabled, &CancellationToken::new()).unwrap();
        assert!(delta.masks.indeterminate.get_bit(4));
        assert_eq!(delta.loss.affected_cells, Some(4));
        assert_eq!(delta.loss.exact_cells(), None);
        assert_eq!(delta.loss.facilities_affected, Some(1));
    }

    #[test]
    fn connected_service_bridge_missing_baseline_is_not_proven_gain() {
        let mut cells = cells();
        cells[3].best_unit.as_mut().unwrap().directional_margins[0].rx_margin_db = None;
        let mut input = inputs(&cells);
        input.facilities.as_mut().unwrap().facilities[0].unknown_sites = vec![0];
        let base = ComparisonBase::new(input, &CancellationToken::new()).unwrap();
        let delta = run(&base, &[4]);
        assert_eq!(delta.gain.affected_cells, Some(5));
        assert_eq!(delta.gain.exact_cells(), None);
        assert_eq!(delta.gain.known_population, Some(5.));
        assert_eq!(delta.gain.facilities_affected, None);
        assert_eq!(delta.gain.facilities_unknown, Some(1));
        assert!(delta.masks.indeterminate.get_bit(3));
        assert_eq!(delta.remaining_gaps.exact_cells(), Some(8));
        let mut input = inputs(&cells);
        input.policy.direction = ServiceDirection::Downlink;
        let base = ComparisonBase::new(input, &CancellationToken::new()).unwrap();
        assert_eq!(run(&base, &[4]).gain.exact_cells(), Some(6));
    }
}
