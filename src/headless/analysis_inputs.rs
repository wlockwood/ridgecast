//! Atomic authored analysis-input edits. Never changes calculated links.
use super::Session;
use crate::analysis::{
    assumptions::{AnalysisProfile, DirectedLinkAssumption},
    facilities::{Facility, validate_inventory},
};

/// One edit to a session's authored analysis inputs. `clear_*` applies before the matching
/// replacement, so setting both leaves the replacement. `facilities: Some(vec![])` is an authored
/// empty inventory, which differs from `None` (no inventory supplied).
#[derive(Default)]
pub struct AnalysisInputsPatch {
    pub profile: Option<AnalysisProfile>,
    pub clear_profile: bool,
    pub facilities: Option<Vec<Facility>>,
    pub clear_inventory: bool,
    /// Per-link assumptions to insert; each replaces any existing entry for the same
    /// (source, target) pair.
    pub links: Vec<DirectedLinkAssumption>,
    /// (source, target) pairs whose assumptions are removed. Applied before `links`, so a pair
    /// listed in both ends up with the new assumption.
    pub remove_pairs: Vec<(u32, u32)>,
}

/// Applies `patch` to the session's config all-or-nothing: validation or limit failures return
/// `Err` and leave the session untouched. Marks the session dirty only if the config actually
/// changed, and returns the resulting inputs as JSON. Calculated links are never modified.
pub fn update(
    session: &mut Session,
    patch: AnalysisInputsPatch,
) -> Result<serde_json::Value, String> {
    if let Some(profile) = &patch.profile {
        profile.validate()?;
    }
    if let Some(facilities) = &patch.facilities {
        validate_inventory(facilities)?;
    }
    for link in &patch.links {
        link.validate()?;
        if session.mesh.get_node(link.source_id).is_none()
            || session.mesh.get_node(link.target_id).is_none()
        {
            return Err("link assumptions require existing source and target nodes".into());
        }
    }
    let before = session.mesh.config.clone();
    let mut config = before.clone();
    if patch.clear_profile {
        config.analysis_profile = None;
    }
    if let Some(profile) = patch.profile {
        config.analysis_profile = Some(profile);
    }
    if patch.clear_inventory {
        config.facilities = None;
    }
    if let Some(facilities) = patch.facilities {
        config.facilities = Some(facilities.into());
    }
    std::sync::Arc::make_mut(&mut config.directed_link_assumptions).retain(|link| {
        !patch
            .remove_pairs
            .contains(&(link.source_id, link.target_id))
    });
    for link in patch.links {
        std::sync::Arc::make_mut(&mut config.directed_link_assumptions).retain(|existing| {
            (existing.source_id, existing.target_id) != (link.source_id, link.target_id)
        });
        std::sync::Arc::make_mut(&mut config.directed_link_assumptions).push(link);
    }
    if config.directed_link_assumptions.len() > 100_000 {
        return Err("directed assumptions are limited to 100000 pairs".into());
    }
    std::sync::Arc::make_mut(&mut config.directed_link_assumptions)
        .sort_by_key(|v| (v.source_id, v.target_id));
    let changed = config != before;
    session.mesh.config = config;
    session.dirty |= changed;
    Ok(
        serde_json::json!({"changed":changed,"analysis_profile":session.mesh.config.analysis_profile,
        "facilities":session.mesh.config.facilities,"directed_link_assumptions":session.mesh.config.directed_link_assumptions}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::facilities::FacilityServiceMode;
    use crate::graph::{models::NodeProfile, routing::MeshNetwork};

    #[test]
    fn authored_input_snapshots_share_arrays_and_keep_serialized_arrays_compatible() {
        let mut mesh = MeshNetwork::new();
        mesh.config.directed_link_assumptions = vec![DirectedLinkAssumption {
            source_id: 1,
            target_id: 2,
            ..Default::default()
        }]
        .into();
        mesh.config.facilities = Some(Vec::new().into());
        let snapshot = mesh.config.clone();
        assert!(std::sync::Arc::ptr_eq(
            &snapshot.directed_link_assumptions,
            &mesh.config.directed_link_assumptions
        ));
        assert!(std::sync::Arc::ptr_eq(
            snapshot.facilities.as_ref().unwrap(),
            mesh.config.facilities.as_ref().unwrap()
        ));
        let value = serde_json::to_value(&snapshot).unwrap();
        assert!(value["directed_link_assumptions"].is_array());
        assert_eq!(value["facilities"], serde_json::json!([]));
        std::sync::Arc::make_mut(&mut mesh.config.directed_link_assumptions)[0].phy_rate_bps =
            Some(1200.0);
        assert_eq!(snapshot.directed_link_assumptions[0].phy_rate_bps, None);
        assert_eq!(
            mesh.config.directed_link_assumptions[0].phy_rate_bps,
            Some(1200.0)
        );
    }

    #[test]
    fn network_inputs_merge_and_compaction_remap_authored_pairs_and_facilities() {
        let mut into = MeshNetwork::new();
        into.add_node(NodeProfile {
            id: 1,
            name: "Existing".into(),
            ..Default::default()
        });
        into.next_node_id = 10;
        let mut incoming = MeshNetwork::new();
        for (id, name) in [(100, "A"), (200, "B")] {
            incoming.add_node(NodeProfile {
                id,
                name: name.into(),
                ..Default::default()
            });
        }
        incoming.config.directed_link_assumptions = vec![DirectedLinkAssumption {
            source_id: 100,
            target_id: 200,
            channel_id: Some("A".into()),
            phy_rate_bps: Some(1200.0),
            latency_ms: Some(0.0),
            ..Default::default()
        }]
        .into();
        incoming.config.facilities = Some(
            vec![Facility {
                id: "hospital".into(),
                name: "Hospital".into(),
                lat: 0.0,
                lon: 0.0,
                service: FacilityServiceMode::GraphNode { node_id: 200 },
            }]
            .into(),
        );
        let result =
            crate::graph::network_merge::merge_network(&mut into, incoming.to_state()).unwrap();
        assert_eq!(result.added_analysis_inputs, 2);
        assert_eq!(into.config.directed_link_assumptions[0].source_id, 10);
        assert_eq!(into.config.directed_link_assumptions[0].target_id, 11);
        into.clear_links();
        let state: crate::graph::routing::MeshState =
            serde_json::from_str(&serde_json::to_string(&into.to_state()).unwrap()).unwrap();
        let mut reopened = MeshNetwork::from_state(state);
        reopened.compact_node_ids();
        assert_eq!(reopened.config.directed_link_assumptions[0].source_id, 2);
        assert_eq!(reopened.config.directed_link_assumptions[0].target_id, 3);
        assert_eq!(
            reopened.config.directed_link_assumptions[0].phy_rate_bps,
            Some(1200.0)
        );
        assert!(matches!(
            reopened.config.facilities.as_ref().unwrap()[0].service,
            FacilityServiceMode::GraphNode { node_id: 3 }
        ));
    }

    #[test]
    fn network_inputs_merge_preserves_existing_pair_inputs_and_authored_empty_inventory() {
        let mut into = MeshNetwork::new();
        let mut incoming = MeshNetwork::new();
        for (local_id, imported_id, name) in [(1, 10, "Hill"), (2, 20, "Town")] {
            into.add_node(NodeProfile {
                id: local_id,
                name: name.into(),
                ..Default::default()
            });
            incoming.add_node(NodeProfile {
                id: imported_id,
                name: name.into(),
                ..Default::default()
            });
        }
        incoming.config.facilities = Some(Vec::new().into());
        incoming.config.directed_link_assumptions = vec![DirectedLinkAssumption {
            source_id: 10,
            target_id: 20,
            channel_id: Some("authored".into()),
            ..Default::default()
        }]
        .into();
        let result =
            crate::graph::network_merge::merge_network(&mut into, incoming.to_state()).unwrap();
        assert_eq!(result.added_nodes, 0);
        assert_eq!(result.added_analysis_inputs, 2);
        assert!(result.changed_network());
        assert_eq!(into.config.facilities, Some(Vec::new().into()));
        assert_eq!(into.config.directed_link_assumptions[0].source_id, 1);
        assert_eq!(into.config.directed_link_assumptions[0].target_id, 2);
    }

    #[test]
    fn network_inputs_invalid_edits_are_atomic_and_empty_inventory_is_authored() {
        let store = crate::headless::SessionStore::new();
        let id = store.create(None).unwrap();
        store
            .with_mut(&id, |session| {
                session.dirty = false;
                let before = session.mesh.config.clone();
                let bad = AnalysisInputsPatch {
                    profile: Some(AnalysisProfile {
                        name: "Changed".into(),
                        ..Default::default()
                    }),
                    facilities: Some(vec![Facility {
                        id: "bad".into(),
                        name: "Bad".into(),
                        lat: 95.0,
                        lon: 0.0,
                        service: FacilityServiceMode::GraphNode { node_id: 1 },
                    }]),
                    ..Default::default()
                };
                assert!(update(session, bad).is_err());
                assert_eq!(session.mesh.config, before);
                assert!(!session.dirty);
                let result = update(
                    session,
                    AnalysisInputsPatch {
                        facilities: Some(Vec::new()),
                        ..Default::default()
                    },
                )
                .unwrap();
                assert_eq!(result["facilities"], serde_json::json!([]));
                assert!(session.dirty);
                update(session, AnalysisInputsPatch::default()).unwrap();
                assert_eq!(session.mesh.config.facilities, Some(Vec::new().into()));
                update(
                    session,
                    AnalysisInputsPatch {
                        clear_inventory: true,
                        ..Default::default()
                    },
                )
                .unwrap();
                assert!(session.mesh.config.facilities.is_none());
            })
            .unwrap();
    }
}
