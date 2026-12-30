//! Named critical facilities and same-site RF service, resolved off the UI thread.
use super::{
    jobs::{AnalysisError, CancellationToken},
    snapshot::{NetworkSnapshot, NodeIx},
};
use crate::graph::{
    models::{NodeId, NodeProfile, ResolvedNodeProfile},
    routing::MeshNetwork,
};
use std::collections::HashSet;

/// A named place that needs service (hospital, EOC, ...), authored in the network config.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Facility {
    /// Unique within an inventory; 1..256 bytes.
    pub id: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub service: FacilityServiceMode,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
/// How a facility is judged to be served.
pub enum FacilityServiceMode {
    /// Served exactly when this network node has backbone service; no RF is computed.
    GraphNode { node_id: NodeId },
    /// Served when a network site that has backbone service also closes an RF link to a
    /// receiver placed at the facility's coordinates.
    RfPoint {
        /// Receiver radio; its position is overwritten with the facility's `lat`/`lon`.
        receiver: Box<NodeProfile>,
        /// Require the link to close in both directions. Defaults to true (also for older files).
        #[serde(default = "default_two_way")]
        two_way: bool,
    },
}
fn default_two_way() -> bool {
    true
}

/// Checks size limits, ID uniqueness, coordinates and receiver RF inputs. Imported JSON is
/// untrusted, so every bound here is enforced before any RF work.
pub fn validate_inventory(facilities: &[Facility]) -> Result<(), String> {
    if facilities.len() > 10_000 {
        return Err("facility inventory is limited to 10000 entries".into());
    }
    let mut ids = HashSet::new();
    for facility in facilities.iter() {
        if facility.id.trim().is_empty() || facility.id.len() > 256 || !ids.insert(&facility.id) {
            return Err("facility IDs must be unique and contain 1..256 bytes".into());
        }
        if facility.name.trim().is_empty() || facility.name.len() > 1024 {
            return Err("facility needs a name of at most 1024 bytes".into());
        }
        crate::headless::query::validate_coordinate(facility.lat, facility.lon)?;
        if let FacilityServiceMode::RfPoint { receiver, .. } = &facility.service {
            let resolved = receiver.resolve(None);
            if ![
                resolved.tx_power_dbm,
                resolved.rx_sensitivity_dbm,
                resolved.antenna_gain_dbi,
                resolved.system_loss_db,
                resolved.antenna_height_agl,
            ]
            .iter()
            .all(|v| v.is_finite())
                || !(0.0..=1000.0).contains(&resolved.antenna_height_agl)
            {
                return Err(format!(
                    "facility {} has invalid receiver RF inputs",
                    facility.id
                ));
            }
        }
    }
    Ok(())
}

/// Parses and validates a facility inventory; the 16 MiB cap is checked before parsing.
pub fn import_json(text: &str) -> Result<Vec<Facility>, String> {
    if text.len() > 16 * 1024 * 1024 {
        return Err("facility JSON exceeds 16 MiB".into());
    }
    let facilities: Vec<Facility> =
        serde_json::from_str(text).map_err(|e| format!("invalid facility JSON: {e}"))?;
    validate_inventory(&facilities)?;
    Ok(facilities)
}

/// Which network sites serve one facility, resolved once per analysis snapshot.
#[derive(Clone, Debug)]
pub struct FacilityCoverage {
    pub id: String,
    pub name: String,
    /// Graph attachments need the endpoint itself to be reachable. RF points
    /// instead depend on a site eligible to serve a separate receiver.
    pub graph_attachment: bool,
    /// Sites that definitely serve the facility; the facility is served when any is connected.
    pub serving_sites: Vec<NodeIx>,
    /// Sites whose RF path could not be evaluated. If one of these is connected and no serving
    /// site is, the facility's state is unknown rather than unserved.
    pub unknown_sites: Vec<NodeIx>,
    /// Set when the facility cannot be evaluated at all (missing node or receiver inputs).
    pub unavailable_reason: Option<String>,
}
/// Resolved coverage for a whole inventory, in inventory order.
#[derive(Clone, Debug, Default)]
pub struct FacilityIndex {
    pub facilities: Vec<FacilityCoverage>,
}

