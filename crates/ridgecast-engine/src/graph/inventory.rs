//! Case-sensitive inventory identity belongs to local project nodes. A refresh
//! edits reviewed fields only, without matching by name, coordinates or order.
use super::{
    models::{NodeId, NodeProfile},
    routing::MeshNetwork,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const MAX_ROWS: usize = 2048;
pub const MAX_PROJECT_NODES: usize = 16_384;
pub const MAX_COLUMNS: usize = 32;
pub const MAX_TEXT: usize = 512;
pub const MAX_BYTES: usize = 4 * 1024 * 1024;
pub type ImportError = String;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalKey {
    #[serde(deserialize_with = "key_part")]
    pub source: String,
    #[serde(deserialize_with = "key_part")]
    pub value: String,
}

fn valid_part(s: &str) -> bool {
    s.len() <= 128 && !s.trim().is_empty() && !s.contains(char::is_control)
}

fn key_part<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    struct Part;
    impl serde::de::Visitor<'_> for Part {
        type Value = String;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a nonblank inventory source or ID of up to 128 bytes")
        }
        fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<String, E> {
            valid_part(s)
                .then(|| s.to_owned())
                .ok_or_else(|| E::custom("Invalid inventory source or ID"))
        }
    }
    d.deserialize_str(Part)
}

/// Keep the profile serializer private by default, including profiles inside
/// alternatives, decision sheets, facility receivers and radio exports.
pub(super) fn project_nodes<S: serde::Serializer>(
    nodes: &[NodeProfile],
    s: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Local<'a> {
        #[serde(flatten)]
        node: &'a NodeProfile,
        #[serde(skip_serializing_if = "Option::is_none")]
        external_key: Option<&'a ExternalKey>,
    }
    s.collect_seq(nodes.iter().map(|node| Local {
        node,
        external_key: node.external_key.as_ref(),
    }))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct InventoryRow {
    pub key: ExternalKey,
    /// Explicit legacy link, never inferred from another field.
    pub legacy_id: Option<NodeId>,
    pub lat: f64,
    pub lon: f64,
    /// None preserves the name. An explicit empty string clears it.
    pub name: Option<String>,
    /// Absent keys stay local. A mapped None explicitly removes a value.
    pub attributes: BTreeMap<String, Option<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Unchanged,
    Update,
    New,
    Missing,
    Conflict,
}

pub struct ReviewRow {
    pub key: ExternalKey,
    pub kind: Kind,
    pub reason: &'static str,
    pub before: Option<Box<NodeProfile>>,
    pub after: Option<Box<NodeProfile>>,
}

pub struct InventoryReview {
    rows: Vec<ReviewRow>,
    remaining: usize,
}

#[derive(Default)]
pub struct InventoryDelta {
    adds: Vec<NodeProfile>,
    updates: Vec<(NodeProfile, NodeProfile)>,
}

fn checkpoint(canceled: &dyn Fn() -> bool) -> Result<(), String> {
    if canceled() {
        Err("Inventory refresh canceled.".into())
    } else {
        Ok(())
    }
}

/// Duplicate identities map to None. Every claimant is ambiguous, even the first.
pub fn index_keys<'a>(
    nodes: impl Iterator<Item = &'a NodeProfile>,
) -> HashMap<&'a ExternalKey, Option<NodeId>> {
    let mut map = HashMap::new();
    for node in nodes {
        index_binding(&mut map, node);
    }
    map
}

fn index_binding<'a>(map: &mut HashMap<&'a ExternalKey, Option<NodeId>>, node: &'a NodeProfile) {
    if let Some(key) = &node.external_key {
        map.entry(key)
            .and_modify(|v| *v = None)
            .or_insert(Some(node.id));
    }
}

