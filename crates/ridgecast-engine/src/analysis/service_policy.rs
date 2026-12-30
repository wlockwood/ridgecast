//! Explicit service eligibility for build comparisons.
use super::{
    assumptions::ServiceObjective,
    coverage::{CoverageIndex, DenseBitSet},
    jobs::AnalysisError,
    snapshot::{LinkPolicy, NetworkSnapshot, NodeIx},
    sweep::{ServiceDirection, ServiceState, service_state_for_roles},
};
use crate::graph::models::{NodeId, NodeType};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ForwardingRule {
    /// Only repeaters may relay traffic between sites.
    Mesh,
    /// Explicitly allow endpoint transit. Only repeaters still serve cells.
    AllRadios,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServicePolicy {
    pub objective: ServiceObjective,
    pub direction: ServiceDirection,
    pub forwarding: ForwardingRule,
    pub hubs: Vec<NodeId>,
    pub links: LinkPolicy,
}

impl ServicePolicy {
    pub fn mesh(hubs: Vec<NodeId>, direction: ServiceDirection, links: LinkPolicy) -> Self {
        Self {
            objective: ServiceObjective::HubConnected,
            direction,
            forwarding: ForwardingRule::Mesh,
            hubs,
            links,
        }
    }

    /// Positive user-link evidence, indexed by the same dense site as service_members.
    /// Union only eligible rows. Keep the domain's corresponding missing directions
    /// separate until that union is known. Never intersect unions of one-way masks.
    pub fn site_masks<'a>(
        &self,
        snapshot: &NetworkSnapshot,
        index: &'a CoverageIndex,
    ) -> Result<&'a [Arc<DenseBitSet>], AnalysisError> {
        if index.revision != snapshot.revision {
            return Err(AnalysisError::InvalidInput("Stale service coverage".into()));
        }
        let masks = match self.direction {
            ServiceDirection::Downlink => index.downlink_masks.as_deref(),
            ServiceDirection::Uplink => index.uplink_masks.as_deref(),
            ServiceDirection::TwoWay => (index.has_two_way_inputs() || index.evidence.is_some())
                .then_some(index.two_way_masks.as_slice()),
        }
        .ok_or_else(|| {
            AnalysisError::MissingData("Required user-link margins are unavailable".into())
        })?;
        if masks.len() != snapshot.nodes.len()
            || masks.iter().any(|m| m.cell_count() != index.cell_count)
        {
            return Err(AnalysisError::InvalidInput(
                "Service masks do not match the study".into(),
            ));
        }
        Ok(masks)
    }
}

/// Dense masks can remove authored sites but never reactivate a disabled radio.
pub fn service_members(
    snapshot: &NetworkSnapshot,
    enabled: &[bool],
    policy: &ServicePolicy,
) -> Result<ServiceState, AnalysisError> {
    let mut state = graph_members(snapshot, enabled, policy)?;
    for (node, member) in snapshot.nodes.iter().zip(&mut state.connected) {
        *member &= node.node_type == NodeType::Repeater;
    }
    Ok(ServiceState::from_members(state.connected))
}