/// Presentation row for one facility. `Option<bool>` fields are `None` when service is unknown.
#[derive(Clone, Debug, serde::Serialize)]
pub struct FacilityStatus {
    pub id: String,
    pub name: String,
    pub baseline_served: Option<bool>,
    pub surviving_served: Option<bool>,
    pub baseline_serving_sites: Vec<NodeIx>,
    pub surviving_serving_sites: Vec<NodeIx>,
    pub unavailable_reason: Option<String>,
}

impl FacilityCoverage {
    /// `Some(true/false)` when known, `None` when it depends on an unevaluated site.
    fn served(&self, connected: &[bool]) -> Option<bool> {
        let is_connected = |ix: &NodeIx| connected.get(usize::from(*ix)).copied().unwrap_or(false);
        self.state_for(connected, self.serving_sites.iter().any(is_connected))
    }

    /// Three-valued service state: a known serving site wins; otherwise any unavailability or
    /// connected unknown site makes it unknown; otherwise it is definitely unserved.
    fn state_for(&self, connected: &[bool], known_service: bool) -> Option<bool> {
        let is_connected = |ix: &NodeIx| connected.get(usize::from(*ix)).copied().unwrap_or(false);
        if known_service {
            Some(true)
        } else if self.unavailable_reason.is_some() || self.unknown_sites.iter().any(is_connected) {
            None
        } else {
            Some(false)
        }
    }
}

impl FacilityIndex {
    /// Counts candidate service gains without allocating presentation rows or names.
    ///
    /// Returns `(available, gained)`: `available` is false if any facility's state is unknown in
    /// either graph; `gained` counts facilities unserved in `baseline` and served in `surviving`.
    #[cfg(test)]
    fn service_gain(&self, baseline: &[bool], surviving: &[bool]) -> (bool, usize) {
        let (unknown, gained) = self.gain_counts(baseline, surviving);
        (unknown == 0, gained)
    }

    pub(crate) fn gain_counts(&self, baseline: &[bool], surviving: &[bool]) -> (usize, usize) {
        let mut unknown = 0;
        let mut gained = 0;
        for facility in &self.facilities {
            let before = facility.served(baseline);
            let after = facility.served(surviving);
            unknown += usize::from(before.is_none() || after.is_none());
            gained += usize::from(before == Some(false) && after == Some(true));
        }
        (unknown, gained)
    }

    /// Per-facility service state under two connectivity vectors (indexed by `NodeIx`; missing
    /// entries count as disconnected). "Surviving" is the post-failure or post-addition graph.
    pub fn statuses(&self, baseline: &[bool], surviving: &[bool]) -> Vec<FacilityStatus> {
        self.facilities
            .iter()
            .map(|facility| {
                let sites = |connected: &[bool]| {
                    facility
                        .serving_sites
                        .iter()
                        .copied()
                        .filter(|&ix| connected.get(usize::from(ix)).copied().unwrap_or(false))
                        .collect::<Vec<_>>()
                };
                let before = sites(baseline);
                let after = sites(surviving);
                let baseline_served = facility.state_for(baseline, !before.is_empty());
                let surviving_served = facility.state_for(surviving, !after.is_empty());
                FacilityStatus {
                    id: facility.id.clone(),
                    name: facility.name.clone(),
                    baseline_served,
                    surviving_served,
                    baseline_serving_sites: before,
                    surviving_serving_sites: after,
                    unavailable_reason: facility.unavailable_reason.clone().or_else(|| {
                        (baseline_served.is_none() || surviving_served.is_none())
                            .then(|| "One or more connected sites have unavailable RF paths".into())
                    }),
                }
            })
            .collect()
    }
}

/// CSV of facility service. Site lists contain semicolon-separated project IDs. Unknown states are
/// empty cells. Write errors are swallowed and yield a truncated or empty string.
pub fn export_service_csv(rows: &[FacilityStatus], project_ids: &[NodeId]) -> String {
    let mut writer = csv::Writer::from_writer(Vec::new());
    let _ = writer.write_record([
        "facility_id",
        "facility_name",
        "baseline_served",
        "surviving_served",
        "baseline_sites",
        "surviving_sites",
        "unavailable_reason",
    ]);
    for row in rows {
        let _ = writer.write_record(service_csv_row(row, project_ids));
    }
    String::from_utf8(writer.into_inner().unwrap_or_default()).unwrap_or_default()
}