fn current_bindings<'a>(
    network: &'a MeshNetwork,
    canceled: &dyn Fn() -> bool,
) -> Result<HashMap<&'a ExternalKey, Option<NodeId>>, ImportError> {
    let mut keys = HashMap::new();
    for node in network.nodes() {
        checkpoint(canceled)?;
        index_binding(&mut keys, node);
    }
    Ok(keys)
}

pub fn preview_refresh(
    network: &MeshNetwork,
    rows: &[InventoryRow],
) -> Result<InventoryReview, ImportError> {
    preview_cancellable(network, rows, &|| false)
}

/// A missing authored reference must not silently start pointing to a new
/// inventory site. Rebuild on the worker for both review and publication.
fn reserved_ids(
    network: &MeshNetwork,
    canceled: &dyn Fn() -> bool,
) -> Result<HashSet<NodeId>, ImportError> {
    use crate::analysis::{alternative::SiteEdit, facilities::FacilityServiceMode};
    let mut reserved = HashSet::from([0]);
    for node in network.nodes() {
        checkpoint(canceled)?;
        reserved.extend(node.antenna_azimuth_target_id);
    }
    for system in network.systems.values() {
        checkpoint(canceled)?;
        reserved.extend(system.antenna_azimuth_target_id);
    }
    for link in network.config.directed_link_assumptions.iter() {
        checkpoint(canceled)?;
        reserved.extend([link.source_id, link.target_id]);
    }
    for facility in network
        .config
        .facilities
        .iter()
        .flat_map(|entries| entries.iter())
    {
        checkpoint(canceled)?;
        match &facility.service {
            FacilityServiceMode::GraphNode { node_id } => {
                reserved.insert(*node_id);
            }
            FacilityServiceMode::RfPoint { receiver, .. } => {
                reserved.extend(receiver.antenna_azimuth_target_id)
            }
        }
    }
    for option in network.config.alternatives.iter() {
        for edit in &option.edits {
            checkpoint(canceled)?;
            match edit {
                SiteEdit::Change { id, .. } => {
                    reserved.insert(*id);
                }
                SiteEdit::Add { node } => reserved.extend(node.antenna_azimuth_target_id),
            }
        }
    }
    if let Some(workspace) = &network.config.coverage_workspace {
        reserved.extend(workspace.test_node.antenna_azimuth_target_id);
        for id in workspace
            .selected_nodes
            .iter()
            .chain(&workspace.selection_order)
        {
            checkpoint(canceled)?;
            reserved.insert(*id);
        }
    }
    Ok(reserved)
}

fn capacity_error(remaining: usize) -> String {
    format!(
        "Select at most {remaining} new sites to stay within the 16,384-node inventory limit. Existing sites can still be updated."
    )
}