/// Graph attachments use endpoint reachability, including User terminals.
/// Only repeaters can supply RF service to a separate receiver.
pub(super) fn graph_members(
    snapshot: &NetworkSnapshot,
    enabled: &[bool],
    policy: &ServicePolicy,
) -> Result<ServiceState, AnalysisError> {
    let n = snapshot.nodes.len();
    if n > NodeIx::MAX as usize
        || snapshot.node_project_ids.len() != n
        || enabled.len() != n
        || policy.hubs.len() > n
    {
        return Err(AnalysisError::InvalidInput(
            "Service membership size does not match the snapshot".into(),
        ));
    }
    let mut hubs = Vec::with_capacity(policy.hubs.len());
    let mut is_hub = vec![false; n];
    for id in &policy.hubs {
        let ix = snapshot
            .node_project_ids
            .binary_search(id)
            .map_err(|_| AnalysisError::InvalidInput(format!("Unknown hub ID {id}")))?;
        if is_hub[ix] {
            return Err(AnalysisError::InvalidInput(format!(
                "Duplicate hub ID {id}"
            )));
        }
        is_hub[ix] = true;
        hubs.push(ix as NodeIx);
    }
    let active = |i: usize| {
        let node = &snapshot.nodes[i];
        enabled[i] && node.enabled && !node.is_marker && node.node_type != NodeType::Marker
    };
    if policy.objective == ServiceObjective::Local {
        return Ok(ServiceState::from_members((0..n).map(active).collect()));
    }
    if hubs.is_empty() {
        return Err(AnalysisError::MissingData(
            "Connected service requires at least one hub".into(),
        ));
    }
    // Hubs are terminal sources in each multi-source search. A User chosen
    // as a hub may originate or receive traffic but cannot serve a cell.
    let excluded: Vec<bool> = (0..n).map(|i| !active(i)).collect();
    // Coverage compares raw f32 margins. The legacy link policy rounds
    // upward near tenths, so also require the raw floor for this study.
    let floor = f32::from(policy.links.minimum_margin_db_tenths) / 10.;
    Ok(service_state_for_roles(
        snapshot,
        |edge| edge.rx_margin_db >= floor && policy.links.accepts(edge),
        &excluded,
        &hubs,
        policy.direction,
        |i| {
            policy.forwarding == ForwardingRule::AllRadios
                || snapshot.nodes[i].node_type == NodeType::Repeater
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::fixtures::{SnapshotBuilder, any_link};
    use crate::graph::models::NodeType;

    #[test]
    fn build_pairs_raw_link_margin_does_not_round_up() {
        use crate::analysis::fixtures::at_least;
        let graph = SnapshotBuilder::with_nodes(3)
            .mutual_at(0, 1, 4.96)
            .mutual_at(0, 2, 5.0)
            .build();
        let policy = ServicePolicy::mesh(vec![0], ServiceDirection::TwoWay, at_least(5.));
        let legacy = crate::analysis::sweep::backbone_service_state(
            &graph,
            &policy.links,
            &[false; 3],
            &[0],
            policy.direction,
        );
        assert_eq!(legacy.connected, [true, true, true]);
        assert_eq!(
            graph_members(&graph, &[true; 3], &policy)
                .unwrap()
                .connected,
            [true, false, true]
        );
    }

    #[test]
    fn connected_service_roles() {
        let policy = ServicePolicy::mesh(vec![0], ServiceDirection::TwoWay, any_link());
        let mut graph = SnapshotBuilder::with_nodes(6)
            .chain_through(&[0, 1, 2])
            .mutual(0, 3)
            .mutual(0, 4)
            .mutual(0, 5)
            .build();
        let nodes = Arc::make_mut(&mut graph.nodes);
        nodes[1].node_type = NodeType::User;
        nodes[3].enabled = false;
        nodes[4].node_type = NodeType::Marker;
        nodes[4].is_marker = true;
        nodes[5].node_type = NodeType::User;
        let enabled = [true; 6];
        let via_user = service_members(&graph, &enabled, &policy)
            .unwrap()
            .connected[2];
        let legacy = crate::analysis::sweep::backbone_service_state(
            &graph,
            &policy.links,
            &[false; 6],
            &[0],
            policy.direction,
        );
        assert!(legacy.connected[2]);
        Arc::make_mut(&mut graph.nodes)[1].node_type = NodeType::Repeater;
        let state = service_members(&graph, &enabled, &policy).unwrap();
        let via_repeater = state.connected[2];
        assert!(!via_user && via_repeater);
        assert_eq!(state.connected, [true, true, true, false, false, false]);
    }

    #[test]
    fn connected_service_roles_users_are_reachable_without_transit() {
        let mut graph = SnapshotBuilder::with_nodes(4)
            .mutual(0, 1)
            .mutual(1, 2)
            .directed(0, 3, 10.)
            .build();
        let nodes = Arc::make_mut(&mut graph.nodes);
        for i in [0, 1, 3] {
            nodes[i].node_type = NodeType::User;
        }
        let mut policy = ServicePolicy::mesh(vec![0], ServiceDirection::TwoWay, any_link());
        let reach =
            |policy: &ServicePolicy| graph_members(&graph, &[true; 4], policy).unwrap().connected;
        assert_eq!(reach(&policy), [true, true, false, false]);
        assert_eq!(
            service_members(&graph, &[true; 4], &policy)
                .unwrap()
                .connected_count,
            0
        );
        policy.direction = ServiceDirection::Downlink;
        assert_eq!(reach(&policy), [true, true, false, true]);
        policy.direction = ServiceDirection::Uplink;
        assert_eq!(reach(&policy), [true, true, false, false]);
        policy.forwarding = ForwardingRule::AllRadios;
        assert_eq!(reach(&policy), [true, true, true, false]);
        assert_eq!(
            graph_members(&graph, &[false, true, true, true], &policy)
                .unwrap()
                .connected_count,
            0
        );
    }

    #[test]
    fn connected_service_roles_split_hubs_and_asymmetry() {
        let graph = SnapshotBuilder::with_nodes(3)
            .directed(0, 1, 10.)
            .directed(1, 2, 10.)
            .build();
        let mut policy = ServicePolicy::mesh(vec![0, 2], ServiceDirection::TwoWay, any_link());
        assert!(
            service_members(&graph, &[true; 3], &policy)
                .unwrap()
                .connected[1]
        );
        let enabled = [true, true, false];
        assert!(
            !service_members(&graph, &enabled, &policy)
                .unwrap()
                .connected[1]
        );
        policy.direction = ServiceDirection::Downlink;
        assert!(
            service_members(&graph, &enabled, &policy)
                .unwrap()
                .connected[1]
        );
        policy.direction = ServiceDirection::Uplink;
        assert!(
            !service_members(&graph, &enabled, &policy)
                .unwrap()
                .connected[1]
        );
        policy.hubs.clear();
        assert!(service_members(&graph, &enabled, &policy).is_err());
        policy.objective = ServiceObjective::Local;
        assert_eq!(
            service_members(&graph, &enabled, &policy)
                .unwrap()
                .connected,
            [true, true, false]
        );
    }

    #[test]
    fn connected_service_roles_two_way_requires_same_serving_site() {
        let graph = SnapshotBuilder::with_nodes(3).mutual(0, 1).build();
        let mut policy = ServicePolicy::mesh(vec![0], ServiceDirection::TwoWay, any_link());
        let members = service_members(&graph, &[true; 3], &policy).unwrap();
        let mut index = CoverageIndex::new_empty(graph.revision, 3, 1);
        assert!(policy.site_masks(&graph, &index).is_err());
        let mask = |passes| {
            let mut bits = DenseBitSet::new(1);
            if passes {
                bits.set_bit(0);
            }
            Arc::new(bits)
        };
        index.downlink_masks = Some(vec![mask(true), mask(false), mask(true)]);
        index.uplink_masks = Some(vec![mask(false), mask(true), mask(true)]);
        index.two_way_masks[2] = mask(true);
        let serves = |policy: &ServicePolicy| {
            policy
                .site_masks(&graph, &index)
                .unwrap()
                .iter()
                .zip(&members.connected)
                .any(|(mask, &member)| member && mask.get_bit(0))
        };
        assert!(!serves(&policy));
        policy.direction = ServiceDirection::Downlink;
        assert!(serves(&policy));
        policy.direction = ServiceDirection::Uplink;
        assert!(serves(&policy));
        index.revision.0 += 1;
        assert!(policy.site_masks(&graph, &index).is_err());
    }
}
