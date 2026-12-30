//! Inspecting and editing an open network.
//!
//! The desktop application edits a network through a command history so the user
//! can undo. A headless caller has no undo button, so the protection here is
//! different: every edit reports exactly what it changed, nothing reaches disk
//! without an explicit save, and an edit that names something ambiguously is
//! refused rather than guessed at.

use super::session::{Session, resolve_system_in};
use crate::graph::models::{HeightReference, NodeId, NodeProfile, NodeType, SystemProfile};
use crate::graph::routing::MeshNetwork;

/// One node, as reported to a caller.
#[derive(Clone, Debug, serde::Serialize)]
pub struct NodeView {
    pub id: NodeId,
    pub name: String,
    pub shortname: Option<String>,
    pub lat: f64,
    pub lon: f64,
    pub role: &'static str,
    pub enabled: bool,
    pub hidden: bool,
    pub is_backbone: bool,
    pub shared_risk_groups: Vec<String>,
    pub system_id: Option<String>,
    /// Values after the system profile and any per-node override are combined.
    /// These are what the propagation model actually uses.
    pub effective_tx_power_dbm: f64,
    pub effective_rx_sensitivity_dbm: f64,
    pub effective_antenna_gain_dbi: f64,
    pub effective_antenna_height_m: f64,
    pub antenna_height_reference: &'static str,
    pub antenna_directional: bool,
    pub antenna_azimuth_deg: Option<f64>,
    pub coverage_range_m: Option<f64>,
}

/// One link, as reported to a caller.
#[derive(Clone, Debug, serde::Serialize)]
pub struct LinkView {
    pub source_id: NodeId,
    pub target_id: NodeId,
    pub source_name: String,
    pub target_name: String,
    pub distance_m: f64,
    pub path_loss_db: f64,
    pub snr_db: f64,
    pub received_level_dbm: f64,
}

/// One system profile, as reported to a caller.
#[derive(Clone, Debug, serde::Serialize)]
pub struct SystemView {
    pub id: String,
    pub name: String,
    pub tx_power_dbm: f64,
    pub rx_sensitivity_dbm: f64,
    pub antenna_gain_dbi: f64,
    pub antenna_height_m: f64,
    pub antenna_height_reference: &'static str,
    pub system_loss_db: f64,
    pub antenna_directional: bool,
    pub antenna_azimuth_deg: Option<f64>,
    /// How many nodes use this profile, which is what makes editing it risky.
    pub used_by_node_count: usize,
}

fn role_name(node_type: &NodeType) -> &'static str {
    match node_type {
        NodeType::Repeater => "repeater",
        NodeType::User => "user",
        NodeType::Marker => "marker",
    }
}

fn parse_role(value: &str) -> Result<NodeType, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "repeater" => Ok(NodeType::Repeater),
        "user" => Ok(NodeType::User),
        "marker" => Ok(NodeType::Marker),
        other => Err(format!(
            "unknown role {other:?}; expected one of repeater, user, marker"
        )),
    }
}

fn reference_name(reference: HeightReference) -> &'static str {
    match reference {
        HeightReference::Ground => "ground",
        HeightReference::Surface => "surface",
    }
}

fn parse_height_reference(value: &str) -> Result<HeightReference, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "ground" | "agl" | "dem" => Ok(HeightReference::Ground),
        "surface" | "ags" | "dsm" => Ok(HeightReference::Surface),
        other => Err(format!(
            "unknown height reference {other:?}; expected ground (above bare earth) or surface \
             (above a rooftop or canopy)"
        )),
    }
}

/// Describes one node, resolving its system profile so the effective radio
/// parameters are visible rather than only the overrides.
pub fn node_view(mesh: &MeshNetwork, node: &NodeProfile) -> NodeView {
    let resolved = mesh
        .resolve_node(node.id)
        .unwrap_or_else(|| node.resolve(None));
    NodeView {
        id: node.id,
        name: node.name.clone(),
        shortname: node.shortname.clone(),
        lat: node.lat,
        lon: node.lon,
        role: role_name(&node.node_type),
        enabled: node.enabled,
        hidden: node.hidden,
        is_backbone: node.is_backbone,
        shared_risk_groups: node.shared_risk_groups.clone(),
        system_id: node.system_id.clone(),
        effective_tx_power_dbm: resolved.tx_power_dbm,
        effective_rx_sensitivity_dbm: resolved.rx_sensitivity_dbm,
        effective_antenna_gain_dbi: resolved.antenna_gain_dbi,
        effective_antenna_height_m: resolved.antenna_height_agl,
        antenna_height_reference: reference_name(resolved.antenna_height_reference),
        antenna_directional: resolved.antenna_directional,
        antenna_azimuth_deg: resolved
            .antenna_directional
            .then_some(resolved.antenna_azimuth_deg),
        coverage_range_m: resolved.coverage_range_m,
    }
}

/// Every node in the network, in ID order.
pub fn node_views(mesh: &MeshNetwork) -> Vec<NodeView> {
    let mut nodes: Vec<&NodeProfile> = mesh.nodes().collect();
    nodes.sort_by_key(|node| node.id);
    nodes
        .into_iter()
        .map(|node| node_view(mesh, node))
        .collect()
}

/// Every calculated link in the network.
///
/// Empty on a freshly opened network: links are a *result*, produced by solving
/// the network, not something stored in the file for every possible pair.
pub fn link_views(mesh: &MeshNetwork) -> Vec<LinkView> {
    let name_of = |id: NodeId| {
        mesh.get_node(id)
            .map(|node| node.name.clone())
            .unwrap_or_else(|| format!("node {id}"))
    };
    mesh.links()
        .map(|link| {
            let distance_m = match (mesh.get_node(link.source_id), mesh.get_node(link.target_id)) {
                (Some(source), Some(target)) => crate::engine::terrain::haversine_distance_m(
                    source.lat, source.lon, target.lat, target.lon,
                ),
                _ => 0.0,
            };
            LinkView {
                source_id: link.source_id,
                target_id: link.target_id,
                source_name: name_of(link.source_id),
                target_name: name_of(link.target_id),
                distance_m,
                path_loss_db: link.path_loss_db,
                snr_db: link.snr_db,
                received_level_dbm: link.rsl_dbm,
            }
        })
        .collect()
}

/// Every system profile, with how many nodes depend on it.
pub fn system_views(mesh: &MeshNetwork) -> Vec<SystemView> {
    let mut systems = mesh.available_systems();
    systems.sort_by(|left, right| left.name.cmp(&right.name));
    systems
        .into_iter()
        .map(|system| SystemView {
            id: system.id.clone(),
            name: system.name.clone(),
            tx_power_dbm: system.tx_power_dbm,
            rx_sensitivity_dbm: system.rx_sensitivity_dbm,
            antenna_gain_dbi: system.antenna_gain_dbi,
            antenna_height_m: system.antenna_height_agl,
            antenna_height_reference: reference_name(system.antenna_height_reference),
            system_loss_db: system.system_loss_db,
            antenna_directional: system.antenna_directional,
            antenna_azimuth_deg: system
                .antenna_directional
                .then_some(system.antenna_azimuth_deg),
            used_by_node_count: mesh
                .nodes()
                .filter(|node| node.system_id.as_deref() == Some(system.id.as_str()))
                .count(),
        })
        .collect()
}