pub fn preview_cancellable(
    network: &MeshNetwork,
    rows: &[InventoryRow],
    canceled: &dyn Fn() -> bool,
) -> Result<InventoryReview, ImportError> {
    if rows.is_empty() || rows.len() > MAX_ROWS || network.node_count() > MAX_PROJECT_NODES {
        return Err(format!(
            "Use 1–{MAX_ROWS} rows in a project with up to 16,384 nodes."
        ));
    }
    let mut input = HashSet::new();
    let mut duplicate = HashSet::new();
    let mut sources = HashSet::new();
    let mut claims = HashSet::new();
    let mut collisions = HashSet::new();
    let mut bytes = 0usize;
    for row in rows {
        checkpoint(canceled)?;
        if !valid_part(&row.key.source)
            || !valid_part(&row.key.value)
            || !(-90.0..=90.).contains(&row.lat)
            || !(-180.0..=180.).contains(&row.lon)
            || row.name.as_ref().is_some_and(|s| s.len() > MAX_TEXT)
            || row.attributes.len() > MAX_COLUMNS
        {
            return Err("Check inventory coordinates, name, source and external ID limits.".into());
        }
        for (key, value) in &row.attributes {
            if !valid_part(key) || value.as_ref().is_some_and(|s| s.len() > MAX_TEXT) {
                return Err("Check inventory attribute names and value limits.".into());
            }
            bytes += key.len() + value.as_ref().map_or(0, String::len);
            if bytes > MAX_BYTES {
                return Err("Mapped inventory attributes exceed 4 MiB.".into());
            }
        }
        sources.insert(&row.key.source);
        if !input.insert(&row.key) {
            duplicate.insert(&row.key);
        }
        if let Some(id) = row.legacy_id
            && !claims.insert(id)
        {
            collisions.insert(id);
        }
    }
    let existing = current_bindings(network, canceled)?;
    let mut allocator = network.graph_edit_snapshot();
    let mut reserved: Option<HashSet<NodeId>> = None;
    let mut review = InventoryReview {
        rows: Vec::new(),
        remaining: MAX_PROJECT_NODES - network.node_count(),
    };
    for row in rows {
        checkpoint(canceled)?;
        let mut result = ReviewRow {
            key: row.key.clone(),
            kind: Kind::Conflict,
            reason: "",
            before: None,
            after: None,
        };
        let matched = existing.get(&row.key).copied();
        let prior = matched
            .flatten()
            .or(row.legacy_id)
            .and_then(|id| network.get_node(id));
        result.reason = if duplicate.contains(&row.key) {
            "Duplicate key in table"
        } else if matched == Some(None) {
            "Duplicate key in project"
        } else if row.legacy_id.is_some_and(|id| collisions.contains(&id)) {
            "Multiple rows claim one legacy node"
        } else if let Some(id) = row.legacy_id
            && prior.is_none_or(|n| {
                n.id != id || n.external_key.as_ref().is_some_and(|k| k != &row.key)
            })
        {
            "Legacy node missing or binding disagrees"
        } else if prior
            .is_some_and(|n| n.radio.site.is_some() && (n.lat, n.lon) != (row.lat, row.lon))
        {
            "Move grouped radios together in the Node Editor"
        } else {
            let mut next = if let Some(before) = prior {
                result.before = Some(Box::new(before.clone()));
                before.clone()
            } else {
                let reserved = match &reserved {
                    Some(ids) => ids,
                    None => reserved.insert(reserved_ids(network, canceled)?),
                };
                let id = loop {
                    checkpoint(canceled)?;
                    let id = allocator.try_generate_node_id()?;
                    if !reserved.contains(&id) {
                        break id;
                    }
                };
                NodeProfile {
                    id,
                    ..Default::default()
                }
            };
            next.external_key = Some(row.key.clone());
            (next.lat, next.lon) = (row.lat, row.lon);
            if let Some(name) = &row.name {
                next.name.clone_from(name);
            }
            for (key, value) in &row.attributes {
                if let Some(value) = value {
                    next.attributes.insert(key.clone(), value.clone());
                } else {
                    next.attributes.remove(key);
                }
            }
            result.kind = match prior {
                None => Kind::New,
                Some(node) if node == &next => Kind::Unchanged,
                Some(_) => Kind::Update,
            };
            result.after = Some(Box::new(next));
            if prior.is_some_and(|n| n.external_key.is_none()) {
                "Link legacy node"
            } else {
                ""
            }
        };
        review.rows.push(result);
    }
    for node in network.nodes() {
        checkpoint(canceled)?;
        if let Some(key) = &node.external_key
            && !input.contains(key)
            && sources.contains(&key.source)
        {
            let ambiguous = existing[key].is_none();
            review.rows.push(ReviewRow {
                key: key.clone(),
                kind: if ambiguous {
                    Kind::Conflict
                } else {
                    Kind::Missing
                },
                reason: if ambiguous {
                    "Duplicate key in project"
                } else {
                    "Keep this node"
                },
                before: Some(Box::new(node.clone())),
                after: None,
            });
        }
    }
    Ok(review)
}

