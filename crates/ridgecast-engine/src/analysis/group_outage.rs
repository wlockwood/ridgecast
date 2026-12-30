//! Simultaneous loss of shared sites. Group keys match the frozen node list exactly.
use super::{
    comparison::{ComparisonBase, evaluate_membership},
    jobs::{AnalysisError, CancellationToken},
    service::ServiceTotals,
    snapshot::NetworkSnapshot,
};
use crate::graph::{
    models::{NodeId, NodeType},
    routing::MeshNetwork,
};
use std::collections::{BTreeMap, BTreeSet};

pub type RiskGroupId = String;
pub const MAX_SELECTED: usize = 64;
const MAX_ASSIGNMENTS: usize = 32_768;
const MAX_LABEL_BYTES: usize = 256;

fn check_labels(
    remaining: &mut usize,
    labels: &[String],
    has_site: bool,
    cancel: &CancellationToken,
) -> Result<(), AnalysisError> {
    // The synthesized site key has a fixed prefix and at most ten digits.
    *remaining = remaining
        .checked_sub(labels.len())
        .and_then(|n| n.checked_sub(usize::from(has_site)))
        .ok_or_else(|| {
            AnalysisError::InvalidInput("Use at most 32,768 dependency assignments.".into())
        })?;
    for label in labels {
        cancel.check()?;
        if label.len() > MAX_LABEL_BYTES {
            return Err(AnalysisError::InvalidInput(
                "Use dependency labels of at most 256 bytes.".into(),
            ));
        }
    }
    Ok(())
}