/// Resolve dense indices against the project ID table frozen with the analysis.
/// Leave a list blank if its identities cannot all be resolved.
pub fn service_csv_row(row: &FacilityStatus, project_ids: &[NodeId]) -> [String; 7] {
    let state = |value: Option<bool>| value.map(|v| v.to_string()).unwrap_or_default();

    let sites = |values: &[NodeIx]| {
        let Some(mut ids) = values
            .iter()
            .map(|&ix| project_ids.get(usize::from(ix)).copied())
            .collect::<Option<Vec<_>>>()
        else {
            return String::new();
        };
        ids.sort_unstable();
        ids.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(";")
    };
    [
        row.id.clone(),
        row.name.clone(),
        state(row.baseline_served),
        state(row.surviving_served),
        sites(&row.baseline_serving_sites),
        sites(&row.surviving_serving_sites),
        row.unavailable_reason.clone().unwrap_or_default(),
    ]
}

/// Both desktop and headless studies must compare facility paths with the
/// effective policy floor, including its rounding to tenths of a dB.
pub fn resolve_inventory_for_policy(
    mesh: &MeshNetwork,
    snapshot: &NetworkSnapshot,
    policy: &super::snapshot::LinkPolicy,
    cancel: &CancellationToken,
    evaluate: impl FnMut(&ResolvedNodeProfile, &ResolvedNodeProfile) -> Result<(f64, f64), String>,
) -> Result<Option<FacilityIndex>, AnalysisError> {
    resolve_inventory(
        mesh,
        snapshot,
        f64::from(policy.minimum_margin_db_tenths) / 10.,
        cancel,
        evaluate,
    )
}

