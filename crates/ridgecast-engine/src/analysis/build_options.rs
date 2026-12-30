//! Exhaustive membership-only comparisons on a fixed study.
//! No single-site pruning. A pair can restore service neither site restores alone.

use super::{
    assumptions::ServiceObjective,
    comparison::{BuildOption, ComparisonBase, ComparisonInputs, evaluate_option},
    coverage::DenseBitSet,
    jobs::{AnalysisError, CancellationToken},
    readiness::ServiceStudy,
    service::{Completeness, ServiceTotals},
    service_policy::ForwardingRule,
};
use crate::graph::{
    models::{NodeId, NodeType},
    routing::MeshNetwork,
};
use std::{collections::BTreeMap, sync::Arc};

mod placement;
pub use placement::{
    BuildPlacement, OptionDecision, PlacementEvidence, PlacementStatus, PlacementStudy,
};

pub const MAX_PROPOSALS: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildObjective {
    #[default]
    Cells,
    Population,
    Facilities,
}

impl BuildObjective {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cells => "Cells gained",
            Self::Population => "Residents gained",
            Self::Facilities => "Facilities gained",
        }
    }

    fn score(self, gain: &ServiceTotals) -> Option<f64> {
        match self {
            Self::Cells => gain.exact_cells().map(|n| n as f64),
            Self::Population => gain.exact_population(),
            Self::Facilities => gain
                .facilities_affected
                .filter(|_| gain.facility_status == Completeness::Complete)
                .map(|n| n as f64),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildSettings {
    pub budget: u8,
    pub objective: BuildObjective,
    pub service: ServiceObjective,
}
impl Default for BuildSettings {
    fn default() -> Self {
        Self {
            budget: 2,
            objective: BuildObjective::Cells,
            service: ServiceObjective::HubConnected,
        }
    }
}

fn validate_bounds(ids: &[NodeId], budget: u8) -> Result<(), AnalysisError> {
    if ids.is_empty() {
        return Err(AnalysisError::InvalidInput(
            "Select at least one willing host.".into(),
        ));
    }
    if ids.len() > MAX_PROPOSALS {
        return Err(AnalysisError::InvalidInput(
            "Choose a shortlist of at most ten willing hosts.".into(),
        ));
    }
    if budget > 2 {
        return Err(AnalysisError::InvalidInput(
            "Choose a budget of zero, one or two kits.".into(),
        ));
    }
    for (i, id) in ids.iter().enumerate() {
        if ids[..i].contains(id) {
            return Err(AnalysisError::InvalidInput(format!(
                "Duplicate proposal #{id}."
            )));
        }
    }
    Ok(())
}

/// In addition to A2's evidence budget reserve for the copied grid IDs,
/// desktop hash index (including bucket slack), transient change masks,
/// retained masks, and per-row IDs. Checked before coverage preparation.
pub fn check_storage(cells: usize, proposals: usize, budget: u8) -> Result<(), AnalysisError> {
    const EXTRA_BYTES: usize = 64 * 1024 * 1024;
    let estimate = || {
        if proposals > MAX_PROPOSALS || budget > 2 {
            return None;
        }
        let rows = 1 + if budget == 0 {
            0
        } else if budget == 1 {
            proposals
        } else {
            proposals * (proposals + 1) / 2
        };
        let masks = cells
            .div_ceil(64)
            .checked_mul(8)?
            .checked_mul(rows * 3 + 24)?;
        cells
            .checked_mul(80)?
            .checked_add(masks)?
            .checked_add(rows * 8192)
    };
    if estimate().is_none_or(|bytes| bytes > EXTRA_BYTES) {
        return Err(AnalysisError::InvalidInput("Build masks and map index exceed the additional 64 MiB comparison budget. Use a coarser grid.".into()));
    }
    Ok(())
}

impl BuildSettings {
    /// Validate only the bounded selection before freezing a job. Never silently
    /// put an invalid proposal back into the existing network.
    pub fn preflight(self, mesh: &MeshNetwork, ids: &[NodeId]) -> Result<(), AnalysisError> {
        validate_bounds(ids, self.budget)?;
        if mesh.node_count() > 512 || mesh.link_count() > 512 * 511 {
            return Err(AnalysisError::InvalidInput(
                "Compare Builds supports up to 512 network nodes.".into(),
            ));
        }
        if self.service == ServiceObjective::HubConnected
            && !mesh
                .nodes()
                .any(|n| super::readiness::participant(n) && n.is_backbone)
        {
            return Err(AnalysisError::MissingData("Connected service needs a baseline hub. Mark a Backbone Hub or choose Local service.".into()));
        }
        for &id in ids {
            if !mesh
                .get_node(id)
                .is_some_and(|n| n.enabled && n.node_type == NodeType::Repeater && !n.is_backbone)
            {
                return Err(invalid_host(id));
            }
        }
        Ok(())
    }

    /// Both application adapters use only stamped pairwise links and RF masks
    /// for the same hardware. Neither incorporates packet interference.
    pub fn run(
        self,
        inputs: ComparisonInputs<'_>,
        ids: &[NodeId],
        cancel: &CancellationToken,
    ) -> Result<ComparisonTable, AnalysisError> {
        self.run_with_placement(inputs, ids, None, cancel)
    }

    /// Compare options and optionally screen their placement. Callers must derive
    /// the placement mesh and RF inputs from the same immutable network snapshot.
    /// Matching proposal IDs alone cannot establish that the positions and
    /// resolved antenna heights belong to the RF calculation.
    pub fn run_with_placement(
        self,
        mut inputs: ComparisonInputs<'_>,
        ids: &[NodeId],
        placement: Option<PlacementStudy<'_>>,
        cancel: &CancellationToken,
    ) -> Result<ComparisonTable, AnalysisError> {
        cancel.check()?;
        validate_bounds(ids, self.budget)?;
        check_storage(inputs.coverage.domain.ids.len(), ids.len(), self.budget)?;
        inputs.proposals = ids.to_vec();
        inputs.policy.objective = self.service;
        // Freeze every proposal outside the baseline before applying any limits.
        let base = ComparisonBase::new(inputs, cancel)?;
        let mut request = ComparisonRequest::fixed(&base, self.budget, self.objective);
        let Some(study) = placement.filter(|p| p.input.settings().active()) else {
            return compare_builds(&request, cancel);
        };
        let screen = study.screen(&base.study().proposals, self.budget, cancel)?;
        request.exclusions = screen.exclusions();
        request.placement_digest = Some(screen.receipt.digest);
        let mut table = compare_builds(&request, cancel)?;
        screen.check_terrain(study.terrain)?;
        table.placement = Some(screen);
        Ok(table)
    }
}

fn invalid_host(id: NodeId) -> AnalysisError {
    AnalysisError::InvalidInput(format!(
        "Proposal #{id} must be an enabled repeater outside the baseline hubs."
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PropagationReuse {
    Fixed,
    MembershipDependentInterference,
    ChangedHardware,
}

/// Exclusions are resolved on the full proposal inventory. A rejected single
/// also rules out every pair containing it. Pair IDs must be in stable order.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Exclusion {
    pub sites: Vec<NodeId>,
    pub reason: String,
}

pub struct ComparisonRequest<'a> {
    /// The base owns the unique proposal IDs. Every one stays out of the
    /// baseline, including sites excluded by placement constraints.
    pub base: &'a ComparisonBase<'a>,
    pub budget: u8,
    pub objective: BuildObjective,
    pub reuse: PropagationReuse,
    pub exclusions: Vec<Exclusion>,
    pub placement_digest: Option<[u8; 32]>,
}

impl<'a> ComparisonRequest<'a> {
    pub fn fixed(base: &'a ComparisonBase<'a>, budget: u8, objective: BuildObjective) -> Self {
        Self {
            base,
            budget,
            objective,
            reuse: PropagationReuse::Fixed,
            exclusions: Vec::new(),
            placement_digest: None,
        }
    }
}

#[derive(Debug)]
pub struct Overlay {
    pub gained: DenseBitSet,
    pub lost: DenseBitSet,
    pub unknown: DenseBitSet,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ComparisonRow {
    pub sites: Vec<NodeId>,
    pub reconnected: Vec<NodeId>,
    pub gain: ServiceTotals,
    pub loss: ServiceTotals,
    pub local_footprint: ServiceTotals,
    pub remaining_gaps: ServiceTotals,
    pub unchanged_cells: u64,
    #[serde(skip)]
    pub overlay: Arc<Overlay>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ComparisonTable {
    pub schema: u32,
    pub study: ServiceStudy,
    pub proposals: BTreeMap<NodeId, String>,
    pub baseline_ids: Vec<NodeId>,
    pub propagation_reuse: PropagationReuse,
    pub hubs: Vec<NodeId>,
    pub service: ServiceObjective,
    pub forwarding: ForwardingRule,
    pub budget: u8,
    pub objective: BuildObjective,
    pub ranking_available: bool,
    pub link_digest: [u8; 32],
    pub link_receipt: Option<super::comparison::LinkReceipt>,
    pub grid_digest: [u8; 32],
    pub population_digest: Option<[u8; 32]>,
    pub facility_digest: Option<[u8; 32]>,
    pub placement_digest: Option<[u8; 32]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<BuildPlacement>,
    pub exclusions: Vec<Exclusion>,
    pub rows: Vec<ComparisonRow>,
    #[serde(skip)]
    pub grid: Arc<[(i32, i32)]>,
}

pub fn compare_builds(
    request: &ComparisonRequest<'_>,
    cancel: &CancellationToken,
) -> Result<ComparisonTable, AnalysisError> {
    enumerate(request, cancel, || {})
}

fn enumerate(
    request: &ComparisonRequest<'_>,
    cancel: &CancellationToken,
    mut completed: impl FnMut(),
) -> Result<ComparisonTable, AnalysisError> {
    cancel.check()?;
    let base = request.base;
    let study = base.study();
    let ids = &study.proposals;
    validate_bounds(ids, request.budget)?;
    check_storage(base.domain().ids.len(), ids.len(), request.budget)?;
    if request.reuse != PropagationReuse::Fixed {
        return Err(AnalysisError::InvalidInput(
            "Changing hardware or membership-dependent interference requires independent solves."
                .into(),
        ));
    }
    let mut proposals = BTreeMap::new();
    for &id in ids {
        let graph = base.snapshot();
        let i = graph
            .node_project_ids
            .binary_search(&id)
            .map_err(|_| invalid_host(id))?;
        let node = &graph.nodes[i];
        if node.node_type != NodeType::Repeater
            || node.is_backbone
            || study.policy.hubs.contains(&id)
        {
            return Err(invalid_host(id));
        }
        proposals.insert(id, node.display_name.clone());
    }
    let mut blocked = BTreeMap::new();
    if request.exclusions.len() > ids.len() * (ids.len() + 1) / 2 {
        return Err(AnalysisError::InvalidInput(
            "Too many build exclusions.".into(),
        ));
    }
    for rule in &request.exclusions {
        let sites = rule.sites.as_slice();
        if !(1..=2).contains(&sites.len())
            || matches!(sites,[a,b] if a>=b)
            || sites.iter().any(|id| !proposals.contains_key(id))
            || rule.reason.len() > 512
            || rule.reason.trim().is_empty()
            || blocked.insert(sites, &rule.reason).is_some()
        {
            return Err(AnalysisError::InvalidInput(
                "Invalid or duplicate build exclusion.".into(),
            ));
        }
    }
    let mut rows = Vec::new();
    let mut exclusions = Vec::new();
    let mut evaluate = |sites: &[NodeId]| -> Result<(), AnalysisError> {
        cancel.check()?;
        if let Some(reason) = blocked.get(sites).or_else(|| {
            sites
                .iter()
                .find_map(|id| blocked.get(std::slice::from_ref(id)))
        }) {
            exclusions.push(Exclusion {
                sites: sites.to_vec(),
                reason: reason.to_string(),
            });
            return Ok(());
        }
        let delta = evaluate_option(
            base,
            &BuildOption {
                sites: sites.to_vec(),
            },
            cancel,
        )?;
        rows.push(ComparisonRow {
            sites: delta.sites,
            reconnected: delta.reconnected,
            gain: delta.gain,
            loss: delta.loss,
            local_footprint: delta.local_footprint,
            remaining_gaps: delta.remaining_gaps,
            unchanged_cells: delta.masks.unchanged.count_ones(),
            overlay: Arc::new(Overlay {
                gained: delta.masks.gained,
                lost: delta.masks.lost,
                unknown: delta.masks.indeterminate,
            }),
        });
        completed();
        Ok(())
    };
    evaluate(&[])?;
    if request.budget >= 1 {
        for &id in ids {
            evaluate(&[id])?;
        }
    }
    if request.budget == 2 {
        for (i, &id) in ids.iter().enumerate() {
            for &other in &ids[i + 1..] {
                evaluate(&[id, other])?;
            }
        }
    }
    cancel.check()?;
    let ranking_available = rows
        .iter()
        .all(|row| request.objective.score(&row.gain).is_some());
    // Stable sort preserves fewer kits then stable IDs, including a tied baseline.
    if ranking_available {
        rows.sort_by(|a, b| {
            request
                .objective
                .score(&b.gain)
                .partial_cmp(&request.objective.score(&a.gain))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    let table = ComparisonTable {
        schema: 1,
        study: study.service.clone(),
        proposals,
        baseline_ids: base
            .snapshot()
            .nodes
            .iter()
            .zip(base.baseline_enabled())
            .filter_map(|(node, &enabled)| enabled.then_some(node.project_id))
            .collect(),
        propagation_reuse: request.reuse,
        hubs: study.policy.hubs.clone(),
        service: study.policy.objective,
        forwarding: study.policy.forwarding,
        budget: request.budget,
        objective: request.objective,
        ranking_available,
        link_digest: study.link_digest,
        link_receipt: study.link_receipt,
        grid_digest: study.grid_digest,
        population_digest: study.population_digest,
        facility_digest: study.facility_digest,
        placement_digest: request.placement_digest,
        placement: None,
        exclusions,
        rows,
        grid: Arc::from(base.domain().ids.as_slice()),
    };
    cancel.check()?;
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::fixtures::{SnapshotBuilder, comparison_inputs};
    use crate::jobs::{
        BestUnitCoverage, CoverageNodeDirectionalMargins, CoverageNodeSummary, HexCell,
    };
    use std::sync::Arc;

    fn coverage(n: usize, masks: &[u32]) -> Vec<HexCell> {
        let nodes: Arc<[_]> = (0..n as u32)
            .map(|id| CoverageNodeSummary {
                id,
                name: id.to_string(),
            })
            .collect();
        masks
            .iter()
            .enumerate()
            .map(|(q, mask)| HexCell {
                polygon: crate::engine::site_finder::hex_cell_polygon(
                    (q % 1000) as _,
                    (q / 1000) as _,
                    100.,
                )
                .to_vec(),
                color_rgba: (0, 0, 0, 255),
                snr_db: 10.,
                unavailable_offline: false,
                best_unit: Some(BestUnitCoverage {
                    nodes: nodes.clone(),
                    winner_index: 0,
                    margins: vec![],
                    directional_margins: (0..n)
                        .map(|i| {
                            let m = Some(if mask & (1 << i) != 0 { 10. } else { -10. });
                            CoverageNodeDirectionalMargins {
                                node_index: i as _,
                                tx_margin_db: m,
                                rx_margin_db: m,
                            }
                        })
                        .collect(),
                }),
            })
            .collect()
    }

    #[test]
    #[ignore = "manual peak-memory probe near the comparison limit"]
    fn build_pairs_storage_practical_limit() {
        let start = std::time::Instant::now();
        check_storage(600_000, 10, 2).unwrap();
        let graph = SnapshotBuilder::with_nodes(12)
            .backbone(0)
            .chain_through(&[0, 2, 3, 1])
            .build();
        let cells = coverage(12, &vec![2; 600_000]);
        let mut inputs = comparison_inputs(graph, &cells, vec![1]);
        inputs.proposals = (2..12).collect();
        let cancel = CancellationToken::new();
        let base = ComparisonBase::new(inputs, &cancel).unwrap();
        let ready = start.elapsed();
        let table = compare_builds(
            &ComparisonRequest::fixed(&base, 2, BuildObjective::Cells),
            &cancel,
        )
        .unwrap();
        let index: std::collections::HashMap<_, _> = table
            .grid
            .iter()
            .copied()
            .enumerate()
            .map(|(i, id)| (id, i))
            .collect();
        assert_eq!(index.len(), 600_000);
        assert_eq!(table.rows.len(), 56);
        assert_eq!(table.rows[0].gain.exact_cells(), Some(600_000));
        println!(
            "grid and evidence {ready:?}, with all builds and overlay index {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn build_pairs_exhaustive() {
        use crate::analysis::{comparison::ComparisonBase, jobs::CancellationToken};
        let chain = |count: usize| {
            let cancel = CancellationToken::new();
            let graph = SnapshotBuilder::with_nodes(count + 2)
                .backbone(0)
                .chain_through(&[0, 2, 3, 1])
                .build();
            let cells = coverage(count + 2, &[1, 2, 2, 2]);
            let mut inputs = comparison_inputs(graph, &cells, vec![1]);
            inputs.proposals = (2..count as u32 + 2).rev().collect();
            let base = ComparisonBase::new(inputs, &cancel).unwrap();
            compare_builds(
                &ComparisonRequest::fixed(&base, 2, BuildObjective::Cells),
                &cancel,
            )
        };
        let eight = chain(8).unwrap().rows;
        let ten = chain(10).unwrap().rows;
        assert_eq!((eight.len(), ten.len()), (37, 56));
        assert!(chain(11).unwrap_err().to_string().contains("shortlist"));
        assert_eq!(eight[0].sites, [2, 3]);
        assert_eq!(eight[0].gain.exact_cells(), Some(3));
        assert_eq!(eight[0].gain.exact_population(), Some(3.));
        assert_eq!(eight[0].gain.facilities_affected, Some(1));
        assert!(eight[1..].iter().all(|r| r.gain.exact_cells() == Some(0)));
        assert!(eight[1].sites.is_empty());
        assert_eq!(eight[2].sites, [2]);
        assert_eq!(eight[9].sites, [9]);
    }

    #[test]
    fn build_pairs_exhaustive_oracle() {
        // Random directed networks, including asymmetric paths and shared cells.
        // Compare all small subsets against independent transitive closure and
        // a direct per-cell search over eligible transmitters.
        const N: usize = 7;
        let mut seed = 839_117_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let cancel = CancellationToken::new();
        for _ in 0..48 {
            let mut graph = SnapshotBuilder::with_nodes(N).backbone(0);
            let mut edges = [[false; N]; N];
            for (i, row) in edges.iter_mut().enumerate() {
                for (j, edge) in row.iter_mut().enumerate() {
                    if i != j && next().is_multiple_of(3) {
                        *edge = true;
                        graph = graph.directed(i as _, j as _, 10.);
                    }
                }
            }
            let masks: Vec<u32> = (0..17).map(|_| (next() & next()) & 127).collect();
            let cells = coverage(N, &masks);
            let inputs = comparison_inputs(graph.build(), &cells, vec![1]);
            let report = BuildSettings::default()
                .run(inputs, &[3, 4, 6, 2, 5], &cancel)
                .unwrap();
            let served = |subset: u32| {
                let active = |i: usize| i < 2 || subset & (1 << (i - 2)) != 0;
                let mut paths = edges;
                for k in 0..N {
                    if !active(k) {
                        continue;
                    }
                    for i in 0..N {
                        for j in 0..N {
                            paths[i][j] |= paths[i][k] && paths[k][j];
                        }
                    }
                }
                masks
                    .iter()
                    .map(|mask| {
                        (0..N).any(|i| {
                            active(i)
                                && (i == 0 || paths[0][i] && paths[i][0])
                                && mask & (1 << i) != 0
                        })
                    })
                    .collect::<Vec<_>>()
            };
            let before = served(0);
            assert_eq!(report.rows.len(), 16);
            for subset in (0..32u32).filter(|s| s.count_ones() <= 2) {
                let sites: Vec<_> = (2..7).filter(|i| subset & (1 << (i - 2)) != 0).collect();
                let row = report.rows.iter().find(|r| r.sites == sites).unwrap();
                let after = served(subset);
                let mut gain = 0;
                for (cell, &on) in after.iter().enumerate() {
                    let gained = on && !before[cell];
                    gain += u64::from(gained);
                    assert_eq!(row.overlay.gained.get_bit(cell), gained);
                    assert_eq!(row.overlay.lost.get_bit(cell), !on && before[cell]);
                    assert!(!row.overlay.unknown.get_bit(cell));
                }
                assert_eq!(row.gain.exact_cells(), Some(gain));
                assert_eq!(row.gain.exact_population(), Some(gain as f64));
                assert_eq!(
                    row.remaining_gaps.exact_cells(),
                    Some(after.iter().filter(|&&x| !x).count() as u64)
                );
            }
        }
    }

    #[test]
    fn build_pairs_exhaustive_constraints_and_cancellation() {
        let cancel = CancellationToken::new();
        let cells = coverage(4, &[1, 2, 4, 4, 12]);
        let input = || {
            let mut i = comparison_inputs(SnapshotBuilder::with_nodes(4).build(), &cells, vec![1]);
            i.policy.hubs.clear();
            i.proposals = vec![3, 1, 2];
            i
        };
        assert!(ComparisonBase::new(input(), &cancel).is_err());
        let mut i = input();
        i.policy.objective = ServiceObjective::Local;
        let base = ComparisonBase::new(i, &cancel).unwrap();
        let mut request = ComparisonRequest::fixed(&base, 0, BuildObjective::Facilities);
        let run = |r: &ComparisonRequest<'_>| compare_builds(r, &cancel).unwrap();
        assert_eq!(run(&request).rows.len(), 1);
        request.budget = 1;
        assert_eq!(run(&request).rows[0].sites, [1]);
        request.objective = BuildObjective::Population;
        assert_eq!(run(&request).rows[0].sites, [2]);
        request.budget = 3;
        assert!(compare_builds(&request, &cancel).is_err());
        request.budget = 2;
        request.placement_digest = Some([3; 32]);
        request.exclusions = vec![
            Exclusion {
                sites: vec![1, 2],
                reason: "Combined installation cost".into(),
            },
            Exclusion {
                sites: vec![3],
                reason: "Permission unresolved".into(),
            },
        ];
        let result = run(&request);
        assert_eq!(result.rows.len(), 3);
        assert_eq!(result.baseline_ids, [0]);
        assert_eq!(result.placement_digest, Some([3; 32]));
        assert_eq!(result.exclusions.len(), 4);
        assert!(
            result
                .exclusions
                .iter()
                .any(|e| e.sites == [2, 3] && e.reason == "Permission unresolved")
        );
        for mode in [
            PropagationReuse::MembershipDependentInterference,
            PropagationReuse::ChangedHardware,
        ] {
            request.reuse = mode;
            assert!(compare_builds(&request, &cancel).is_err());
        }
        request.reuse = PropagationReuse::Fixed;
        let mut completed = 0;
        let result = enumerate(&request, &cancel, || {
            completed += 1;
            cancel.cancel()
        });
        assert!(matches!(result, Err(AnalysisError::Canceled)));
        assert_eq!(completed, 1);
    }

    #[test]
    fn build_pairs_exhaustive_incomplete_and_disabled() {
        let cancel = CancellationToken::new();
        let mut mesh = MeshNetwork::new();
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 7,
            enabled: false,
            ..Default::default()
        });
        let mut settings = BuildSettings::default();
        assert!(
            settings
                .preflight(&mesh, &[7])
                .unwrap_err()
                .to_string()
                .contains("Local")
        );
        settings.service = ServiceObjective::Local;
        assert!(settings.preflight(&mesh, &[7]).is_err());
        assert!(settings.preflight(&mesh, &[]).is_err());
        assert!(check_storage(usize::MAX, 10, 2).is_err());
        assert!(check_storage(700_000, 10, 2).is_err());
        assert!(check_storage(600_000, 10, 2).is_ok());
        let mut cells = coverage(3, &[1, 2, 4]);
        cells[2].best_unit.as_mut().unwrap().directional_margins[1].rx_margin_db = None;
        let mut inputs = comparison_inputs(
            SnapshotBuilder::with_nodes(3)
                .backbone(0)
                .mutual(0, 1)
                .mutual(0, 2)
                .build(),
            &cells,
            vec![],
        );
        inputs.facilities = None;
        let report = BuildSettings::default()
            .run(inputs, &[2, 1], &cancel)
            .unwrap();
        assert!(!report.ranking_available);
        assert!(report.rows[0].sites.is_empty());
        assert!(report.rows[1].overlay.unknown.get_bit(2));
        assert_eq!(report.rows[1].gain.exact_cells(), None);
        assert_eq!(report.rows[1].gain.facilities_affected, None);
        assert_eq!(report.rows[3].gain.exact_cells(), Some(2));
        let json = serde_json::to_value(&report).unwrap();
        assert!(json.get("grid").is_none());
        assert!(json["rows"][0].get("overlay").is_none());
    }
}