impl InventoryReview {
    pub fn remaining_capacity(&self) -> usize {
        self.remaining
    }
    pub fn rows(&self) -> &[ReviewRow] {
        &self.rows
    }
    pub fn selected(&self, selected: &[bool]) -> Result<InventoryDelta, ImportError> {
        self.selected_cancellable(selected, &|| false)
    }
    pub fn selected_cancellable(
        &self,
        selected: &[bool],
        canceled: &dyn Fn() -> bool,
    ) -> Result<InventoryDelta, ImportError> {
        if selected.len() != self.rows.len() {
            return Err("Review selection changed.".into());
        }
        let mut delta = InventoryDelta::default();
        for (row, &chosen) in self.rows.iter().zip(selected) {
            checkpoint(canceled)?;
            if chosen {
                match (&row.kind, &row.before, &row.after) {
                    (Kind::New, None, Some(node)) => {
                        if delta.adds.len() >= self.remaining {
                            return Err(capacity_error(self.remaining));
                        }
                        delta.adds.push(*node.clone());
                    }
                    (Kind::Update, Some(before), Some(after)) => {
                        delta.updates.push((*before.clone(), *after.clone()))
                    }
                    _ => return Err("Only new and updated nodes can be selected.".into()),
                }
            }
        }
        Ok(delta)
    }
}

impl InventoryDelta {
    pub fn apply(&self, network: &mut MeshNetwork) -> Result<(), ImportError> {
        self.apply_cancellable(network, &|| false)
    }
    pub fn apply_cancellable(
        &self,
        network: &mut MeshNetwork,
        canceled: &dyn Fn() -> bool,
    ) -> Result<(), ImportError> {
        checkpoint(canceled)?;
        if network.node_count().saturating_add(self.adds.len()) > MAX_PROJECT_NODES {
            return Err(capacity_error(
                MAX_PROJECT_NODES.saturating_sub(network.node_count()),
            ));
        }
        let reserved = if self.adds.is_empty() {
            HashSet::new()
        } else {
            reserved_ids(network, canceled)?
        };
        let current = current_bindings(network, canceled)?;
        let mut staged = network.clone();
        for (before, after) in &self.updates {
            checkpoint(canceled)?;
            if network.get_node(before.id) != Some(before)
                || after
                    .external_key
                    .as_ref()
                    .and_then(|k| current.get(k))
                    .copied()
                    != before.external_key.as_ref().map(|_| Some(before.id))
            {
                return Err("Project binding or site changed. Review again.".into());
            }
            staged.update_node(after.id, after.clone());
        }
        for node in &self.adds {
            checkpoint(canceled)?;
            if node.id < network.next_node_id
                || reserved.contains(&node.id)
                || network.get_node(node.id).is_some()
                || node
                    .external_key
                    .as_ref()
                    .is_some_and(|k| current.contains_key(k))
            {
                return Err("New site or binding collision. Review again.".into());
            }
            staged.next_node_id = staged.next_node_id.max(node.id + 1);
            staged.add_node(node.clone());
        }
        checkpoint(canceled)?;
        *network = staged;
        Ok(())
    }
    pub fn into_parts(self) -> (Vec<NodeProfile>, Vec<(NodeProfile, NodeProfile)>) {
        (self.adds, self.updates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::DirectedLink;

    fn row(value: &str) -> InventoryRow {
        InventoryRow {
            key: ExternalKey {
                source: "county".into(),
                value: value.into(),
            },
            name: Some("Hill".into()),
            lat: 10.0,
            lon: 20.0,
            ..Default::default()
        }
    }

    #[test]
    fn inventory_preserves_missing_coverage_selection_on_replay() {
        use crate::headless::{CoverageRequest, Session, SessionId};
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            ..Default::default()
        });
        mesh.next_node_id = 2;
        mesh.config.coverage_workspace = Some(crate::coverage_workspace::CoverageWorkspace {
            selected_nodes: vec![2],
            selection_order: vec![3],
            ..Default::default()
        });
        let delta = preview_refresh(&mesh, &[row("new")])
            .unwrap()
            .selected(&[true])
            .unwrap();
        assert_eq!(delta.adds[0].id, 4);
        for ordered in [false, true] {
            let mut changed = mesh.clone();
            let workspace = changed.config.coverage_workspace.as_mut().unwrap();
            if ordered {
                workspace.selection_order.push(4)
            } else {
                workspace.selected_nodes.push(4)
            }
            assert!(delta.apply(&mut changed).is_err());
            assert_eq!(changed.node_count(), 1);
            assert_eq!(changed.next_node_id, 2);
        }
        delta.apply(&mut mesh).unwrap();
        assert!(mesh.get_node(2).is_none() && mesh.get_node(3).is_none());
        assert_eq!(
            mesh.get_node(4).unwrap().external_key.as_ref(),
            Some(&row("new").key)
        );
        let session = Session {
            id: SessionId::from_client_string("inventory"),
            origin: None,
            migrated_on_load: false,
            dirty: false,
            mesh,
            solve_generation: 0,
        };
        assert!(CoverageRequest::from_project(&session).is_err());
    }