/// The caller supplies the shared RF evaluator and immutable resolved radios.
/// Both budgets must pass for one site; independently strongest sites do not qualify.
///
/// `evaluate(transmitter, receiver)` returns `(forward, reverse)` margins in dB, compared with
/// `threshold_db`; an `Err` or non-finite value marks that site unknown. It runs once per
/// enabled site per RF facility, so call this from a worker thread. Returns `Ok(None)` when no
/// inventory is configured (distinct from an empty inventory), and `Canceled` if the token fires.
pub fn resolve_inventory(
    mesh: &MeshNetwork,
    snapshot: &NetworkSnapshot,
    threshold_db: f64,
    cancel: &CancellationToken,
    mut evaluate: impl FnMut(&ResolvedNodeProfile, &ResolvedNodeProfile) -> Result<(f64, f64), String>,
) -> Result<Option<FacilityIndex>, AnalysisError> {
    let Some(facilities) = &mesh.config.facilities else {
        return Ok(None);
    };
    validate_inventory(facilities).map_err(AnalysisError::InvalidInput)?;
    let mut index = FacilityIndex::default();
    for facility in facilities.iter() {
        cancel.check()?;
        let mut coverage = FacilityCoverage {
            id: facility.id.clone(),
            name: facility.name.clone(),
            graph_attachment: matches!(facility.service, FacilityServiceMode::GraphNode { .. }),
            serving_sites: Vec::new(),
            unknown_sites: Vec::new(),
            unavailable_reason: None,
        };
        match &facility.service {
            FacilityServiceMode::GraphNode { node_id } => {
                // Present in the mesh but absent from the snapshot (disabled, marker) leaves
                // the facility with no serving site: unserved, not unavailable.
                if let Some(node) = snapshot
                    .nodes
                    .iter()
                    .find(|node| node.project_id == *node_id)
                {
                    coverage.serving_sites.push(node.ix);
                } else if mesh.get_node(*node_id).is_none() {
                    coverage.unavailable_reason =
                        Some(format!("attached node {node_id} is missing"));
                }
            }
            FacilityServiceMode::RfPoint { receiver, two_way } => {
                if receiver
                    .system_id
                    .as_ref()
                    .is_some_and(|id| mesh.get_system(id).is_none())
                {
                    coverage.unavailable_reason = Some("receiver system profile is missing".into());
                } else if receiver.system_id.is_none()
                    && [
                        receiver.tx_power_dbm,
                        receiver.rx_sensitivity_dbm,
                        receiver.antenna_height_agl,
                        receiver.antenna_gain_dbi,
                        receiver.system_loss_db,
                    ]
                    .iter()
                    .any(Option::is_none)
                {
                    coverage.unavailable_reason = Some(
                        "receiver needs explicit power, sensitivity, height, gain and system loss, or a saved system profile".into(),
                    );
                } else {
                    let mut profile = (**receiver).clone();
                    profile.lat = facility.lat;
                    profile.lon = facility.lon;
                    let receiver = crate::headless::link::resolve_against(mesh, &profile);
                    for site in snapshot.nodes.iter().filter(|node| node.enabled) {
                        cancel.check()?;
                        let Some(transmitter) = mesh.resolve_node(site.project_id) else {
                            coverage.unknown_sites.push(site.ix);
                            continue;
                        };
                        match evaluate(&transmitter, &receiver) {
                            Ok((forward, reverse))
                                if forward.is_finite() && (!*two_way || reverse.is_finite()) =>
                            {
                                if forward >= threshold_db && (!*two_way || reverse >= threshold_db)
                                {
                                    coverage.serving_sites.push(site.ix);
                                }
                            }
                            _ => coverage.unknown_sites.push(site.ix),
                        }
                    }
                }
            }
        }
        index.facilities.push(coverage);
    }
    Ok(Some(index))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::{
        builder::{SnapshotOptions, build_snapshot},
        fixtures::SnapshotBuilder,
    };

    #[test]
    fn allocation_free_gain_preserves_known_unknown_and_missing_sites() {
        for reason in [None, Some("missing terrain".to_string())] {
            let index = FacilityIndex {
                facilities: vec![FacilityCoverage {
                    id: "hospital".into(),
                    graph_attachment: false,
                    name: "Hospital".into(),
                    serving_sites: vec![0, 2, 9],
                    unknown_sites: vec![1, 3, 10],
                    unavailable_reason: reason,
                }],
            };
            for before in 0..16u8 {
                for after in 0..16u8 {
                    let baseline: Vec<_> = (0..4).map(|i| before & (1 << i) != 0).collect();
                    let surviving: Vec<_> = (0..4).map(|i| after & (1 << i) != 0).collect();
                    let rows = index.statuses(&baseline, &surviving);
                    let expected = (
                        rows.iter()
                            .all(|r| r.baseline_served.is_some() && r.surviving_served.is_some()),
                        rows.iter()
                            .filter(|r| {
                                r.baseline_served == Some(false) && r.surviving_served == Some(true)
                            })
                            .count(),
                    );
                    assert_eq!(index.service_gain(&baseline, &surviving), expected);
                    let state = |mask: u8| {
                        if mask & 0b0101 != 0 {
                            Some(true)
                        } else if index.facilities[0].unavailable_reason.is_some()
                            || mask & 0b1010 != 0
                        {
                            None
                        } else {
                            Some(false)
                        }
                    };
                    assert_eq!(rows[0].baseline_served, state(before));
                    assert_eq!(rows[0].surviving_served, state(after));
                }
            }
        }
        assert_eq!(FacilityIndex::default().service_gain(&[], &[]), (true, 0));
    }

    #[test]
    fn different_strongest_sites_cannot_supply_two_way_service() {
        let mut mesh = MeshNetwork::new();
        for id in 1..=2 {
            mesh.add_node(NodeProfile {
                id,
                ..NodeProfile::default()
            });
        }
        mesh.config.facilities = Some(
            vec![Facility {
                id: "hospital".into(),
                name: "Hospital".into(),
                lat: 47.0,
                lon: -122.0,
                service: FacilityServiceMode::RfPoint {
                    receiver: Box::new(NodeProfile {
                        tx_power_dbm: Some(20.0),
                        rx_sensitivity_dbm: Some(-110.0),
                        antenna_height_agl: Some(2.0),
                        antenna_gain_dbi: Some(0.0),
                        system_loss_db: Some(0.0),
                        ..Default::default()
                    }),
                    two_way: true,
                },
            }]
            .into(),
        );
        let (snapshot, _) = build_snapshot(&mesh, &SnapshotOptions::default());
        let policy = crate::analysis::builder::margin_policy(2.54);
        let borderline = resolve_inventory_for_policy(
            &mesh,
            &snapshot,
            &policy,
            &CancellationToken::new(),
            |site, _| Ok((2.52, if site.id == 1 { 2.52 } else { 2.49 })),
        )
        .unwrap()
        .unwrap();
        assert_eq!(borderline.facilities[0].serving_sites, [0]);
        let resolve = |two_way| {
            let FacilityServiceMode::RfPoint { two_way: value, .. } =
                &mut std::sync::Arc::make_mut(mesh.config.facilities.as_mut().unwrap())[0].service
            else {
                unreachable!()
            };
            *value = two_way;
            resolve_inventory(
                &mesh,
                &snapshot,
                10.0,
                &CancellationToken::new(),
                |site, _| {
                    if site.id == 1 {
                        Ok((10.0, 9.0))
                    } else {
                        Ok((9.0, 10.0))
                    }
                },
            )
            .unwrap()
            .unwrap()
        };
        let mut resolve = resolve;
        assert_eq!(
            resolve(true).statuses(&[true, true], &[true, true])[0].baseline_served,
            Some(false)
        );
        assert_eq!(
            resolve(false).statuses(&[true, true], &[false, true])[0].baseline_served,
            Some(true)
        );
        assert_eq!(
            resolve(false).statuses(&[true, true], &[false, true])[0].surviving_served,
            Some(false)
        );
    }
    #[test]
    fn known_empty_inventory_and_unavailable_rf_are_different() {
        let graph = SnapshotBuilder::with_nodes(1).backbone(0).build();
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 0,
            ..NodeProfile::default()
        });
        assert!(
            resolve_inventory(&mesh, &graph, 0.0, &CancellationToken::new(), |_, _| Ok((
                0.0, 0.0
            )))
            .unwrap()
            .is_none()
        );
        mesh.config.facilities = Some(Vec::new().into());
        assert!(
            resolve_inventory(&mesh, &graph, 0.0, &CancellationToken::new(), |_, _| Ok((
                0.0, 0.0
            )))
            .unwrap()
            .unwrap()
            .facilities
            .is_empty()
        );
        mesh.config.facilities = Some(
            vec![Facility {
                id: "a".into(),
                name: "A".into(),
                lat: 0.0,
                lon: 0.0,
                service: FacilityServiceMode::RfPoint {
                    receiver: Box::default(),
                    two_way: true,
                },
            }]
            .into(),
        );
        let result = resolve_inventory(&mesh, &graph, 0.0, &CancellationToken::new(), |_, _| {
            Err("no terrain".into())
        })
        .unwrap()
        .unwrap();
        assert_eq!(result.statuses(&[true], &[true])[0].baseline_served, None);
        let result = resolve_inventory(&mesh, &graph, 0.0, &CancellationToken::new(), |_, _| {
            panic!("missing receiver inputs must not reach RF evaluation")
        })
        .unwrap()
        .unwrap();
        assert_eq!(result.statuses(&[true], &[true])[0].baseline_served, None);
        let FacilityServiceMode::RfPoint { receiver, .. } =
            &mut std::sync::Arc::make_mut(mesh.config.facilities.as_mut().unwrap())[0].service
        else {
            unreachable!()
        };
        **receiver = NodeProfile {
            tx_power_dbm: Some(20.0),
            rx_sensitivity_dbm: Some(-110.0),
            antenna_height_agl: Some(2.0),
            antenna_gain_dbi: Some(0.0),
            system_loss_db: Some(0.0),
            ..Default::default()
        };
        let result = resolve_inventory(&mesh, &graph, 0.0, &CancellationToken::new(), |_, _| {
            Err("no terrain".into())
        })
        .unwrap()
        .unwrap();
        assert_eq!(result.facilities[0].unknown_sites, vec![0]);
        assert_eq!(result.statuses(&[true], &[true])[0].baseline_served, None);
    }
}