/// A node to add. Everything beyond a name and a position is optional and
/// inherited from the system profile, matching how the application behaves.
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct NewNode {
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub shortname: Option<String>,
    /// `repeater`, `user`, or `marker`. Defaults to `repeater`.
    pub role: Option<String>,
    pub system: Option<String>,
    pub enabled: Option<bool>,
    pub is_backbone: Option<bool>,
    pub shared_risk_groups: Option<Vec<String>>,
    pub tx_power_dbm: Option<f64>,
    pub rx_sensitivity_dbm: Option<f64>,
    pub antenna_gain_dbi: Option<f64>,
    pub antenna_height_m: Option<f64>,
    /// `ground` or `surface`. See [`HeightReference`].
    pub antenna_height_reference: Option<String>,
    pub antenna_azimuth_deg: Option<f64>,
    pub coverage_range_m: Option<f64>,
}

/// What an edit changed, so a caller can report it without re-reading.
#[derive(Clone, Debug, serde::Serialize)]
pub struct EditOutcome {
    pub changed_node_ids: Vec<NodeId>,
    /// One line per change, in plain language.
    pub changes: Vec<String>,
    /// Set when the edit invalidated already-calculated links.
    pub links_invalidated: bool,
}

/// A completed solve can have no edges. A radio edit invalidates that
/// result just as it would a populated graph.
pub(super) fn invalidate_links(mesh: &mut MeshNetwork) -> bool {
    let solved = mesh.links_inputs.is_some() || mesh.links().next().is_some();
    mesh.clear_links();
    solved
}

/// Adds nodes to the network, assigning IDs.
///
/// Links are cleared when a node is added, because every stored link was
/// calculated against a network that no longer exists. Leaving them would let a
/// caller read stale path losses as though they still applied.
pub fn add_nodes(session: &mut Session, nodes: Vec<NewNode>) -> Result<EditOutcome, String> {
    if nodes.is_empty() {
        return Err("no nodes were given to add".to_string());
    }
    // Validate everything before changing anything, so a bad entry half way
    // through the list does not leave the network partly edited.
    let mut prepared = Vec::with_capacity(nodes.len());
    for node in &nodes {
        prepared.push(prepare_node(&session.mesh, node)?);
    }
    if session.mesh.next_node_id as u64 + prepared.len() as u64 > u32::MAX as u64 {
        return Err("network has exhausted the u32 node ID range; please compact IDs".to_string());
    }

    let mut changed_node_ids = Vec::new();
    let mut changes = Vec::new();
    for (mut profile, label) in prepared {
        let id = session.mesh.try_generate_node_id()?;
        profile.id = id;
        if let Some(system_id) = profile.system_id.as_deref() {
            session.mesh.materialize_builtin_system(system_id);
        }
        session.mesh.add_node(profile);
        changed_node_ids.push(id);
        changes.push(format!("added {label} as node {id}"));
    }

    Ok(EditOutcome {
        changed_node_ids,
        changes,
        links_invalidated: invalidate_links(&mut session.mesh),
    })
}

/// The longest node or system name an edit accepts.
const MAX_NAME_CHARS: usize = 200;
/// The longest shortname an edit accepts.
const MAX_SHORTNAME_CHARS: usize = 64;

/// Refuses a name that is too long or carries control characters.
///
/// A name ends up in saved files, CSV and GIS exports, and back in front of the
/// model that chose it. A line break or other control character in one lets it
/// break out of its field in every one of those, and no real site is named that
/// way.
fn validate_label(field: &str, value: &str, max_chars: usize) -> Result<(), String> {
    if value.chars().any(char::is_control) {
        return Err(format!(
            "{field} cannot contain line breaks, tabs or other control characters"
        ));
    }
    let length = value.chars().count();
    if length > max_chars {
        return Err(format!(
            "{field} is {length} characters long; the limit is {max_chars}"
        ));
    }
    Ok(())
}

/// Builds and validates one node profile without touching the network.
fn prepare_node(mesh: &MeshNetwork, node: &NewNode) -> Result<(NodeProfile, String), String> {
    if node.name.trim().is_empty() {
        return Err("every node needs a name".to_string());
    }
    validate_label("a node name", node.name.trim(), MAX_NAME_CHARS)?;
    if let Some(shortname) = node.shortname.as_deref() {
        validate_label("a shortname", shortname.trim(), MAX_SHORTNAME_CHARS)?;
    }
    super::query::validate_coordinate(node.lat, node.lon)?;

    let system_id = match node.system.as_deref() {
        Some(reference) => Some(resolve_system_in(mesh, reference)?),
        None => None,
    };
    if let Some(height) = node.antenna_height_m
        && !(0.0..=1000.0).contains(&height)
    {
        return Err(format!(
            "antenna_height_m must lie within 0..1000; got {height}"
        ));
    }
    if let Some(range) = node.coverage_range_m
        && !(100.0..=500_000.0).contains(&range)
    {
        return Err(format!(
            "coverage_range_m must lie within 100..500000; got {range}"
        ));
    }

    let profile = NodeProfile {
        // Replaced by the caller once an ID is minted.
        id: 0,
        name: node.name.trim().to_string(),
        shortname: node
            .shortname
            .as_deref()
            .map(str::trim)
            .filter(|short| !short.is_empty())
            .map(str::to_string),
        lat: node.lat,
        lon: node.lon,
        node_type: node
            .role
            .as_deref()
            .map(parse_role)
            .transpose()?
            .unwrap_or_default(),
        enabled: node.enabled.unwrap_or(true),
        is_backbone: node.is_backbone.unwrap_or(false),
        shared_risk_groups: node.shared_risk_groups.clone().unwrap_or_default(),
        system_id,
        tx_power_dbm: node.tx_power_dbm,
        rx_sensitivity_dbm: node.rx_sensitivity_dbm,
        antenna_gain_dbi: node.antenna_gain_dbi,
        antenna_height_agl: node.antenna_height_m,
        antenna_height_reference: node
            .antenna_height_reference
            .as_deref()
            .map(parse_height_reference)
            .transpose()?,
        antenna_azimuth_deg: node.antenna_azimuth_deg,
        // Giving an azimuth is how a caller asks for a directional antenna; there is no
        // separate flag on `NewNode`. `None` inherits the system profile's setting.
        antenna_directional: node.antenna_azimuth_deg.map(|_| true),
        coverage_range_m: node.coverage_range_m,
        ..NodeProfile::default()
    };
    let label = profile.name.clone();
    Ok((profile, label))
}

/// Removes nodes, along with every link that touched them.
///
/// All-or-nothing, like [`add_nodes`]: every ID is checked before any node is removed, so an
/// unknown or repeated ID returns `Err` and leaves the network untouched.
pub fn remove_nodes(session: &mut Session, ids: &[NodeId]) -> Result<EditOutcome, String> {
    if ids.is_empty() {
        return Err("no nodes were given to remove".to_string());
    }
    let mut names = Vec::with_capacity(ids.len());
    let mut seen = std::collections::HashSet::with_capacity(ids.len());
    for &id in ids {
        if !seen.insert(id) {
            return Err(format!("node {id} was given more than once"));
        }
        names.push(
            session
                .mesh
                .get_node(id)
                .map(|node| node.name.clone())
                .ok_or_else(|| format!("no node has ID {id}"))?,
        );
    }
    let mut changes = Vec::new();
    for (&id, name) in ids.iter().zip(&names) {
        session.mesh.remove_node(id);
        changes.push(format!("removed {name} (node {id})"));
    }
    // Keep links between surviving nodes but retire the old solve identity.
    session.mesh.links_inputs = None;
    Ok(EditOutcome {
        changed_node_ids: ids.to_vec(),
        changes,
        links_invalidated: true,
    })
}

