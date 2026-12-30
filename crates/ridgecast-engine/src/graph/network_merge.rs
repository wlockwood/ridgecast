//! Merging a saved RidgeCast network into the one already open.
//!
//! A merge only ever adds. Sites with matching inventory keys or unbound names
//! are left alone, so importing the same file twice cannot quietly rewrite work
//! the user has done since the first import. Everything the incoming file
//! refers to by identifier -- node IDs behind antenna locks, system IDs behind
//! nodes, both ends of a link -- is rewritten to the identifiers the open
//! network actually uses, because the two files were numbered independently and
//! nothing says the numbers mean the same thing.

use super::models::{NodeGroup, NodeId, NodeProfile, SystemProfile};
use super::routing::{MeshNetwork, MeshState};
use std::collections::{HashMap, HashSet};

/// A system the merge had to import under a new identifier, because the open
/// network already had a different system using the incoming one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamedSystem {
    /// The name the system carries after the import.
    pub name: String,
    /// The identifier it had in the incoming file.
    pub from_id: String,
    /// The identifier it was given here.
    pub to_id: String,
}

/// What one merge did, for the report shown once it lands.
#[derive(Debug, Clone, Default)]
pub struct NetworkMergeResult {
    pub added_analysis_inputs: usize,
    /// Nodes added to the open network.
    pub added_nodes: usize,
    /// Identifiers assigned to the nodes added during this merge.
    pub added_node_ids: Vec<NodeId>,
    /// Names of incoming nodes skipped because their key or unbound name was present.
    pub skipped_nodes: Vec<String>,
    /// Systems added to the open network.
    pub added_systems: usize,
    /// Systems that had to be imported under a new identifier.
    pub renamed_systems: Vec<RenamedSystem>,
    /// Node groups added to the open network.
    pub groups_added: usize,
    /// Calculated links carried over, so the imported part of the network draws
    /// something before the recalculation finishes.
    pub added_links: usize,
    /// Antenna locks dropped because they aimed at a node that was not
    /// imported.
    pub cleared_azimuth_targets: usize,
    /// The incoming file's operating frequency, when it differs from the open
    /// network's. The imported nodes are modeled at the open network's.
    pub frequency_mismatch_mhz: Option<f64>,
}

impl NetworkMergeResult {
    /// Whether anything was actually written into the network.
    pub fn changed_network(&self) -> bool {
        self.added_nodes > 0
            || self.added_systems > 0
            || self.groups_added > 0
            || self.added_links > 0
            || self.added_analysis_inputs > 0
    }
}

/// The key two node names are compared on. An unnamed node has nothing to
/// compare, so it always imports.
fn name_key(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_lowercase())
    }
}

/// Picks an unused system identifier close to the one the incoming file used.
fn unique_system_id(taken: &HashSet<String>, base: &str) -> String {
    let candidate = format!("{base}-imported");
    if !taken.contains(&candidate) {
        return candidate;
    }
    let mut suffix: u32 = 2;
    loop {
        let candidate = format!("{base}-imported-{suffix}");
        if !taken.contains(&candidate) {
            return candidate;
        }
        // Saturating rather than wrapping: an identifier that cannot be made
        // unique is better than one that silently reuses an earlier attempt.
        suffix = suffix.saturating_add(1);
        if suffix == u32::MAX {
            return format!("{base}-imported-{}", uuid_like(base));
        }
    }
}

/// A last-resort suffix for the (unreachable in practice) case where four
/// billion systems already share one identifier.
fn uuid_like(base: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    base.hash(&mut hasher);
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or_default()
        .hash(&mut hasher);
    hasher.finish()
}