    #[test]
    fn inventory_dangling_references_survive_new_rows_and_late_changes() {
        use crate::analysis::{
            assumptions::DirectedLinkAssumption,
            facilities::{Facility, FacilityServiceMode},
        };
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            antenna_azimuth_target_id: Some(2),
            ..Default::default()
        });
        mesh.next_node_id = 2;
        mesh.systems_mut()
            .values_mut()
            .next()
            .unwrap()
            .antenna_azimuth_target_id = Some(3);
        mesh.config.directed_link_assumptions = vec![DirectedLinkAssumption {
            source_id: 4,
            target_id: 5,
            ..Default::default()
        }]
        .into();
        mesh.config.facilities = Some(
            vec![Facility {
                id: "clinic".into(),
                name: "Clinic".into(),
                lat: 0.,
                lon: 0.,
                service: FacilityServiceMode::GraphNode { node_id: 6 },
            }]
            .into(),
        );
        let delta = preview_refresh(&mesh, &[row("new")])
            .unwrap()
            .selected(&[true])
            .unwrap();
        assert_eq!(delta.adds[0].id, 7);
        let mut changed = mesh.clone();
        std::sync::Arc::make_mut(&mut changed.config.directed_link_assumptions)[0].target_id = 7;
        assert!(delta.apply(&mut changed).is_err());
        assert_eq!(changed.node_count(), 1);
        assert_eq!(changed.next_node_id, 2);
        delta.apply(&mut mesh).unwrap();
        assert_eq!(mesh.get_node(1).unwrap().antenna_azimuth_target_id, Some(2));
        assert!((2..=6).all(|id| mesh.get_node(id).is_none()));
        assert_eq!(
            mesh.get_node(7).unwrap().external_key.as_ref(),
            Some(&row("new").key)
        );
    }

    #[test]
    fn inventory_partial_selection_at_project_limit_is_repeatable() {
        let mut mesh = MeshNetwork::new();
        for id in 1..=16_383 {
            mesh.add_node(NodeProfile {
                id,
                ..Default::default()
            });
        }
        let rows = [row("one"), row("two")];
        let review = preview_refresh(&mesh, &rows).unwrap();
        let both = review
            .selected(&[true, true])
            .and_then(|delta| delta.apply(&mut mesh));
        assert!(both.is_err());
        assert_eq!(mesh.node_count(), 16_383);
        let one = review.selected(&[true, false]).unwrap();
        let two = review.selected(&[false, true]).unwrap();
        one.apply(&mut mesh).unwrap();
        assert_eq!(mesh.node_count(), 16_384);
        assert!(two.apply(&mut mesh).is_err());
        let repeat = preview_refresh(&mesh, &rows).unwrap();
        assert_eq!(repeat.rows()[0].kind, Kind::Unchanged);
        assert!(repeat.selected(&[false, true]).is_err());
        let update = InventoryRow {
            name: Some("Moved".into()),
            ..row("one")
        };
        let changed = preview_refresh(&mesh, std::slice::from_ref(&update)).unwrap();
        changed.selected(&[true]).unwrap().apply(&mut mesh).unwrap();
        assert_eq!(
            preview_refresh(&mesh, &[update]).unwrap().rows()[0].kind,
            Kind::Unchanged
        );
    }

    #[test]
    fn inventory_limit_preview_and_cancellation() {
        let rows: Vec<_> = (0..MAX_ROWS).map(|i| row(&i.to_string())).collect();
        let mut mesh = MeshNetwork::new();
        let start = std::time::Instant::now();
        let review = preview_refresh(&mesh, &rows).unwrap();
        review
            .selected(&vec![true; MAX_ROWS])
            .unwrap()
            .apply(&mut mesh)
            .unwrap();
        let elapsed = start.elapsed();
        let start = std::time::Instant::now();
        let review = preview_refresh(&mesh, &rows).unwrap();
        let repeated = start.elapsed();
        assert!(review.rows.iter().all(|r| r.kind == Kind::Unchanged));
        let polls = std::cell::Cell::new(0usize);
        let canceled = std::cell::Cell::new(None);
        assert!(
            preview_cancellable(&mesh, &rows, &|| {
                polls.set(polls.get() + 1);
                if polls.get() >= MAX_ROWS * 2 + 128 {
                    if canceled.get().is_none() {
                        canceled.set(Some(std::time::Instant::now()))
                    }
                    true
                } else {
                    false
                }
            })
            .is_err()
        );
        eprintln!(
            "Inventory {MAX_ROWS} rows add {elapsed:?}, repeat {repeated:?}, cancel {:?}",
            canceled.get().unwrap().elapsed()
        );
    }

    #[test]
    fn inventory_local_project_and_namespaces() {
        let mut mesh = MeshNetwork::new();
        let mut other = row("A");
        other.key.source = "County".into();
        let rows = [row("a"), row("A"), other];
        let delta = preview_refresh(&mesh, &rows)
            .unwrap()
            .selected(&[true; 3])
            .unwrap();
        delta.apply(&mut mesh).unwrap();
        for json in [true, false] {
            let file =
                crate::network_file::serialize_network_state(&mesh.to_state(), json).unwrap();
            let (loaded, _) = crate::network_file::deserialize_network_state(&file, json).unwrap();
            let review = preview_refresh(&loaded, &rows).unwrap();
            assert_eq!(review.rows.len(), 3);
            assert!(review.rows.iter().all(|r| r.kind == Kind::Unchanged));
            assert_eq!(preview_refresh(&loaded, &rows[..2]).unwrap().rows.len(), 2);
        }
        let mut copy = delta.adds[0].clone();
        copy.id = 100;
        mesh.add_node(copy);
        let review = preview_refresh(&mesh, &rows).unwrap();
        assert_eq!(review.rows[0].kind, Kind::Conflict);
        assert!(review.selected(&[true, false, false]).is_err());
        let mut unrelated = MeshNetwork::new();
        assert!(
            super::super::network_merge::merge_network(&mut unrelated, mesh.to_state()).is_err()
        );
        assert_eq!(unrelated.node_count(), 0);
    }

    #[test]
    fn inventory_merge_remaps_bound_targets_by_key() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 22,
            name: "Moved".into(),
            external_key: Some(row("a").key),
            ..Default::default()
        });
        let mut incoming = MeshNetwork::new();
        incoming.add_node(NodeProfile {
            id: 2,
            name: "Former".into(),
            external_key: Some(row("a").key),
            ..Default::default()
        });
        incoming.add_node(NodeProfile {
            id: 3,
            name: "Moved".into(),
            external_key: Some(row("b").key),
            antenna_azimuth_target_id: Some(2),
            ..Default::default()
        });
        let merged =
            super::super::network_merge::merge_network(&mut mesh, incoming.to_state()).unwrap();
        assert_eq!(merged.added_nodes, 1);
        assert_eq!(
            mesh.get_node(merged.added_node_ids[0])
                .unwrap()
                .antenna_azimuth_target_id,
            Some(22)
        );
    }

    #[test]
    fn inventory_stale_cancel_and_legacy_claims_are_atomic() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 7,
            ..Default::default()
        });
        let legacy = InventoryRow {
            legacy_id: Some(7),
            ..row("a")
        };
        let other = InventoryRow {
            legacy_id: Some(7),
            ..row("b")
        };
        let review = preview_refresh(&mesh, &[legacy.clone(), other]).unwrap();
        assert!(review.rows.iter().all(|r| r.kind == Kind::Conflict));
        let review = preview_refresh(&mesh, &[legacy, row("b")]).unwrap();
        let delta = review.selected(&[true, true]).unwrap();
        let count = std::cell::Cell::new(0);
        assert!(
            delta
                .apply_cancellable(&mut mesh, &|| {
                    count.set(count.get() + 1);
                    count.get() >= 4
                })
                .is_err()
        );
        assert!(mesh.get_node(7).unwrap().external_key.is_none());
        mesh.add_node(NodeProfile {
            id: delta.adds[0].id,
            ..Default::default()
        });
        assert!(delta.apply(&mut mesh).is_err());
        assert!(mesh.get_node(7).unwrap().external_key.is_none());
        assert_eq!(mesh.next_node_id, 1);
        assert!(preview_refresh(&mesh, &vec![row("a"); MAX_ROWS + 1]).is_err());
        assert!(preview_refresh(&mesh, &[row(&"a".repeat(129))]).is_err());
        assert!(preview_cancellable(&mesh, &[row("a")], &|| true).is_err());
    }

    #[test]
    fn inventory_identity_round_trip() {
        let mut mesh = MeshNetwork::new();
        let rows = [row("001"), row("1")];
        let review = preview_refresh(&mesh, &rows).unwrap();
        let delta = review.selected(&[true, true]).unwrap();
        delta.apply(&mut mesh).unwrap();
        let mut before = delta.adds[0].clone();
        let peer = delta.adds[1].id;
        before.groups.push("local".into());
        before.attributes.insert("private".into(), "keep".into());
        before.antenna_azimuth_target_id = Some(peer);
        mesh.update_node(before.id, before.clone());
        mesh.add_link(DirectedLink {
            source_id: before.id,
            target_id: peer,
            path_loss_db: 120.,
            snr_db: 10.,
            rsl_dbm: -90.,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let moved = InventoryRow {
            name: Some("Summit".into()),
            lat: 11.,
            ..row("001")
        };
        let review = preview_refresh(&mesh, std::slice::from_ref(&moved)).unwrap();
        assert_eq!(review.rows[0].kind, Kind::Update);
        assert_eq!(review.rows[1].kind, Kind::Missing);
        review
            .selected(&[true, false])
            .unwrap()
            .apply(&mut mesh)
            .unwrap();
        let after = mesh.get_node(before.id).unwrap();
        assert_eq!(after.id, before.id);
        assert_eq!(after.name, "Summit");
        assert_eq!(after.lat, 11.);
        assert_eq!(after.groups, before.groups);
        assert_eq!(after.attributes, before.attributes);
        assert_eq!(after.antenna_azimuth_target_id, Some(peer));
        assert_eq!(mesh.get_node_links(before.id).1.len(), 1);
        assert_eq!(
            preview_refresh(&mesh, std::slice::from_ref(&moved))
                .unwrap()
                .rows[0]
                .kind,
            Kind::Unchanged
        );
        let duplicates = preview_refresh(&mesh, &[moved.clone(), moved]).unwrap();
        assert!(
            duplicates.rows[..2]
                .iter()
                .all(|r| r.kind == Kind::Conflict)
        );
    }
}