/// Fields that can be changed on an existing node. Absent means "leave alone",
/// which is why every field is an `Option`.
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct NodePatch {
    pub name: Option<String>,
    pub shortname: Option<String>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub role: Option<String>,
    pub system: Option<String>,
    pub enabled: Option<bool>,
    pub hidden: Option<bool>,
    pub is_backbone: Option<bool>,
    pub shared_risk_groups: Option<Vec<String>>,
    pub tx_power_dbm: Option<f64>,
    pub rx_sensitivity_dbm: Option<f64>,
    pub antenna_gain_dbi: Option<f64>,
    pub antenna_height_m: Option<f64>,
    pub antenna_height_reference: Option<String>,
    pub antenna_azimuth_deg: Option<f64>,
    pub coverage_range_m: Option<f64>,
}

impl NodePatch {
    fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.shortname.is_none()
            && self.lat.is_none()
            && self.lon.is_none()
            && self.role.is_none()
            && self.system.is_none()
            && self.enabled.is_none()
            && self.hidden.is_none()
            && self.is_backbone.is_none()
            && self.shared_risk_groups.is_none()
            && self.tx_power_dbm.is_none()
            && self.rx_sensitivity_dbm.is_none()
            && self.antenna_gain_dbi.is_none()
            && self.antenna_height_m.is_none()
            && self.antenna_height_reference.is_none()
            && self.antenna_azimuth_deg.is_none()
            && self.coverage_range_m.is_none()
    }

    /// Whether this change alters the radio prediction, as opposed to labels and
    /// visibility. Only the former invalidates calculated links.
    fn affects_propagation(&self) -> bool {
        self.lat.is_some()
            || self.lon.is_some()
            || self.role.is_some()
            || self.system.is_some()
            || self.enabled.is_some()
            || self.tx_power_dbm.is_some()
            || self.rx_sensitivity_dbm.is_some()
            || self.antenna_gain_dbi.is_some()
            || self.antenna_height_m.is_some()
            || self.antenna_height_reference.is_some()
            || self.antenna_azimuth_deg.is_some()
            || self.coverage_range_m.is_some()
    }
}

/// Applies a patch to one node.
///
/// The patch is applied to a copy and every field validated before the session is touched, so
/// an `Err` leaves the network unchanged. Calculated links are cleared only when the patch
/// alters the prediction (see `NodePatch::affects_propagation`). Nothing is saved to disk.
pub fn update_node(
    session: &mut Session,
    id: NodeId,
    patch: &NodePatch,
) -> Result<EditOutcome, String> {
    if patch.is_empty() {
        return Err("the patch changes nothing; give at least one field".to_string());
    }
    let mut profile = session
        .mesh
        .get_node(id)
        .cloned()
        .ok_or_else(|| format!("no node has ID {id}"))?;
    let mut changes = Vec::new();

    if let Some(name) = patch.name.as_deref().map(str::trim) {
        if name.is_empty() {
            return Err("a node name cannot be blank".to_string());
        }
        validate_label("a node name", name, MAX_NAME_CHARS)?;
        changes.push(format!("renamed {:?} to {name:?}", profile.name));
        profile.name = name.to_string();
    }
    if let Some(shortname) = patch.shortname.as_deref() {
        let trimmed = shortname.trim();
        validate_label("a shortname", trimmed, MAX_SHORTNAME_CHARS)?;
        profile.shortname = (!trimmed.is_empty()).then(|| trimmed.to_string());
        changes.push(format!("set shortname to {:?}", profile.shortname));
    }
    // Patching only one coordinate keeps the other, but the resulting pair is validated whole.
    if let (Some(lat), Some(lon)) = (
        patch.lat.or(Some(profile.lat)),
        patch.lon.or(Some(profile.lon)),
    ) && (patch.lat.is_some() || patch.lon.is_some())
    {
        super::query::validate_coordinate(lat, lon)?;
        changes.push(format!(
            "moved from {:.5}, {:.5} to {lat:.5}, {lon:.5}",
            profile.lat, profile.lon
        ));
        profile.lat = lat;
        profile.lon = lon;
    }
    if let Some(role) = patch.role.as_deref() {
        profile.node_type = parse_role(role)?;
        changes.push(format!("set role to {}", role_name(&profile.node_type)));
    }
    if let Some(system) = patch.system.as_deref() {
        let resolved = resolve_system_in(&session.mesh, system)?;
        changes.push(format!("set system profile to {resolved}"));
        profile.system_id = Some(resolved);
    }
    if let Some(enabled) = patch.enabled {
        profile.enabled = enabled;
        changes.push(format!("set enabled to {enabled}"));
    }
    if let Some(hidden) = patch.hidden {
        profile.hidden = hidden;
        changes.push(format!("set hidden to {hidden}"));
    }
    if let Some(is_backbone) = patch.is_backbone {
        profile.is_backbone = is_backbone;
        changes.push(format!("set backbone to {is_backbone}"));
    }
    if let Some(groups) = patch.shared_risk_groups.clone() {
        changes.push(format!("set shared risk groups to {groups:?}"));
        profile.shared_risk_groups = groups;
    }
    if let Some(power) = patch.tx_power_dbm {
        profile.tx_power_dbm = Some(power);
        changes.push(format!("set transmit power to {power} dBm"));
    }
    if let Some(sensitivity) = patch.rx_sensitivity_dbm {
        profile.rx_sensitivity_dbm = Some(sensitivity);
        changes.push(format!("set receive sensitivity to {sensitivity} dBm"));
    }
    if let Some(gain) = patch.antenna_gain_dbi {
        profile.antenna_gain_dbi = Some(gain);
        changes.push(format!("set antenna gain to {gain} dBi"));
    }
    if let Some(height) = patch.antenna_height_m {
        if !(0.0..=1000.0).contains(&height) {
            return Err(format!(
                "antenna_height_m must lie within 0..1000; got {height}"
            ));
        }
        profile.antenna_height_agl = Some(height);
        changes.push(format!("set antenna height to {height} m"));
    }
    if let Some(reference) = patch.antenna_height_reference.as_deref() {
        let parsed = parse_height_reference(reference)?;
        profile.antenna_height_reference = Some(parsed);
        changes.push(format!(
            "set height reference to {}",
            reference_name(parsed)
        ));
    }
    if let Some(azimuth) = patch.antenna_azimuth_deg {
        profile.antenna_azimuth_deg = Some(azimuth.rem_euclid(360.0));
        profile.antenna_directional = Some(true);
        changes.push(format!("aimed the antenna at {azimuth} degrees true"));
    }
    if let Some(range) = patch.coverage_range_m {
        if !(100.0..=500_000.0).contains(&range) {
            return Err(format!(
                "coverage_range_m must lie within 100..500000; got {range}"
            ));
        }
        profile.coverage_range_m = Some(range);
        changes.push(format!("set coverage range to {range} m"));
    }

    if patch.system.is_some()
        && let Some(system_id) = profile.system_id.as_deref()
    {
        session.mesh.materialize_builtin_system(system_id);
    }
    session.mesh.update_node(id, profile);
    let links_invalidated = patch.affects_propagation() && invalidate_links(&mut session.mesh);
    Ok(EditOutcome {
        changed_node_ids: vec![id],
        changes,
        links_invalidated,
    })
}

/// Merges another saved network into this one.
///
/// Node identity is by name, so an incoming node whose name already exists is
/// skipped rather than duplicated or overwritten.
///
/// Reads `path` (blocking file I/O, so a worker) and merges into the in-memory session only;
/// nothing is written back. Imported nodes are modeled at the open network's frequency.
pub fn merge_from_file(
    session: &mut Session,
    path: &std::path::Path,
) -> Result<MergeOutcome, String> {
    merge_from_file_into_groups(session, path, &[])
}