/// Adds everything in `incoming` to `into`, rewriting identifiers so the two
/// numberings cannot collide.
///
/// The open network's frequency, thresholds and coverage settings are left
/// alone: the user is importing nodes into their plan, not adopting the other
/// file's modeling choices.
pub fn merge_network(
    into: &mut MeshNetwork,
    incoming: MeshState,
) -> Result<NetworkMergeResult, String> {
    super::radio::validate_sites(&incoming.nodes)?;
    let taken: HashSet<_> = into.nodes().filter_map(|n| n.radio.site).collect();
    let mut free = (0..=u32::MAX).filter(|key| !taken.contains(key));
    let mut sites = HashMap::new();
    for key in incoming.nodes.iter().filter_map(|n| n.radio.site) {
        if let std::collections::hash_map::Entry::Vacant(entry) = sites.entry(key) {
            entry.insert(free.next().ok_or("No available site IDs")?);
        }
    }
    let mut result = NetworkMergeResult::default();
    if (incoming.frequency_mhz - into.frequency_mhz).abs() > f64::EPSILON {
        result.frequency_mismatch_mhz = Some(incoming.frequency_mhz);
    }

    // What every incoming node ID means here. A skipped node still maps, onto
    // the node it collided with, so a link or an antenna lock aimed at it lands
    // on the node the user already has instead of being dropped.
    let mut id_map: HashMap<NodeId, NodeId> = HashMap::new();
    // The additive project merge never refreshes fields. Preserve references
    // to already bound nodes by exact key, even when their names differ.
    let bindings: HashMap<_, _> = super::inventory::index_keys(into.nodes())
        .into_iter()
        .map(|(key, id)| (key.clone(), id))
        .collect();
    if super::inventory::index_keys(incoming.nodes.iter())
        .values()
        .any(Option::is_none)
        || bindings.values().any(Option::is_none)
    {
        return Err("Resolve duplicate inventory keys before merging projects.".into());
    }
    let mut claimed_names: HashMap<String, NodeId> = into
        .nodes()
        .filter(|node| node.external_key.is_none())
        .filter_map(|node| name_key(&node.name).map(|key| (key, node.id)))
        .collect();
    let mut to_add: Vec<NodeProfile> = Vec::new();
    let original_next_id = into.next_node_id;
    for mut node in incoming.nodes {
        if let Some(key) = &node.external_key
            && let Some(&Some(id)) = bindings.get(key)
        {
            id_map.insert(node.id, id);
            result.skipped_nodes.push(node.name.clone());
            continue;
        }
        let key = if node.external_key.is_none() {
            name_key(&node.name)
        } else {
            None
        };
        // Two incoming nodes can share a name with each other as well. The
        // first one wins, on the same reasoning: a merge adds, and there is no
        // second name to give the other one.
        if let Some(key) = &key
            && let Some(&claimed_id) = claimed_names.get(key)
        {
            id_map.insert(node.id, claimed_id);
            result.skipped_nodes.push(node.name.clone());
            continue;
        }
        let new_id = match into.try_generate_node_id() {
            Ok(id) => id,
            Err(error) => {
                // Until all nodes have IDs, the allocator is the only part of the mesh changed.
                into.next_node_id = original_next_id;
                return Err(error);
            }
        };
        id_map.insert(node.id, new_id);
        if let Some(key) = key {
            claimed_names.insert(key, new_id);
        }
        node.radio.site = node.radio.site.and_then(|key| sites.get(&key).copied());
        node.id = new_id;
        to_add.push(node);
    }

    // Only systems the imported nodes actually use are worth carrying over; the
    // rest would be clutter in the system table.
    let mut referenced: HashSet<String> = to_add
        .iter()
        .filter_map(|node| node.system_id.clone())
        .collect();
    if let Some(facilities) = &incoming.config.facilities {
        referenced.extend(
            facilities
                .iter()
                .filter_map(|facility| match &facility.service {
                    crate::analysis::facilities::FacilityServiceMode::RfPoint {
                        receiver, ..
                    } => receiver.system_id.clone(),
                    _ => None,
                }),
        );
    }
    let mut taken_system_ids: HashSet<String> = into.systems.keys().cloned().collect();
    let mut system_map: HashMap<String, String> = HashMap::new();
    // Sorted so a file with several conflicting systems numbers them the same
    // way on every import rather than following hash-map order.
    let mut incoming_systems: Vec<(String, SystemProfile)> = incoming
        .systems
        .into_iter()
        .filter(|(id, _)| referenced.contains(id))
        .collect();
    incoming_systems.sort_by(|(left, _), (right, _)| left.cmp(right));
    for (id, mut system) in incoming_systems {
        system.id = id.clone();
        // A system can be locked onto a node too, and that lock is written in
        // the incoming file's numbering.
        if let Some(target) = system.antenna_azimuth_target_id {
            system.antenna_azimuth_target_id = id_map.get(&target).copied();
            if system.antenna_azimuth_target_id.is_none() {
                result.cleared_azimuth_targets += 1;
            }
        }
        match into.get_system(&id) {
            Some(existing) if *existing == system => {
                system_map.insert(id.clone(), id);
            }
            Some(_) => {
                let new_id = unique_system_id(&taken_system_ids, &id);
                taken_system_ids.insert(new_id.clone());
                system.id = new_id.clone();
                if !system.name.trim().is_empty() {
                    system.name = format!("{} (imported)", system.name);
                }
                result.renamed_systems.push(RenamedSystem {
                    name: system.name.clone(),
                    from_id: id.clone(),
                    to_id: new_id.clone(),
                });
                system_map.insert(id, new_id);
                into.add_system(system);
                result.added_systems += 1;
            }
            None => {
                taken_system_ids.insert(id.clone());
                system_map.insert(id.clone(), id);
                into.add_system(system);
                result.added_systems += 1;
            }
        }
    }

    // Reconcile incoming node groups referenced by added nodes before assigning remapped IDs.
    let referenced_groups: HashSet<String> = to_add
        .iter()
        .flat_map(|node| node.groups.iter().map(|g| g.trim().to_owned()))
        .filter(|g| !g.is_empty())
        .collect();
    let mut group_remap: HashMap<String, String> = HashMap::new();
    let mut incoming_groups: Vec<(String, NodeGroup)> = incoming
        .groups
        .into_iter()
        .filter(|(id, _)| referenced_groups.contains(id))
        .collect();
    incoming_groups.sort_by(|(left, _), (right, _)| left.cmp(right));
    for (inc_id, mut inc_group) in incoming_groups {
        inc_group.id = inc_id.clone();
        let trimmed_lower = inc_group.name.trim().to_lowercase();
        if let Some(existing) = into
            .get_group(&inc_id)
            .filter(|existing| existing.name.trim().to_lowercase() == trimmed_lower)
        {
            group_remap.insert(inc_id, existing.id.clone());
        } else if let Some(existing) = into.available_groups().into_iter().find(|existing| {
            !trimmed_lower.is_empty() && existing.name.trim().to_lowercase() == trimmed_lower
        }) {
            group_remap.insert(inc_id, existing.id);
        } else if !into.groups.contains_key(&inc_id) {
            let trimmed_name = inc_group.name.trim();
            inc_group.name = if trimmed_name.is_empty() {
                inc_id.clone()
            } else {
                trimmed_name.to_owned()
            };
            into.add_group(inc_group);
            group_remap.insert(inc_id.clone(), inc_id);
            result.groups_added += 1;
        } else {
            let name = inc_group.name.trim();
            let name = if name.is_empty() {
                inc_id.as_str()
            } else {
                name
            };
            let new_id = into.insert_named_group(name, inc_group.color);
            group_remap.insert(inc_id, new_id);
            result.groups_added += 1;
        }
    }

    let mut added_ids: HashSet<NodeId> = HashSet::with_capacity(to_add.len());
    for mut node in to_add {
        if let Some(system_id) = node.system_id.take() {
            // A system the incoming file never defined leaves the node on the
            // network default rather than pointing at nothing.
            node.system_id = system_map.get(&system_id).cloned();
        }
        if !node.groups.is_empty() {
            let raw_groups = std::mem::take(&mut node.groups);
            for gid in raw_groups {
                let gid = gid.trim().to_owned();
                if gid.is_empty() {
                    continue;
                }
                if let Some(mapped) = group_remap.get(&gid) {
                    node.add_group(mapped.clone());
                } else {
                    let count_before = into.groups.len();
                    if let Some(ensured) = into.ensure_group_by_name(&gid) {
                        if into.groups.len() > count_before {
                            result.groups_added += 1;
                        }
                        group_remap.insert(gid, ensured.clone());
                        node.add_group(ensured);
                    }
                }
            }
            node.normalize_groups();
        }
        if let Some(target) = node.antenna_azimuth_target_id {
            node.antenna_azimuth_target_id = id_map.get(&target).copied();
            if node.antenna_azimuth_target_id.is_none() {
                result.cleared_azimuth_targets += 1;
            }
        }
        added_ids.insert(node.id);
        result.added_node_ids.push(node.id);
        into.add_node(node);
        result.added_nodes += 1;
    }

    // Links are recalculated after an import, but carrying the incoming ones
    // over means the imported part of the network draws immediately. Links
    // between two nodes that were already here are left out: those belong to
    // the open network's own calculations.
    let mut written: HashSet<(NodeId, NodeId)> = HashSet::new();
    for mut link in incoming.links {
        let (Some(&source), Some(&target)) =
            (id_map.get(&link.source_id), id_map.get(&link.target_id))
        else {
            continue;
        };
        if !added_ids.contains(&source) && !added_ids.contains(&target) {
            continue;
        }
        if !written.insert((source, target)) {
            continue;
        }
        link.source_id = source;
        link.target_id = target;
        into.add_link(link);
        result.added_links += 1;
    }

    // Authored inputs survive RF recalculation and use the same ID map as links.
    // The destination's profile remains its own; imported links/facilities retain
    // their authored per-object assumptions without replacing local edits.
    for mut assumption in incoming.config.directed_link_assumptions.iter().cloned() {
        let (Some(&source), Some(&target)) = (
            id_map.get(&assumption.source_id),
            id_map.get(&assumption.target_id),
        ) else {
            continue;
        };
        if source == target {
            continue;
        }
        if into
            .config
            .directed_link_assumptions
            .iter()
            .any(|v| v.source_id == source && v.target_id == target)
        {
            continue;
        }
        assumption.source_id = source;
        assumption.target_id = target;
        std::sync::Arc::make_mut(&mut into.config.directed_link_assumptions).push(assumption);
        result.added_analysis_inputs += 1;
    }
    if let Some(facilities) = incoming.config.facilities {
        let unavailable_node_id = (0..=NodeId::MAX)
            .find(|&id| into.get_node(id).is_none())
            .unwrap_or(0);
        if into.config.facilities.is_none() && facilities.is_empty() {
            result.added_analysis_inputs += 1;
        }
        let inventory =
            std::sync::Arc::make_mut(into.config.facilities.get_or_insert_with(Default::default));
        let mut taken: HashSet<_> = inventory
            .iter()
            .map(|facility| facility.id.clone())
            .collect();
        for mut facility in facilities.iter().cloned() {
            match &mut facility.service {
                crate::analysis::facilities::FacilityServiceMode::GraphNode { node_id } => {
                    // Missing imported attachments stay unavailable and cannot
                    // bind to an unrelated local node, including local node zero.
                    *node_id = id_map.get(node_id).copied().unwrap_or(unavailable_node_id);
                }
                crate::analysis::facilities::FacilityServiceMode::RfPoint { receiver, .. } => {
                    if let Some(system) = receiver.system_id.take() {
                        receiver.system_id = Some(
                            system_map
                                .get(&system)
                                .cloned()
                                .unwrap_or_else(|| format!("missing-imported:{system}")),
                        );
                    }
                    if let Some(target) = receiver.antenna_azimuth_target_id {
                        receiver.antenna_azimuth_target_id = id_map.get(&target).copied();
                    }
                }
            }
            let base = facility.id.clone();
            let mut suffix = 1;
            while taken.contains(&facility.id) {
                facility.id = format!("{base}-imported-{suffix}");
                suffix += 1;
            }
            taken.insert(facility.id.clone());
            inventory.push(facility);
            result.added_analysis_inputs += 1;
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::DirectedLink;

    fn node(id: NodeId, name: &str) -> NodeProfile {
        NodeProfile {
            id,
            name: name.to_string(),
            lat: 47.0 + f64::from(id),
            lon: -122.0,
            ..NodeProfile::default()
        }
    }

    fn link(source_id: NodeId, target_id: NodeId) -> DirectedLink {
        DirectedLink {
            source_id,
            target_id,
            path_loss_db: 100.0,
            snr_db: 20.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        }
    }

    fn state(nodes: Vec<NodeProfile>, links: Vec<DirectedLink>) -> MeshState {
        MeshState {
            schema_version: Default::default(),
            extensions: Default::default(),
            nodes,
            links,
            systems: HashMap::new(),
            groups: HashMap::new(),
            frequency_mhz: 910.525,
            config: Default::default(),
            next_node_id: 1,
            coverage_hex_resolution_m: None,
            coverage_range_m: None,
            links_inputs: None,
            network_link_cache: None,
        }
    }

    #[test]
    fn imported_nodes_get_fresh_ids_and_keep_their_links() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "Home"));
        mesh.next_node_id = 2;

        let result = merge_network(
            &mut mesh,
            state(vec![node(1, "Ridge"), node(2, "Valley")], vec![link(1, 2)]),
        )
        .unwrap();

        assert_eq!(result.added_nodes, 2);
        assert_eq!(result.added_links, 1);
        assert!(result.skipped_nodes.is_empty());
        // The incoming IDs 1 and 2 cannot have been reused: 1 was taken.
        let mut names: Vec<_> = mesh.nodes().map(|node| node.name.clone()).collect();
        names.sort();
        assert_eq!(names, ["Home", "Ridge", "Valley"]);
        assert_eq!(mesh.nodes().count(), 3);
        let imported: Vec<_> = mesh
            .nodes()
            .filter(|node| node.name != "Home")
            .map(|node| node.id)
            .collect();
        let carried = mesh.links().next().expect("link carried over");
        assert!(imported.contains(&carried.source_id));
        assert!(imported.contains(&carried.target_id));
    }

    #[test]
    fn allocation_exhaustion_leaves_the_entire_merge_unapplied() {
        for has_id_zero in [false, true] {
            let mut mesh = MeshNetwork::new();
            if has_id_zero {
                mesh.add_node(node(0, "Home"));
            }
            mesh.next_node_id = u32::MAX - 1;
            let incoming = state(vec![node(4, "Ridge"), node(5, "Peak")], vec![link(4, 5)]);
            let before = serde_json::to_value(mesh.to_state()).unwrap();
            assert!(
                merge_network(&mut mesh, incoming.clone())
                    .unwrap_err()
                    .contains("compact IDs")
            );
            assert_eq!(serde_json::to_value(mesh.to_state()).unwrap(), before);

            mesh.compact_node_ids();
            assert_eq!(merge_network(&mut mesh, incoming).unwrap().added_nodes, 2);
        }
    }

    #[test]
    fn nodes_already_present_by_name_are_left_alone() {
        let mut mesh = MeshNetwork::new();
        let mut ours = node(1, "Ridge");
        ours.tx_power_dbm = Some(33.0);
        mesh.add_node(ours);
        mesh.next_node_id = 2;

        let mut theirs = node(7, "  ridge  ");
        theirs.tx_power_dbm = Some(10.0);
        let result = merge_network(&mut mesh, state(vec![theirs], Vec::new())).unwrap();

        assert_eq!(result.added_nodes, 0);
        assert_eq!(result.skipped_nodes.len(), 1);
        assert_eq!(
            mesh.get_node(1).and_then(|node| node.tx_power_dbm),
            Some(33.0)
        );
    }

    #[test]
    fn antenna_locks_follow_the_remapped_ids() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "Home"));
        mesh.next_node_id = 2;

        let mut aimed = node(4, "Ridge");
        aimed.antenna_azimuth_target_id = Some(5);
        let mut dangling = node(6, "Valley");
        dangling.antenna_azimuth_target_id = Some(99);
        let result = merge_network(
            &mut mesh,
            state(vec![aimed, node(5, "Peak"), dangling], Vec::new()),
        )
        .unwrap();

        assert_eq!(result.added_nodes, 3);
        assert_eq!(result.cleared_azimuth_targets, 1);
        let peak_id = mesh
            .nodes()
            .find(|node| node.name == "Peak")
            .expect("peak imported")
            .id;
        let ridge = mesh
            .nodes()
            .find(|node| node.name == "Ridge")
            .expect("ridge imported");
        assert_eq!(ridge.antenna_azimuth_target_id, Some(peak_id));
        let valley = mesh
            .nodes()
            .find(|node| node.name == "Valley")
            .expect("valley imported");
        assert_eq!(valley.antenna_azimuth_target_id, None);
    }

    #[test]
    fn a_conflicting_system_is_imported_under_a_new_id() {
        let mut mesh = MeshNetwork::new();
        mesh.next_node_id = 1;
        mesh.add_system(SystemProfile {
            id: "base".to_string(),
            name: "Base".to_string(),
            tx_power_dbm: 30.0,
            ..SystemProfile::default()
        });

        let theirs = SystemProfile {
            id: "base".to_string(),
            name: "Base".to_string(),
            tx_power_dbm: 20.0,
            ..SystemProfile::default()
        };
        let mut using = node(1, "Ridge");
        using.system_id = Some("base".to_string());
        let mut incoming = state(vec![using], Vec::new());
        incoming.systems.insert("base".to_string(), theirs);

        let result = merge_network(&mut mesh, incoming).unwrap();

        assert_eq!(result.added_systems, 1);
        assert_eq!(result.renamed_systems.len(), 1);
        assert_eq!(result.renamed_systems[0].to_id, "base-imported");
        assert_eq!(
            mesh.get_system("base").map(|system| system.tx_power_dbm),
            Some(30.0)
        );
        assert_eq!(
            mesh.get_system("base-imported")
                .map(|system| system.tx_power_dbm),
            Some(20.0)
        );
        let imported = mesh
            .nodes()
            .find(|node| node.name == "Ridge")
            .expect("node imported");
        assert_eq!(imported.system_id.as_deref(), Some("base-imported"));
    }

    #[test]
    fn an_identical_system_is_shared_rather_than_duplicated() {
        let mut mesh = MeshNetwork::new();
        mesh.next_node_id = 1;
        let shared = SystemProfile {
            id: "base".to_string(),
            ..SystemProfile::default()
        };
        mesh.add_system(shared.clone());

        let mut using = node(1, "Ridge");
        using.system_id = Some("base".to_string());
        let mut incoming = state(vec![using], Vec::new());
        incoming.systems.insert("base".to_string(), shared);

        let result = merge_network(&mut mesh, incoming).unwrap();

        assert_eq!(result.added_systems, 0);
        assert!(result.renamed_systems.is_empty());
        let imported = mesh
            .nodes()
            .find(|node| node.name == "Ridge")
            .expect("node imported");
        assert_eq!(imported.system_id.as_deref(), Some("base"));
    }

    #[test]
    fn a_different_operating_frequency_is_reported() {
        let mut mesh = MeshNetwork::new();
        mesh.frequency_mhz = 440.0;
        let mut incoming = state(vec![node(1, "Ridge")], Vec::new());
        incoming.frequency_mhz = 915.0;

        let result = merge_network(&mut mesh, incoming).unwrap();

        assert_eq!(result.frequency_mismatch_mhz, Some(915.0));
        assert_eq!(mesh.frequency_mhz, 440.0);
    }

    #[test]
    fn groups_merge_by_name_and_disambiguate_colliding_ids() {
        let mut mesh = MeshNetwork::new();
        mesh.add_group(NodeGroup {
            id: "backbone".to_string(),
            name: "Backbone".to_string(),
            color: Some([10, 20, 30, 255]),
        });
        mesh.add_group(NodeGroup {
            id: "alpha".to_string(),
            name: "Alpha Sector".to_string(),
            color: Some([40, 50, 60, 255]),
        });

        let mut inc_n1 = node(1, "North Ridge");
        inc_n1.groups = vec!["inc_backbone".to_string(), "alpha".to_string()];
        let mut incoming = state(vec![inc_n1], Vec::new());
        incoming.groups.insert(
            "inc_backbone".to_string(),
            NodeGroup {
                id: "inc_backbone".to_string(),
                name: "backbone".to_string(),
                color: None,
            },
        );
        incoming.groups.insert(
            "alpha".to_string(),
            NodeGroup {
                id: "alpha".to_string(),
                name: "Valley Sector".to_string(),
                color: Some([90, 100, 110, 255]),
            },
        );

        let result = merge_network(&mut mesh, incoming).unwrap();
        assert_eq!(result.added_nodes, 1);
        assert_eq!(result.groups_added, 1);
        assert_eq!(result.added_node_ids.len(), 1);
        assert_eq!(mesh.get_group("alpha").unwrap().name, "Alpha Sector");
        assert!(mesh.find_group_by_name_or_id("Valley Sector").is_some());

        let imported = mesh.get_node(result.added_node_ids[0]).unwrap();
        assert!(imported.in_group("backbone"));
        let valley_id = mesh.find_group_by_name_or_id("Valley Sector").unwrap().id;
        assert!(imported.in_group(&valley_id));
    }

    #[test]
    fn renamed_local_group_does_not_capture_incoming_group_with_its_old_name() {
        let mut mesh = MeshNetwork::new();
        mesh.add_group(NodeGroup {
            id: "north".into(),
            name: "North ridge".into(),
            color: None,
        });
        let mut incoming_node = node(1, "New site");
        incoming_node.groups.push("north".into());
        let mut incoming = state(vec![incoming_node], Vec::new());
        incoming.groups.insert(
            "north".into(),
            NodeGroup {
                id: "north".into(),
                name: "North".into(),
                color: None,
            },
        );

        let result = merge_network(&mut mesh, incoming).unwrap();
        assert_eq!(result.groups_added, 1);
        assert_eq!(mesh.get_group("north").unwrap().name, "North ridge");
        assert_eq!(mesh.get_group("north_2").unwrap().name, "North");
        assert_eq!(
            mesh.get_node(result.added_node_ids[0]).unwrap().groups,
            ["north_2"]
        );
    }

    #[test]
    fn merge_ignores_unreferenced_groups_from_skipped_nodes() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "Alpha"));

        let mut inc_node = node(10, "Alpha");
        inc_node.groups.push("unused_group".into());
        let mut incoming = state(vec![inc_node], Vec::new());
        incoming.groups.insert(
            "unused_group".into(),
            NodeGroup {
                id: "unused_group".into(),
                name: "Unused Group".into(),
                color: None,
            },
        );
        incoming.groups.insert(
            "orphan_group".into(),
            NodeGroup {
                id: "orphan_group".into(),
                name: "Orphan Group".into(),
                color: None,
            },
        );

        let result = merge_network(&mut mesh, incoming).unwrap();
        assert_eq!(result.added_nodes, 0);
        assert_eq!(result.groups_added, 0);
        assert!(!result.changed_network());
        assert!(mesh.groups.is_empty());
    }
}