/// Check borrowed profiles before cloning a job, constructing a snapshot or
/// preparing coverage. Only radios included in the study consume the budget.
pub fn validate_assignments(
    mesh: &MeshNetwork,
    cancel: &CancellationToken,
) -> Result<(), AnalysisError> {
    cancel.check()?;
    let mut remaining = MAX_ASSIGNMENTS;
    let mut participants = 0;
    for node in mesh.nodes() {
        cancel.check()?;
        if super::readiness::participant(node) {
            participants += 1;
            if participants > usize::from(super::snapshot::NodeIx::MAX) {
                return Err(AnalysisError::InvalidInput(
                    "Too many active radios for a complete outage snapshot.".into(),
                ));
            }
            check_labels(
                &mut remaining,
                &node.shared_risk_groups,
                node.radio.site.is_some(),
                cancel,
            )?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Membership {
    pub groups: BTreeMap<RiskGroupId, Vec<NodeId>>,
    pub unlabeled: Vec<NodeId>,
    pub duplicate_labels: Vec<NodeId>,
    pub blank_labels: Vec<NodeId>,
    pub participants: usize,
}

impl Membership {
    /// Preview the same stable member IDs without constructing links or a dense graph.
    pub fn preview(mesh: &MeshNetwork, cancel: &CancellationToken) -> Result<Self, AnalysisError> {
        validate_assignments(mesh, cancel)?;
        let mut nodes = Vec::new();
        for node in mesh.nodes() {
            cancel.check()?;
            if super::readiness::participant(node) {
                nodes.push(node);
            }
        }
        nodes.sort_unstable_by_key(|n| n.id);
        let mut membership = Self::default();
        for node in nodes {
            cancel.check()?;
            let site = node.radio.site.map(super::builder::site_label);
            membership.add(
                node.id,
                node.shared_risk_groups.iter().chain(site.iter()),
                cancel,
            )?;
        }
        Ok(membership)
    }

    /// Proposal studies can further restrict participation to radios actually
    /// present in the named baseline.
    pub fn resolve(
        snapshot: &NetworkSnapshot,
        enabled: Option<&[bool]>,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        cancel.check()?;
        if enabled.is_some_and(|e| e.len() != snapshot.nodes.len()) {
            return Err(AnalysisError::InvalidInput(
                "Invalid dependency mask".into(),
            ));
        }
        let mut result = Self::default();
        let mut remaining = MAX_ASSIGNMENTS;
        for (i, node) in snapshot.nodes.iter().enumerate() {
            cancel.check()?;
            if !node.enabled
                || node.is_marker
                || node.node_type == NodeType::Marker
                || enabled.is_some_and(|e| !e[i])
            {
                continue;
            }
            check_labels(&mut remaining, &node.shared_risk_groups, false, cancel)?;
            result.add(node.project_id, node.shared_risk_groups.iter(), cancel)?;
        }
        Ok(result)
    }

    fn add<'a>(
        &mut self,
        id: NodeId,
        labels: impl Iterator<Item = &'a String>,
        cancel: &CancellationToken,
    ) -> Result<(), AnalysisError> {
        self.participants += 1;
        let (mut labeled, mut blank, mut duplicate) = (false, false, false);
        for label in labels {
            cancel.check()?;
            if label.trim().is_empty() {
                blank = true;
                continue;
            }
            let members = self.groups.entry(label.clone()).or_default();
            if members.last() == Some(&id) {
                duplicate = true;
                continue;
            }
            members.push(id);
            labeled = true;
        }
        if !labeled {
            self.unlabeled.push(id)
        }
        if blank {
            self.blank_labels.push(id)
        }
        if duplicate {
            self.duplicate_labels.push(id)
        }
        Ok(())
    }

    pub fn summary(&self) -> String {
        format!(
            "{} of {} active radios labeled. {} without a label, {} with blank labels, {} with duplicates. Only recorded dependencies are tested.",
            self.participants - self.unlabeled.len(),
            self.participants,
            self.unlabeled.len(),
            self.blank_labels.len(),
            self.duplicate_labels.len()
        )
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct OutageImpact {
    pub groups: Vec<RiskGroupId>,
    pub removed: Vec<NodeId>,
    pub remaining_hubs: Vec<NodeId>,
    /// Surviving radios that had hub service before this incident.
    pub isolated: Vec<NodeId>,
    pub loss: ServiceTotals,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct OutageReport {
    pub names: BTreeMap<NodeId, String>,
    pub schema: u32,
    pub baseline: String,
    pub joint: bool,
    pub membership: Membership,
    pub rows: Vec<OutageImpact>,
    pub hubs: Vec<NodeId>,
    pub link_digest: [u8; 32],
    pub link_receipt: Option<super::comparison::LinkReceipt>,
    pub grid_digest: [u8; 32],
    pub population_digest: Option<[u8; 32]>,
    pub facility_digest: Option<[u8; 32]>,
}

pub fn validate_selection(groups: &[RiskGroupId]) -> Result<(), AnalysisError> {
    if groups.is_empty() || groups.len() > MAX_SELECTED {
        return Err(AnalysisError::InvalidInput(format!(
            "Select 1 to {MAX_SELECTED} dependencies."
        )));
    }
    let mut unique = BTreeSet::new();
    for group in groups {
        if group.len() > MAX_LABEL_BYTES || group.trim().is_empty() || !unique.insert(group) {
            return Err(AnalysisError::InvalidInput(
                "Use distinct, nonblank dependencies up to 256 bytes each.".into(),
            ));
        }
    }
    Ok(())
}

pub fn run_outages(
    inputs: super::comparison::ComparisonInputs<'_>,
    baseline: &str,
    groups: &[RiskGroupId],
    joint: bool,
    cancel: &CancellationToken,
) -> Result<OutageReport, AnalysisError> {
    validate_selection(groups)?;
    let base = ComparisonBase::new(inputs, cancel)?;
    super::sweep::shared_dependency_sweep(&base, baseline, groups, joint, cancel)
}

pub fn evaluate_outage(
    base: &ComparisonBase<'_>,
    groups: &[RiskGroupId],
    cancel: &CancellationToken,
) -> Result<OutageImpact, AnalysisError> {
    cancel.check()?;
    validate_selection(groups)?;
    let membership = Membership::resolve(base.snapshot(), Some(base.baseline_enabled()), cancel)?;
    incident(base, &membership, groups, cancel)
}

pub(super) fn incident(
    base: &ComparisonBase<'_>,
    membership: &Membership,
    groups: &[RiskGroupId],
    cancel: &CancellationToken,
) -> Result<OutageImpact, AnalysisError> {
    cancel.check()?;
    let ids = &base.snapshot().node_project_ids;
    let mut enabled = base.baseline_enabled().to_vec();
    let mut groups = groups.to_vec();
    groups.sort_unstable();
    for label in &groups {
        let members = membership.groups.get(label).ok_or_else(|| {
            AnalysisError::InvalidInput(format!(
                "Dependency {label:?} has no active members. Check case and disabled sites."
            ))
        })?;
        for id in members {
            cancel.check()?;
            let i = ids.binary_search(id).map_err(|_| {
                AnalysisError::InvalidInput(format!("Unknown dependency member {id}"))
            })?;
            enabled[i] = false;
        }
    }
    let removed = ids
        .iter()
        .enumerate()
        .filter_map(|(i, &id)| (base.baseline_enabled()[i] && !enabled[i]).then_some(id))
        .collect::<Vec<_>>();
    let remaining_hubs = base
        .study()
        .policy
        .hubs
        .iter()
        .copied()
        .filter(|id| ids.binary_search(id).is_ok_and(|i| enabled[i]))
        .collect();
    let mut delta = evaluate_membership(base, &enabled, cancel)?;
    delta
        .disconnected
        .retain(|id| removed.binary_search(id).is_err());
    cancel.check()?;
    Ok(OutageImpact {
        groups,
        removed,
        remaining_hubs,
        isolated: delta.disconnected,
        loss: delta.loss,
    })
}

#[cfg(test)]
mod tests {
    use crate::analysis::{
        comparison::ComparisonBase,
        fixtures::{comparison_inputs, diamond_one_shared_risk},
        jobs::CancellationToken,
    };
    use crate::jobs::*;
    use std::sync::Arc;

    fn cell() -> HexCell {
        HexCell {
            polygon: crate::engine::site_finder::hex_cell_polygon(1, 0, 100.).to_vec(),
            color_rgba: (0, 0, 0, 255),
            snr_db: 10.,
            unavailable_offline: false,
            best_unit: Some(BestUnitCoverage {
                nodes: (0..4)
                    .map(|id| CoverageNodeSummary {
                        id,
                        name: id.to_string(),
                    })
                    .collect(),
                winner_index: 3,
                margins: vec![],
                directional_margins: (0..4)
                    .map(|node_index| {
                        let m = Some(if node_index == 3 { 10. } else { -10. });
                        CoverageNodeDirectionalMargins {
                            node_index,
                            tx_margin_db: m,
                            rx_margin_db: m,
                        }
                    })
                    .collect(),
            }),
        }
    }

    #[test]
    fn outage_shared_dependency_preview_matches_authored_and_synthesized_labels() {
        use super::*;
        use crate::graph::models::NodeProfile;
        let mut mesh = MeshNetwork::new();
        for id in [72, 11, 5, 8] {
            let mut radio = NodeProfile {
                id,
                hidden: id == 11,
                enabled: id != 5,
                ..Default::default()
            };
            radio.radio.site = Some(10);
            radio.shared_risk_groups = vec!["Feed A".into()];
            if id == 8 {
                radio.node_type = NodeType::Marker;
            }
            mesh.add_node(radio);
        }
        let cancel = CancellationToken::new();
        let preview = Membership::preview(&mesh, &cancel).unwrap();
        assert_eq!(preview.groups["ridgecast:site:10"], [11, 72]);
        assert_eq!(preview.groups["Feed A"], [11, 72]);
        let (snapshot, _) = crate::analysis::builder::build_snapshot(&mesh, &Default::default());
        assert_eq!(
            preview.groups,
            Membership::resolve(&snapshot, None, &cancel)
                .unwrap()
                .groups
        );
        let mut too_long = mesh.get_node(11).unwrap().clone();
        too_long.shared_risk_groups = vec!["x".repeat(257)];
        mesh.update_node(11, too_long);
        assert!(Membership::preview(&mesh, &cancel).is_err());
        cancel.cancel();
        assert!(matches!(
            Membership::preview(&mesh, &cancel),
            Err(AnalysisError::Canceled)
        ));
    }

    #[test]
    fn outage_shared_dependency_hubs_overlap_and_bad_assignments() {
        use super::*;
        let mut snapshot = diamond_one_shared_risk();
        let nodes = Arc::make_mut(&mut snapshot.nodes);
        nodes[0].shared_risk_groups = ["feed".into(), "feed".into(), " ".into()].into();
        nodes[1].shared_risk_groups = ["feed".into(), "tower:beacon".into()].into();
        nodes[2].shared_risk_groups = ["tower:beacon".into(), "disabled".into()].into();
        nodes[2].enabled = false;
        let cells = [cell()];
        let cancel = CancellationToken::new();
        let mut inputs = comparison_inputs(snapshot, &cells, vec![3]);
        inputs.policy.hubs.push(3);
        let base = ComparisonBase::new(inputs, &cancel).unwrap();
        let labels = ["tower:beacon".to_owned(), "feed".to_owned()];
        let sweep = |joint| {
            crate::analysis::sweep::shared_dependency_sweep(&base, "test", &labels, joint, &cancel)
                .unwrap()
        };
        let separate = sweep(false);
        assert_eq!(separate.rows.len(), 2);
        assert_eq!(separate.membership.unlabeled, [3]);
        assert_eq!(separate.membership.duplicate_labels, [0]);
        assert_eq!(separate.membership.blank_labels, [0]);
        assert_eq!(separate.membership.groups["tower:beacon"], [1]);
        let combined = sweep(true);
        assert_eq!(combined.rows.len(), 1);
        let row = &combined.rows[0];
        assert_eq!(row.removed, [0, 1]);
        assert_eq!(row.remaining_hubs, [3]);
        assert_eq!(row.loss.exact_cells(), Some(0));
        for groups in [
            vec![],
            vec!["".into()],
            vec!["disabled".into()],
            vec!["Feed".into()],
            vec!["feed".into(), "feed".into()],
        ] {
            assert!(evaluate_outage(&base, &groups, &cancel).is_err());
        }
        cancel.cancel();
        assert!(matches!(
            evaluate_outage(&base, &labels, &cancel),
            Err(AnalysisError::Canceled)
        ));
    }

    #[test]
    fn outage_shared_dependency_last_hub_and_unknown_population() {
        let mut snapshot = diamond_one_shared_risk();
        Arc::make_mut(&mut snapshot.nodes)[0].shared_risk_groups = ["power".into()].into();
        let cells = [cell()];
        let cancel = CancellationToken::new();
        let mut inputs = comparison_inputs(snapshot, &cells, vec![3]);
        inputs.coverage.domain.grid.population = None;
        let base = ComparisonBase::new(inputs, &cancel).unwrap();
        let row = super::evaluate_outage(&base, &["power".into()], &cancel).unwrap();
        assert_eq!(row.isolated, [1, 2, 3]);
        assert!(row.remaining_hubs.is_empty());
        assert_eq!(row.loss.exact_population(), None);
        assert_eq!(row.loss.exact_cells(), Some(1));
        assert_eq!(row.loss.facilities_affected, Some(1));
    }

    #[test]
    fn outage_shared_dependency() {
        let mut snapshot = diamond_one_shared_risk();
        let nodes = Arc::make_mut(&mut snapshot.nodes);
        nodes[1].shared_risk_groups = ["tower:beacon".into(), "left".into()].into();
        nodes[2].shared_risk_groups = ["tower:beacon".into(), "right".into()].into();
        let cells = [cell()];
        let cancel = CancellationToken::new();
        let base =
            ComparisonBase::new(comparison_inputs(snapshot, &cells, vec![3]), &cancel).unwrap();
        let outage = |label: &str| super::evaluate_outage(&base, &[label.into()], &cancel).unwrap();
        let left = outage("left");
        let right = outage("right");
        let both = outage("tower:beacon");
        let lost_left = left.isolated.len();
        let lost_right = right.isolated.len();
        let lost_both = both.isolated.len();
        assert_eq!((lost_left, lost_right, lost_both), (0, 0, 1));
        assert_eq!(both.isolated, [3]);
        assert_eq!(both.loss.facilities_affected, Some(1));
        assert_eq!(both.loss.exact_population(), Some(1.));
        assert_eq!(left.loss.facilities_affected, Some(0));
        assert_eq!(right.loss.facilities_affected, Some(0));
    }
}