/// As [`merge_from_file`], adding the nodes it brings in to `groups`.
pub fn merge_from_file_into_groups(
    session: &mut Session,
    path: &std::path::Path,
    groups: &[String],
) -> Result<MergeOutcome, String> {
    let target = super::import::group_target(groups)?;
    let (incoming, _migrated) = crate::network_file::read_network_file(path)?;
    let result =
        crate::graph::network_merge::merge_network(&mut session.mesh, incoming.to_state())?;
    if result.added_nodes != 0 {
        session.mesh.links_inputs = None;
    }
    session
        .mesh
        .assign_import_groups(&result.added_node_ids, &target);

    let mut notes = Vec::new();
    if !result.skipped_nodes.is_empty() {
        notes.push(format!(
            "{} node(s) were skipped because a node of the same name was already present: {}",
            result.skipped_nodes.len(),
            result.skipped_nodes.join(", ")
        ));
    }
    if !result.renamed_systems.is_empty() {
        notes.push(format!(
            "{} system profile(s) were imported under a new identifier to avoid a collision",
            result.renamed_systems.len()
        ));
    }
    if result.cleared_azimuth_targets > 0 {
        notes.push(format!(
            "{} antenna aiming lock(s) were dropped because their target node was not imported",
            result.cleared_azimuth_targets
        ));
    }
    // Worth stating plainly: the imported nodes are modeled at the open
    // network's frequency, not the one they were designed at, so every
    // prediction for them changes meaning.
    if let Some(incoming_mhz) = result.frequency_mismatch_mhz {
        notes.push(format!(
            "the imported network was built at {incoming_mhz} MHz but will be modeled at {} MHz, \
             which changes every prediction for the imported nodes",
            session.mesh.frequency_mhz
        ));
    }

    Ok(MergeOutcome {
        summary: format!(
            "merged {}: {} node(s) added, {} skipped, {} system profile(s) added, {} link(s) \
             carried over",
            path.display(),
            result.added_nodes,
            result.skipped_nodes.len(),
            result.added_systems,
            result.added_links
        ),
        added_nodes: result.added_nodes,
        skipped_node_names: result.skipped_nodes,
        added_systems: result.added_systems,
        renamed_system_count: result.renamed_systems.len(),
        added_links: result.added_links,
        cleared_azimuth_targets: result.cleared_azimuth_targets,
        incoming_frequency_mhz: result.frequency_mismatch_mhz,
        notes,
    })
}

/// What a merge did, and anything about it the caller should pass on.
#[derive(Clone, Debug, serde::Serialize)]
pub struct MergeOutcome {
    pub added_nodes: usize,
    /// Incoming nodes skipped because that name was already taken.
    pub skipped_node_names: Vec<String>,
    pub added_systems: usize,
    pub renamed_system_count: usize,
    pub added_links: usize,
    pub cleared_azimuth_targets: usize,
    /// Set when the incoming file was built at a different frequency.
    pub incoming_frequency_mhz: Option<f64>,
    pub summary: String,
    /// Things a person should be told about this merge.
    pub notes: Vec<String>,
}

/// A system profile to create or replace.
///
/// Editing a shared profile changes every node that inherits from it, which is
/// the point of having them and also the risk; [`SystemView::used_by_node_count`]
/// is how a caller sees the blast radius first.
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct SystemSpec {
    /// Stable identifier. Reusing an existing one replaces that profile.
    pub id: String,
    pub name: Option<String>,
    pub tx_power_dbm: Option<f64>,
    pub rx_sensitivity_dbm: Option<f64>,
    pub antenna_gain_dbi: Option<f64>,
    pub antenna_height_m: Option<f64>,
    /// `ground` or `surface`.
    pub antenna_height_reference: Option<String>,
    pub system_loss_db: Option<f64>,
    pub antenna_azimuth_deg: Option<f64>,
}

/// Creates or replaces a system profile.
///
/// Fields left `None` keep the existing value; an id that matches only a built-in profile
/// starts from that built-in, and a wholly new id starts from defaults with 30 dBm transmit
/// power. Calculated links are cleared only if some node already uses the profile.
pub fn upsert_system(session: &mut Session, spec: &SystemSpec) -> Result<EditOutcome, String> {
    let id = spec.id.trim();
    if id.is_empty() {
        return Err("a system profile needs an id".to_string());
    }
    validate_label("a system id", id, MAX_NAME_CHARS)?;
    if let Some(name) = spec.name.as_deref() {
        validate_label("a system name", name.trim(), MAX_NAME_CHARS)?;
    }
    if let Some(height) = spec.antenna_height_m
        && !(0.0..=1000.0).contains(&height)
    {
        return Err(format!(
            "antenna_height_m must lie within 0..1000; got {height}"
        ));
    }

    let existing = session.mesh.get_system(id).cloned();
    let replacing = existing.is_some();
    // An existing profile keeps whatever the caller did not name, so a partial
    // edit does not silently reset the rest of the radio.
    let mut profile = existing
        .or_else(|| SystemProfile::builtin_by_id(id).cloned())
        .unwrap_or_else(|| SystemProfile {
            id: id.to_string(),
            name: id.to_string(),
            tx_power_dbm: 30.0,
            ..SystemProfile::default()
        });

    let mut changes = Vec::new();
    if let Some(name) = spec.name.as_deref() {
        profile.name = name.trim().to_string();
        changes.push(format!("name \"{}\"", profile.name));
    }
    if let Some(power) = spec.tx_power_dbm {
        profile.tx_power_dbm = power;
        changes.push(format!("transmit power {power} dBm"));
    }
    if let Some(sensitivity) = spec.rx_sensitivity_dbm {
        profile.rx_sensitivity_dbm = sensitivity;
        changes.push(format!("receive sensitivity {sensitivity} dBm"));
    }
    if let Some(gain) = spec.antenna_gain_dbi {
        profile.antenna_gain_dbi = gain;
        changes.push(format!("antenna gain {gain} dBi"));
    }
    if let Some(height) = spec.antenna_height_m {
        profile.antenna_height_agl = height;
        changes.push(format!("antenna height {height} m"));
    }
    if let Some(reference) = spec.antenna_height_reference.as_deref() {
        profile.antenna_height_reference = parse_height_reference(reference)?;
        changes.push(format!("height reference {reference}"));
    }
    if let Some(loss) = spec.system_loss_db {
        profile.system_loss_db = loss;
        changes.push(format!("system loss {loss} dB"));
    }
    if let Some(azimuth) = spec.antenna_azimuth_deg {
        profile.antenna_azimuth_deg = azimuth.rem_euclid(360.0);
        profile.antenna_directional = true;
        changes.push(format!("aimed at {azimuth} degrees true"));
    }

    let affected: Vec<NodeId> = session
        .mesh
        .nodes()
        .filter(|node| node.system_id.as_deref() == Some(id))
        .map(|node| node.id)
        .collect();
    session.mesh.add_system(profile);

    let summary = if replacing {
        format!(
            "replaced system profile {id} ({}), affecting {} node(s)",
            changes.join(", "),
            affected.len()
        )
    } else {
        format!("created system profile {id} ({})", changes.join(", "))
    };

    let links_invalidated = !affected.is_empty() && invalidate_links(&mut session.mesh);
    Ok(EditOutcome {
        changed_node_ids: affected,
        changes: vec![summary],
        links_invalidated,
    })
}

/// Removes a system profile.
///
/// Refuses while nodes still inherit from it: they would silently fall back to
/// defaults, changing every prediction for them with nothing to show why.
pub fn remove_system(session: &mut Session, id: &str) -> Result<EditOutcome, String> {
    let id = id.trim();
    if session.mesh.get_system(id).is_none() {
        return Err(format!("no system profile has ID {id:?}"));
    }
    let users: Vec<String> = session
        .mesh
        .nodes()
        .filter(|node| node.system_id.as_deref() == Some(id))
        .map(|node| node.name.clone())
        .collect();
    if !users.is_empty() {
        return Err(format!(
            "{} node(s) still use {id:?}: {}. Move them to another profile first, or they would \
             silently fall back to defaults.",
            users.len(),
            users.iter().take(6).cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    session.mesh.remove_system(id);
    Ok(EditOutcome {
        changed_node_ids: Vec::new(),
        changes: vec![format!("removed system profile {id}")],
        links_invalidated: false,
    })
}

/// Imports a Radio Mobile network into this one.
///
/// Reads `path` (blocking file I/O, so a worker) and mutates the in-memory session only. Stored
/// links are cleared whenever the import adds nodes or changes systems. A failed import leaves
/// the mesh, including its solved links, unchanged.
pub fn import_radio_mobile(
    session: &mut Session,
    path: &std::path::Path,
) -> Result<ImportOutcome, String> {
    import_radio_mobile_into_groups(session, path, &[])
}

/// As [`import_radio_mobile`], adding the nodes it brings in to `groups`.
pub fn import_radio_mobile_into_groups(
    session: &mut Session,
    path: &std::path::Path,
    groups: &[String],
) -> Result<ImportOutcome, String> {
    let target = super::import::group_target(groups)?;
    let result = crate::graph::rm_import::import_rm_network(path, &mut session.mesh)?;
    session
        .mesh
        .assign_import_groups(&result.added_node_ids, &target);
    let mut notes = Vec::new();
    if !result.units_with_multiple_systems.is_empty() {
        notes.push(format!(
            "{} unit(s) referenced more than one system and took the first: {}",
            result.units_with_multiple_systems.len(),
            result.units_with_multiple_systems.join(", ")
        ));
    }
    if !result.node_collisions.is_empty() {
        notes.push(format!(
            "{} incoming unit(s) collided with existing nodes by name",
            result.node_collisions.len()
        ));
    }
    let cleared_links = if result.added_nodes > 0 || result.changed_systems > 0 {
        // The shared importer clears links before publishing its successful transaction.
        notes.push("stored link calculations were invalidated by network or system changes; solve links again".to_string());
        true
    } else {
        false
    };
    Ok(ImportOutcome {
        added_nodes: result.added_nodes,
        unchanged_nodes: result.unchanged_nodes,
        changed_systems: result.changed_systems,
        collisions: result.node_collisions.len(),
        cleared_links,
        notes,
        summary: format!(
            "imported {}: {} node(s) added, {} unchanged, {} system profile(s) changed{}",
            path.display(),
            result.added_nodes,
            result.unchanged_nodes,
            result.changed_systems,
            if cleared_links {
                "; stored links invalidated"
            } else {
                ""
            }
        ),
    })
}

/// What a Radio Mobile import did.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ImportOutcome {
    pub added_nodes: usize,
    pub unchanged_nodes: usize,
    pub changed_systems: usize,
    pub collisions: usize,
    pub cleared_links: bool,
    pub notes: Vec<String>,
    pub summary: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless::session::SessionStore;

    #[test]
    fn builtin_selection_old_network_lists_and_resolves_pocket_without_mutation() {
        let state =
            serde_json::from_str(r#"{"nodes":[],"links":[],"systems":{},"frequency_mhz":915.0}"#)
                .unwrap();
        let mesh = MeshNetwork::from_state(state);
        let before = serde_json::to_value(mesh.to_state()).unwrap();
        let systems = system_views(&mesh);
        let pocket = systems
            .iter()
            .find(|system| system.name == "Pocket Node")
            .unwrap();
        assert_eq!(pocket.id, "ridgecast.builtin.pocket-node.v1");
        assert_eq!(pocket.antenna_gain_dbi, 0.0);
        assert_eq!(resolve_system_in(&mesh, "pocket node").unwrap(), pocket.id);
        assert_eq!(serde_json::to_value(mesh.to_state()).unwrap(), before);
    }

    #[test]
    fn builtin_selection_node_add_and_patch_materialize_only_valid_selected_profiles() {
        let (store, id) = session_with(Vec::new());
        store
            .with_mut(&id, |session| session.mesh.systems_mut().clear())
            .unwrap();
        let mut pocket = node("Pocket", 47.5, -122.0);
        pocket.system = Some("Pocket Node".into());
        let mut invalid = node("Invalid", 47.6, -122.1);
        invalid.antenna_height_m = Some(5_000.0);
        assert!(
            store
                .with_mut(&id, |session| add_nodes(
                    session,
                    vec![pocket.clone(), invalid]
                ))
                .unwrap()
                .is_err()
        );
        store
            .with(&id, |session| assert!(session.mesh.systems.is_empty()))
            .unwrap();
        let outcome = store
            .with_mut(&id, |session| add_nodes(session, vec![pocket]))
            .unwrap()
            .unwrap();
        let pocket_id = crate::graph::models::POCKET_NODE_SYSTEM_ID;
        store
            .with(&id, |session| {
                assert_eq!(session.mesh.systems.len(), 1);
                assert_eq!(
                    session.mesh.get_system(pocket_id).unwrap().name,
                    "Pocket Node"
                );
                assert_eq!(
                    session
                        .mesh
                        .resolve_node(outcome.changed_node_ids[0])
                        .unwrap()
                        .antenna_gain_dbi,
                    0.0
                );
            })
            .unwrap();
        let patch = NodePatch {
            system: Some("Tower".into()),
            ..Default::default()
        };
        let invalid_patch = NodePatch {
            antenna_height_m: Some(5_000.0),
            ..patch.clone()
        };
        assert!(
            store
                .with_mut(&id, |session| update_node(
                    session,
                    outcome.changed_node_ids[0],
                    &invalid_patch
                ))
                .unwrap()
                .is_err()
        );
        store
            .with(&id, |session| assert_eq!(session.mesh.systems.len(), 1))
            .unwrap();
        store
            .with_mut(&id, |session| {
                update_node(session, outcome.changed_node_ids[0], &patch)
            })
            .unwrap()
            .unwrap();
        store
            .with(&id, |session| {
                assert_eq!(session.mesh.systems.len(), 2);
                assert_eq!(
                    session
                        .mesh
                        .resolve_node(outcome.changed_node_ids[0])
                        .unwrap()
                        .antenna_height_agl,
                    33.0
                );
            })
            .unwrap();
    }

    #[test]
    fn builtin_selection_custom_named_pocket_requires_id_and_new_profiles_use_narrow_bandwidth() {
        let (store, id) = session_with(Vec::new());
        store
            .with_mut(&id, |session| session.mesh.systems_mut().clear())
            .unwrap();
        let spec = SystemSpec {
            id: "custom-pocket".into(),
            name: Some("Pocket Node".into()),
            ..Default::default()
        };
        store
            .with_mut(&id, |session| upsert_system(session, &spec))
            .unwrap()
            .unwrap();
        store
            .with(&id, |session| {
                assert!(
                    resolve_system_in(&session.mesh, "Pocket Node")
                        .unwrap_err()
                        .contains("Use the system ID")
                );
                assert_eq!(
                    resolve_system_in(&session.mesh, "custom-pocket").unwrap(),
                    "custom-pocket"
                );
                assert_eq!(
                    session
                        .mesh
                        .get_system("custom-pocket")
                        .unwrap()
                        .noise_equivalent_bandwidth_hz,
                    62_500.0
                );
            })
            .unwrap();
    }

    fn session_with(nodes: Vec<NewNode>) -> (SessionStore, super::super::session::SessionId) {
        let store = SessionStore::new();
        let id = store.create(Some(915.0)).unwrap();
        if !nodes.is_empty() {
            store
                .with_mut(&id, |session| add_nodes(session, nodes))
                .unwrap()
                .unwrap();
        }
        (store, id)
    }

    fn node(name: &str, lat: f64, lon: f64) -> NewNode {
        NewNode {
            name: name.to_string(),
            lat,
            lon,
            ..NewNode::default()
        }
    }

    #[test]
    fn adding_nodes_mints_ids_and_reports_them() {
        let (store, id) = session_with(vec![
            node("Phinney", 47.676, -122.355),
            node("Ballard", 47.669, -122.384),
        ]);
        let views = store
            .with(&id, |session| node_views(&session.mesh))
            .unwrap();
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].name, "Phinney");
        assert_ne!(views[0].id, views[1].id);
        // Effective values come from the default system profile, not from zero.
        assert!(views[0].effective_tx_power_dbm != 0.0);
    }

    #[test]
    fn a_node_with_no_name_is_refused_and_nothing_is_added() {
        let (store, id) = session_with(Vec::new());
        let outcome = store
            .with_mut(&id, |session| {
                add_nodes(
                    session,
                    vec![node("Good", 47.5, -122.0), node("  ", 47.6, -122.1)],
                )
            })
            .unwrap();
        assert!(outcome.is_err());
        // Validation happens before any mutation, so the good node is not added
        // either: a half-applied batch is worse than a rejected one.
        let views = store
            .with(&id, |session| node_views(&session.mesh))
            .unwrap();
        assert!(views.is_empty(), "added {} nodes", views.len());
    }

    #[test]
    fn names_with_control_characters_or_excess_length_are_refused() {
        let (store, id) = session_with(vec![node("Phinney", 47.676, -122.355)]);
        let node_id = store
            .with(&id, |session| node_views(&session.mesh)[0].id)
            .unwrap();
        for bad in [
            "Two\nLines",
            "Tab\there",
            "Bell\u{7}",
            &"x".repeat(MAX_NAME_CHARS + 1),
        ] {
            let added = store
                .with_mut(&id, |session| {
                    add_nodes(session, vec![node(bad, 47.6, -122.1)])
                })
                .unwrap();
            assert!(added.is_err(), "added {bad:?}");

            let patch = NodePatch {
                name: Some(bad.to_string()),
                ..NodePatch::default()
            };
            let renamed = store
                .with_mut(&id, |session| update_node(session, node_id, &patch))
                .unwrap();
            assert!(renamed.is_err(), "renamed to {bad:?}");

            let spec = SystemSpec {
                id: "Base".to_string(),
                name: Some(bad.to_string()),
                ..SystemSpec::default()
            };
            let upserted = store
                .with_mut(&id, |session| upsert_system(session, &spec))
                .unwrap();
            assert!(upserted.is_err(), "system named {bad:?}");
        }
        let names = store
            .with(&id, |session| node_views(&session.mesh))
            .unwrap();
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].name, "Phinney");
    }

    #[test]
    fn ordinary_punctuation_and_accents_in_names_are_kept() {
        let (store, id) = session_with(vec![node(
            "Mt. Rainier – Paradise (N7XYZ) & Co",
            46.8,
            -121.7,
        )]);
        let views = store
            .with(&id, |session| node_views(&session.mesh))
            .unwrap();
        assert_eq!(views[0].name, "Mt. Rainier – Paradise (N7XYZ) & Co");
    }

    #[test]
    fn a_transposed_coordinate_is_refused() {
        let (store, id) = session_with(Vec::new());
        let outcome = store
            .with_mut(&id, |session| {
                add_nodes(session, vec![node("Backwards", -122.3, 47.6)])
            })
            .unwrap();
        assert!(outcome.is_err());
    }

    #[test]
    fn an_unknown_system_profile_is_refused_with_a_pointer() {
        let (store, id) = session_with(Vec::new());
        let mut with_system = node("Phinney", 47.676, -122.355);
        with_system.system = Some("No Such System".to_string());
        let error = store
            .with_mut(&id, |session| add_nodes(session, vec![with_system]))
            .unwrap()
            .unwrap_err();
        assert!(error.contains("list_systems"), "{error}");
    }

    #[test]
    fn an_implausible_antenna_height_is_refused() {
        let (store, id) = session_with(Vec::new());
        let mut too_high = node("Sky", 47.5, -122.0);
        too_high.antenna_height_m = Some(5_000.0);
        assert!(
            store
                .with_mut(&id, |session| add_nodes(session, vec![too_high]))
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn a_patch_reports_each_change_in_words() {
        let (store, id) = session_with(vec![node("Phinney", 47.676, -122.355)]);
        let node_id = store
            .with(&id, |session| node_views(&session.mesh)[0].id)
            .unwrap();
        let patch = NodePatch {
            name: Some("Phinney Ridge".to_string()),
            antenna_height_m: Some(20.0),
            is_backbone: Some(true),
            ..NodePatch::default()
        };
        let outcome = store
            .with_mut(&id, |session| update_node(session, node_id, &patch))
            .unwrap()
            .unwrap();
        assert_eq!(outcome.changed_node_ids, vec![node_id]);
        assert!(outcome.changes.iter().any(|line| line.contains("renamed")));
        assert!(outcome.changes.iter().any(|line| line.contains("20 m")));
        assert!(outcome.changes.iter().any(|line| line.contains("backbone")));
    }

    #[test]
    fn an_empty_patch_is_refused_rather_than_silently_doing_nothing() {
        let (store, id) = session_with(vec![node("Phinney", 47.676, -122.355)]);
        let node_id = store
            .with(&id, |session| node_views(&session.mesh)[0].id)
            .unwrap();
        let error = store
            .with_mut(&id, |session| {
                update_node(session, node_id, &NodePatch::default())
            })
            .unwrap()
            .unwrap_err();
        assert!(error.contains("changes nothing"), "{error}");
    }

    #[test]
    fn service_readiness_zero_link_solve_expires_after_radio_edits() {
        use crate::headless::{
            analyze::{self, AnalysisKind, AnalysisRequest},
            engine::TestEngine,
            jobs::JobContext,
            links::run_solve,
        };
        let engine = TestEngine::new();
        let mut hub = node("Hub", 0., 0.);
        hub.is_backbone = Some(true);
        let (store, id) = session_with(vec![hub, node("Remote", 0., 10.)]);
        let solve = || {
            run_solve(
                &engine,
                &store,
                &id,
                &JobContext::standalone("links", "Synthetic pair"),
            )
            .unwrap()
        };
        let analyze = || {
            store
                .with(&id, |session| {
                    analyze::run(
                        session,
                        &AnalysisRequest::new(AnalysisKind::BackboneConnectivity),
                        &crate::analysis::jobs::CancellationToken::new(),
                    )
                })
                .unwrap()
        };
        assert_eq!(solve().links_found, 0);
        assert!(analyze().is_ok());
        let remote = store.resolve_node(&id, "Remote").unwrap();
        let patch = |patch| {
            store
                .with_mut(&id, |session| update_node(session, remote, &patch))
                .unwrap()
                .unwrap()
        };
        assert!(
            !patch(NodePatch {
                name: Some("New name".into()),
                ..Default::default()
            })
            .links_invalidated
        );
        assert!(analyze().is_ok());
        let moved = patch(NodePatch {
            lon: Some(0.001),
            ..Default::default()
        });
        assert!(
            analyze().is_err(),
            "moving a radio must invalidate an empty solve"
        );
        assert!(moved.links_invalidated);
        solve();
        assert!(analyze().is_ok());
    }

    #[test]
    fn service_readiness_empty_graph_stamp_survives_only_non_rf_edits() {
        let (store, id) = session_with(vec![node("A", 0., 0.), node("B", 0., 1.)]);
        let radio = store.resolve_node(&id, "B").unwrap();
        store
            .with_mut(&id, |session| {
                let mut spec = SystemSpec {
                    id: "test".into(),
                    ..Default::default()
                };
                upsert_system(session, &spec).unwrap();
                update_node(
                    session,
                    radio,
                    &NodePatch {
                        system: Some("test".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
                session.mesh.links_inputs = Some("complete".into());
                spec.tx_power_dbm = Some(17.);
                assert!(upsert_system(session, &spec).unwrap().links_invalidated);
                assert!(session.mesh.links_inputs.is_none());
                session.mesh.links_inputs = Some("complete".into());
                let outcome = add_nodes(session, vec![node("C", 0., 2.)]).unwrap();
                assert!(outcome.links_invalidated && session.mesh.links_inputs.is_none());
                session.mesh.links_inputs = Some("complete".into());
                remove_nodes(session, &outcome.changed_node_ids).unwrap();
                assert!(session.mesh.links_inputs.is_none());
                session.mesh.links_inputs = Some("complete".into());
                let role = NodePatch {
                    role: Some("marker".into()),
                    ..Default::default()
                };
                assert!(
                    update_node(session, radio, &role)
                        .unwrap()
                        .links_invalidated
                );
                assert!(session.mesh.links_inputs.is_none());
            })
            .unwrap();
    }

    #[test]
    fn a_label_only_edit_does_not_invalidate_calculated_links() {
        let patch = NodePatch {
            name: Some("Renamed".to_string()),
            hidden: Some(true),
            ..NodePatch::default()
        };
        assert!(!patch.affects_propagation());

        let moved = NodePatch {
            lat: Some(47.6),
            ..NodePatch::default()
        };
        assert!(moved.affects_propagation());
    }

    #[test]
    fn aiming_an_antenna_makes_it_directional_and_wraps_the_bearing() {
        let (store, id) = session_with(vec![node("Phinney", 47.676, -122.355)]);
        let node_id = store
            .with(&id, |session| node_views(&session.mesh)[0].id)
            .unwrap();
        let patch = NodePatch {
            antenna_azimuth_deg: Some(400.0),
            ..NodePatch::default()
        };
        store
            .with_mut(&id, |session| update_node(session, node_id, &patch))
            .unwrap()
            .unwrap();
        let view = store
            .with(&id, |session| node_views(&session.mesh)[0].clone())
            .unwrap();
        assert!(view.antenna_directional);
        assert_eq!(view.antenna_azimuth_deg, Some(40.0));
    }

    #[test]
    fn removing_an_unknown_node_is_an_error() {
        let (store, id) = session_with(vec![node("Phinney", 47.676, -122.355)]);
        assert!(
            store
                .with_mut(&id, |session| remove_nodes(session, &[9_999]))
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn a_failed_removal_leaves_every_node_in_place() {
        let (store, id) = session_with(vec![node("Phinney", 47.676, -122.355)]);
        let node_id = store
            .with(&id, |session| node_views(&session.mesh)[0].id)
            .unwrap();
        assert!(
            store
                .with_mut(&id, |session| remove_nodes(session, &[node_id, 9_999]))
                .unwrap()
                .is_err()
        );
        assert!(
            store
                .with_mut(&id, |session| remove_nodes(session, &[node_id, node_id]))
                .unwrap()
                .is_err()
        );
        assert_eq!(
            store
                .with(&id, |session| node_views(&session.mesh))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn removing_a_node_reports_it_by_name() {
        let (store, id) = session_with(vec![node("Phinney", 47.676, -122.355)]);
        let node_id = store
            .with(&id, |session| node_views(&session.mesh)[0].id)
            .unwrap();
        let outcome = store
            .with_mut(&id, |session| remove_nodes(session, &[node_id]))
            .unwrap()
            .unwrap();
        assert!(outcome.changes[0].contains("Phinney"));
        assert!(
            store
                .with(&id, |session| node_views(&session.mesh))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_new_network_reports_its_starter_system_profiles() {
        let (store, id) = session_with(Vec::new());
        let systems = store
            .with(&id, |session| system_views(&session.mesh))
            .unwrap();
        assert_eq!(
            systems.len(),
            crate::graph::models::SystemProfile::starter_set().len()
        );
        assert!(systems.iter().all(|sys| sys.used_by_node_count == 0));
    }

    #[test]
    fn a_freshly_built_network_has_no_links_yet() {
        let (store, id) = session_with(vec![node("A", 47.5, -122.0), node("B", 47.6, -122.1)]);
        // Links are a result of solving, not something adding nodes produces.
        assert!(
            store
                .with(&id, |session| link_views(&session.mesh))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn every_role_and_height_reference_name_parses_back() {
        for node_type in [NodeType::Repeater, NodeType::User, NodeType::Marker] {
            assert_eq!(parse_role(role_name(&node_type)).unwrap(), node_type);
        }
        for reference in HeightReference::ALL {
            assert_eq!(
                parse_height_reference(reference_name(reference)).unwrap(),
                reference
            );
        }
        assert!(parse_role("gateway").is_err());
        assert!(parse_height_reference("sea level").is_err());
    }

    #[test]
    fn the_common_aliases_for_a_height_reference_are_accepted() {
        // People and models write these interchangeably; refusing "AGL" would be
        // pedantic when the meaning is unambiguous.
        assert_eq!(
            parse_height_reference("AGL").unwrap(),
            HeightReference::Ground
        );
        assert_eq!(
            parse_height_reference("dsm").unwrap(),
            HeightReference::Surface
        );
    }

    #[test]
    fn a_new_system_profile_is_created_and_reported() {
        let (store, id) = session_with(Vec::new());
        let spec = SystemSpec {
            id: "Base 5W".to_string(),
            name: Some("Base 5W".to_string()),
            tx_power_dbm: Some(37.0),
            antenna_gain_dbi: Some(9.0),
            antenna_height_m: Some(20.0),
            ..SystemSpec::default()
        };
        let outcome = store
            .with_mut(&id, |session| upsert_system(session, &spec))
            .unwrap()
            .unwrap();
        assert!(
            outcome.changes[0].contains("created"),
            "{:?}",
            outcome.changes
        );
        let systems = store
            .with(&id, |session| system_views(&session.mesh))
            .unwrap();
        let created = systems
            .iter()
            .find(|system| system.id == "Base 5W")
            .expect("the profile exists");
        assert_eq!(created.tx_power_dbm, 37.0);
        assert_eq!(created.antenna_height_m, 20.0);
    }

    #[test]
    fn editing_a_profile_keeps_what_the_caller_did_not_name() {
        let (store, id) = session_with(Vec::new());
        let base = SystemSpec {
            id: "Shared".to_string(),
            tx_power_dbm: Some(30.0),
            antenna_gain_dbi: Some(6.0),
            ..SystemSpec::default()
        };
        store
            .with_mut(&id, |s| upsert_system(s, &base))
            .unwrap()
            .unwrap();

        // Only the gain is named; the power must survive.
        let patch = SystemSpec {
            id: "Shared".to_string(),
            antenna_gain_dbi: Some(12.0),
            ..SystemSpec::default()
        };
        store
            .with_mut(&id, |s| upsert_system(s, &patch))
            .unwrap()
            .unwrap();

        let systems = store
            .with(&id, |session| system_views(&session.mesh))
            .unwrap();
        let edited = systems.iter().find(|system| system.id == "Shared").unwrap();
        assert_eq!(edited.antenna_gain_dbi, 12.0);
        assert_eq!(edited.tx_power_dbm, 30.0, "an unnamed field was reset");
    }

    #[test]
    fn a_profile_still_in_use_cannot_be_removed() {
        let (store, id) = session_with(Vec::new());
        let spec = SystemSpec {
            id: "InUse".to_string(),
            tx_power_dbm: Some(30.0),
            ..SystemSpec::default()
        };
        store
            .with_mut(&id, |s| upsert_system(s, &spec))
            .unwrap()
            .unwrap();
        let mut using = node("Dependent", 47.5, -122.0);
        using.system = Some("InUse".to_string());
        store
            .with_mut(&id, |s| add_nodes(s, vec![using]))
            .unwrap()
            .unwrap();

        // Removing it would make the node fall back to defaults, changing every
        // prediction for it with nothing to show why.
        let error = store
            .with_mut(&id, |s| remove_system(s, "InUse"))
            .unwrap()
            .unwrap_err();
        assert!(error.contains("Dependent"), "{error}");
        assert!(error.contains("fall back to defaults"), "{error}");
    }

    #[test]
    fn an_unused_profile_can_be_removed() {
        let (store, id) = session_with(Vec::new());
        let spec = SystemSpec {
            id: "Spare".to_string(),
            tx_power_dbm: Some(30.0),
            ..SystemSpec::default()
        };
        store
            .with_mut(&id, |s| upsert_system(s, &spec))
            .unwrap()
            .unwrap();
        store
            .with_mut(&id, |s| remove_system(s, "Spare"))
            .unwrap()
            .unwrap();
        let systems = store
            .with(&id, |session| system_views(&session.mesh))
            .unwrap();
        assert!(!systems.iter().any(|system| system.id == "Spare"));
    }

    #[test]
    fn a_profile_needs_an_id_and_a_plausible_height() {
        let (store, id) = session_with(Vec::new());
        let blank = SystemSpec {
            id: "  ".to_string(),
            ..SystemSpec::default()
        };
        assert!(
            store
                .with_mut(&id, |s| upsert_system(s, &blank))
                .unwrap()
                .is_err()
        );

        let sky = SystemSpec {
            id: "Sky".to_string(),
            antenna_height_m: Some(5_000.0),
            ..SystemSpec::default()
        };
        assert!(
            store
                .with_mut(&id, |s| upsert_system(s, &sky))
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn removing_an_unknown_profile_is_an_error() {
        let (store, id) = session_with(Vec::new());
        assert!(
            store
                .with_mut(&id, |s| remove_system(s, "Nonexistent"))
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn failed_radio_mobile_import_preserves_session_mesh_and_solved_links() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("bad_System.csv"),
            "$System\nSystem ID\n1,Existing,100,0,0,a,9,4,-110\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("bad_Unit.csv"),
            "$Unit\nUnit ID\n1,Valid,1,47.1,-122.1\n2,Invalid,1,999,-122.2\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("bad_NetData.csv"),
            "$NetSystem\nNet/Unit,1,2\n1,1,1\n",
        )
        .unwrap();
        let (store, id) = session_with(vec![
            node("Existing A", 47.0, -122.0),
            node("Existing B", 47.2, -122.2),
        ]);
        store
            .with_mut(&id, |session| {
                session.mesh.add_system(SystemProfile {
                    id: "Existing".to_string(),
                    tx_power_dbm: 10.0,
                    ..Default::default()
                });
                let nodes: Vec<_> = session.mesh.nodes().map(|node| node.id).collect();
                session.mesh.add_link(crate::graph::models::DirectedLink {
                    source_id: nodes[0],
                    target_id: nodes[1],
                    snr_db: 20.0,
                    rsl_dbm: -75.0,
                    path_loss_db: 110.0,
                    receiver_noise: None,
                    provenance: Default::default(),
                });
                session.mesh.links_inputs = Some("solved-inputs".to_string());
            })
            .unwrap();
        let before = store
            .with(&id, |session| {
                serde_json::to_value(session.mesh.to_state()).unwrap()
            })
            .unwrap();

        let error = store
            .with_mut(&id, |session| {
                import_radio_mobile(session, &dir.path().join("bad_Unit.csv"))
            })
            .unwrap()
            .unwrap_err();

        assert!(error.contains("Invalid latitude"), "{error}");
        let after = store
            .with(&id, |session| {
                serde_json::to_value(session.mesh.to_state()).unwrap()
            })
            .unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn radio_mobile_import_invalidates_stored_links_on_changes() {
        let (store, id) = session_with(Vec::new());
        let prefix_path = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
            .join("example-rm-imports")
            .join("seattlenet_Unit.csv");

        store
            .with_mut(&id, |s| {
                let n1 = s.mesh.generate_node_id();
                s.mesh.add_node(crate::graph::models::NodeProfile {
                    id: n1,
                    name: "InitialNode1".to_string(),
                    lat: 45.0,
                    lon: -120.0,
                    ..Default::default()
                });
                let n2 = s.mesh.generate_node_id();
                s.mesh.add_node(crate::graph::models::NodeProfile {
                    id: n2,
                    name: "InitialNode2".to_string(),
                    lat: 45.1,
                    lon: -120.1,
                    ..Default::default()
                });
                s.mesh.add_link(crate::graph::models::DirectedLink {
                    source_id: n1,
                    target_id: n2,
                    snr_db: 20.0,
                    rsl_dbm: -75.0,
                    path_loss_db: 110.0,
                    receiver_noise: None,
                    provenance: Default::default(),
                });
                assert_eq!(s.mesh.links().count(), 1);

                let outcome = import_radio_mobile(s, &prefix_path).expect("import succeeds");
                assert!(outcome.added_nodes > 0);
                assert!(outcome.cleared_links);
                assert_eq!(
                    s.mesh.links().count(),
                    0,
                    "links must be cleared after import"
                );

                // Re-importing without changes leaves existing links alone
                s.mesh.add_link(crate::graph::models::DirectedLink {
                    source_id: n1,
                    target_id: n2,
                    snr_db: 20.0,
                    rsl_dbm: -75.0,
                    path_loss_db: 110.0,
                    receiver_noise: None,
                    provenance: Default::default(),
                });
                assert_eq!(s.mesh.links().count(), 1);
                let outcome2 =
                    import_radio_mobile(s, &prefix_path).expect("second import succeeds");
                assert_eq!(outcome2.added_nodes, 0);
                assert_eq!(outcome2.changed_systems, 0);
                assert!(!outcome2.cleared_links);
                assert_eq!(
                    s.mesh.links().count(),
                    1,
                    "unchanged reimport preserves links"
                );
                Ok::<(), String>(())
            })
            .unwrap()
            .unwrap();
    }
}
