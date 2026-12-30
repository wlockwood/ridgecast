//! Importer for Radio Mobile CSV exports (`<prefix>_Unit/_System/_NetData/_Network.csv`).
//!
//! Each file is a sequence of `$Block` sections followed by a header row and data rows. Parsing is
//! tolerant of ragged rows (`flexible`) and falls back to defaults for unparseable numbers, but
//! rejects out-of-range unit coordinates. Runs synchronously on the caller, so call it from a
//! file worker.

use super::models::{NodeId, NodeProfile, SystemProfile};
use super::routing::MeshNetwork;
use csv::ReaderBuilder;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// A unit that already exists here (same name and coordinates) but differs from the imported
/// one. Left unapplied so the UI can ask which side wins.
#[derive(Debug, Clone)]
pub struct RmNodeCollision {
    pub ours: NodeProfile,
    pub theirs: NodeProfile,
}

/// Outcome of one Radio Mobile import.
#[derive(Debug)]
pub struct RmImportResult {
    /// Names of units assigned different systems in different (non-excluded) nets; the import
    /// picks one (see `import_rm_network`) and reports the rest here.
    pub units_with_multiple_systems: Vec<String>,
    pub added_nodes: usize,
    /// Node IDs newly added to the network during this import.
    pub added_node_ids: Vec<NodeId>,
    /// Units that matched an existing node exactly and were skipped.
    pub unchanged_nodes: usize,
    /// Imported systems that were new or differed from the one already stored under that ID.
    /// All imported systems are written regardless.
    pub changed_systems: usize,
    pub node_collisions: Vec<RmNodeCollision>,
}

/// Bound CSV bytes before a single wide row can grow the CSV parser's scratch space.
fn reader(path: &Path) -> Result<csv::Reader<std::io::Cursor<Vec<u8>>>, String> {
    use std::io::Read;
    const LIMIT: u64 = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > LIMIT {
        return Err("Radio Mobile CSV exceeds 16 MiB".into());
    }
    Ok(ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(std::io::Cursor::new(bytes)))
}

fn number(text: &str, default: f64) -> Result<f64, String> {
    let n = text.parse().unwrap_or(default);
    if n.is_finite() {
        Ok(n)
    } else {
        Err("Radio Mobile RF values must be finite".into())
    }
}

/// Net IDs flagged visible in the optional Network.csv.
fn parse_visible_networks(network_file: &Path) -> Result<HashSet<String>, String> {
    let mut visible_nets = HashSet::new();
    let mut net_reader = reader(network_file)?;
    let mut in_net_block = false;
    let mut net_id_col = None;
    let mut visible_col = None;
    for record in net_reader.records() {
        let result = record.map_err(|e| e.to_string())?;
        if result.is_empty() {
            continue;
        }
        if result[0].starts_with('$') {
            in_net_block = result[0] == *"$Net";
            net_id_col = None;
            visible_col = None;
            continue;
        }
        if !in_net_block {
            continue;
        }
        if net_id_col.is_none() {
            for (col_idx, value) in result.iter().enumerate() {
                if value.eq_ignore_ascii_case("Net ID") {
                    net_id_col = Some(col_idx);
                } else if value.eq_ignore_ascii_case("Visible") {
                    visible_col = Some(col_idx);
                }
            }
        } else if let (Some(net_id_col), Some(visible_col)) = (net_id_col, visible_col)
            && net_id_col < result.len()
            && visible_col < result.len()
        {
            let net_id = result[net_id_col].to_string();
            let visible = &result[visible_col];
            if visible == "1" || visible.eq_ignore_ascii_case("true") {
                visible_nets.insert(net_id);
            }
        }
    }
    Ok(visible_nets)
}

/// Imports the Unit/System/NetData(/Network) CSV set that shares `prefix_path`'s prefix into
/// `mesh` (systems overwritten by ID, new nodes added).
///
/// A unit in several nets takes its system and antenna height from the first visible net, else
/// the lowest-numbered net where it has a system and a nonzero role. Units in no visible net
/// (when any net is marked visible) or disabled in the file are imported hidden; units disabled in
/// the file are also imported disabled. Errors on missing files, unreadable CSV, or invalid
/// coordinates leave `mesh` unchanged. A successful import clears solved links when it adds
/// nodes or changes systems; an unchanged re-import preserves them.
pub fn import_rm_network(
    prefix_path: &Path,
    mesh: &mut MeshNetwork,
) -> Result<RmImportResult, String> {
    // Share graph/catalog storage until the candidate is mutated. The analysis snapshot omits
    // unrelated authored settings, so copy the full configuration before publishing it.
    let mut candidate = mesh.analysis_source_snapshot();
    candidate.config = mesh.config.clone();
    let result = import_into_candidate(prefix_path, &mut candidate)?;
    if result.added_nodes > 0 || result.changed_systems > 0 {
        candidate.clear_links();
    }
    *mesh = candidate;
    Ok(result)
}

fn import_into_candidate(
    prefix_path: &Path,
    mesh: &mut MeshNetwork,
) -> Result<RmImportResult, String> {
    let base_name = prefix_path
        .file_stem()
        .ok_or("Invalid file")?
        .to_string_lossy()
        .to_string();
    let dir = prefix_path.parent().unwrap_or(Path::new(""));

    // Extract prefix, e.g. "seattlenet" from "seattlenet_Unit.csv"
    let prefix = if base_name.ends_with("_Unit") {
        base_name.trim_end_matches("_Unit").to_string()
    } else if base_name.ends_with("_System") {
        base_name.trim_end_matches("_System").to_string()
    } else if base_name.ends_with("_NetData") {
        base_name.trim_end_matches("_NetData").to_string()
    } else if base_name.ends_with("_Network") {
        base_name.trim_end_matches("_Network").to_string()
    } else {
        base_name.clone()
    };

    let unit_file = dir.join(format!("{}_Unit.csv", prefix));
    let system_file = dir.join(format!("{}_System.csv", prefix));
    let netdata_file = dir.join(format!("{}_NetData.csv", prefix));
    let network_file = dir.join(format!("{}_Network.csv", prefix));

    if !unit_file.exists() || !system_file.exists() || !netdata_file.exists() {
        return Err(format!(
            "Missing one or more required CSV files for prefix '{}'",
            prefix
        ));
    }

    // 0. Parse Network.csv (if present) to find visible network IDs
    let visible_nets = if network_file.exists() {
        parse_visible_networks(&network_file)?
    } else {
        HashSet::new()
    };

    // 1. Parse Systems
    let mut systems = HashMap::new();
    let mut used_system_ids: HashSet<String> = HashSet::new();
    let mut sys_reader = reader(&system_file)?;
    let mut in_system_block = false;
    for result in sys_reader.records() {
        let record = result.map_err(|e| e.to_string())?;
        if record.is_empty() {
            continue;
        }
        if record[0].starts_with('$') {
            in_system_block = record[0] == *"$System";
            continue; // Skip the $System line
        }
        if in_system_block {
            if record[0] == *"System ID" {
                continue; // Skip header
            }
            if record.len() < 9 {
                return Err("Truncated Radio Mobile system record".into());
            }
            let id = record[0].to_string();
            let name = record[1].to_string();
            if id.trim().is_empty()
                || id.len() > 64
                || systems.contains_key(&id)
                || name.trim().is_empty()
                || name.len() > 1024
            {
                return Err("Invalid or duplicate Radio Mobile system ID or name".into());
            }
            let watts = number(&record[2], 1.)?;
            let tx_power_w = if watts > 0. { watts } else { 1. };
            let tx_power_dbm = 10.0 * tx_power_w.log10() + 30.0;
            let line_loss: f64 = number(&record[3], 0.0)?;
            let ant_gain: f64 = number(&record[6], 2.1)?;
            let ant_height: f64 = number(&record[7], 2.0)?;
            let rx_thresh: f64 = number(&record[8], -100.0)?;

            // Keyed by name, not the CSV's numeric ID, so nodes reference readable IDs and
            // re-imports line up. A second system in this file reusing a name gets the CSV
            // ID appended. Keep appending when that generated ID is itself another CSV
            // name, preserving every source profile and deterministic re-import IDs.
            let mut system_id = name.clone();
            while !used_system_ids.insert(system_id.clone()) {
                if system_id.len() > 1024 {
                    return Err("Radio Mobile system name collision limit exceeded".into());
                }
                system_id.push_str(&format!(" ({id})"));
            }
            let profile = SystemProfile {
                id: system_id,
                name: name.clone(),
                tx_power_dbm,
                rx_sensitivity_dbm: rx_thresh,
                antenna_gain_dbi: ant_gain,
                antenna_height_agl: ant_height,
                system_loss_db: line_loss,
                ..SystemProfile::default()
            };
            systems.insert(id, profile);
        }
    }

    let changed_systems = systems
        .values()
        .filter(|system| mesh.get_system(&system.id) != Some(*system))
        .count();
    for sys in systems.values() {
        mesh.add_system(sys.clone());
    }

    // 2. Parse NetData to collect per-(net_id, unit_id) role, system, and antenna height
    #[derive(Default, Debug)]
    struct NetUnitEntry {
        system_id: Option<String>,
        ant_height_agl: Option<f64>,
        role: Option<u32>,
    }

    // Map: (net_id, unit_id) -> NetUnitEntry
    let mut net_unit_map: HashMap<(String, String), NetUnitEntry> = HashMap::new();
    let mut unit_ids_in_netdata = Vec::new();
    let mut current_block = String::new();

    let mut nd_reader = reader(&netdata_file)?;

    for result in nd_reader.records() {
        let record = result.map_err(|e| e.to_string())?;
        if record.is_empty() {
            continue;
        }

        if record[0].starts_with('$') {
            current_block = record[0].to_string();
            continue;
        }

        if &record[0] == "Net/Unit" {
            unit_ids_in_netdata.clear();
            let mut headers = HashSet::new();
            for i in 1..record.len() {
                if record[i].len() > 64 || !headers.insert(&record[i]) {
                    return Err("Invalid or duplicate NetData unit column".into());
                }
                unit_ids_in_netdata.push(record[i].to_string());
            }
        } else {
            if record[0].len() > 64 {
                return Err("Radio Mobile network ID exceeds 64 bytes".into());
            }
            let net_id = record[0].to_string();
            for i in 1..record.len() {
                let val = record[i].trim();
                if val.is_empty() {
                    continue;
                }
                if let Some(unit_id) = unit_ids_in_netdata.get(i - 1) {
                    if net_unit_map.len() >= 500_000 {
                        return Err("Radio Mobile exceeds 500,000 network assignments".into());
                    }
                    let entry = net_unit_map
                        .entry((net_id.clone(), unit_id.clone()))
                        .or_default();
                    match current_block.as_str() {
                        "$NetRole" => {
                            if let Ok(r) = val.parse::<u32>() {
                                entry.role = Some(r);
                            }
                        }
                        "$NetSystem" => {
                            entry.system_id = Some(val.to_string());
                        }
                        "$NetAntHeight" => {
                            if let Ok(h) = val.parse::<f64>() {
                                if !h.is_finite() {
                                    return Err("Invalid Radio Mobile antenna height".into());
                                }
                                entry.ant_height_agl = Some(h);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    struct UnitResolvedNet {
        system_id: Option<String>,
        ant_height_agl: Option<f64>,
        has_multiple_systems: bool,
        is_in_visible_net: bool,
    }

    let mut entries_by_unit: HashMap<String, Vec<(String, NetUnitEntry)>> = HashMap::new();
    for ((net_id, unit_id), entry) in net_unit_map {
        entries_by_unit
            .entry(unit_id)
            .or_default()
            .push((net_id, entry));
    }

    let mut unit_net_resolved: HashMap<String, UnitResolvedNet> = HashMap::new();

    for (unit_id, mut unit_entries) in entries_by_unit {
        // Sort by net_id numerically if possible, for deterministic selection
        unit_entries.sort_by_key(|(net_id, _)| net_id.parse::<u32>().unwrap_or(u32::MAX));

        // Candidates must have a system_id and role != Some(0)
        let candidates: Vec<(&String, &NetUnitEntry)> = unit_entries
            .iter()
            .filter(|(_, entry)| {
                entry.system_id.is_some() && entry.role.is_none_or(|role| role > 0)
            })
            .map(|(net_id, entry)| (net_id, entry))
            .collect();

        // Check if unit is assigned different systems across candidate nets
        let mut distinct_systems = HashSet::new();
        for (_, entry) in &candidates {
            if let Some(sys_id) = &entry.system_id {
                distinct_systems.insert(sys_id);
            }
        }
        let has_multiple_systems = distinct_systems.len() > 1;
        let is_in_visible_net = candidates
            .iter()
            .any(|(nid, _)| visible_nets.contains(*nid));

        // Select the active net: prefer visible networks first
        let selected_entry = candidates
            .iter()
            .find(|(nid, _)| visible_nets.contains(*nid))
            .copied()
            .or_else(|| candidates.first().copied())
            .or_else(|| unit_entries.first().map(|(net_id, entry)| (net_id, entry)));

        if let Some((_, entry)) = selected_entry {
            unit_net_resolved.insert(
                unit_id,
                UnitResolvedNet {
                    system_id: entry.system_id.clone(),
                    ant_height_agl: entry.ant_height_agl,
                    has_multiple_systems,
                    is_in_visible_net,
                },
            );
        }
    }

    // 3. Parse Units
    let mut unit_reader = reader(&unit_file)?;
    // A name and exact coordinates identify an existing site. Normalize signed
    // zero so bitwise lookup preserves f64 equality, including on re-import.
    let bits = |v: f64| if v == 0. { 0 } else { v.to_bits() };
    let mut locations = HashMap::new();
    for site in mesh.nodes() {
        locations
            .entry((site.name.clone(), bits(site.lat), bits(site.lon)))
            .or_insert(site.id);
    }
    let mut unit_ids = HashSet::new();
    let mut in_unit_block = false;
    let mut warnings = Vec::new();
    let mut added_nodes = 0;
    let mut added_node_ids = Vec::new();
    let mut unchanged_nodes = 0;
    let mut node_collisions = Vec::new();

    for result in unit_reader.records() {
        let record = result.map_err(|e| e.to_string())?;
        if record.is_empty() {
            continue;
        }
        if record[0].starts_with('$') {
            in_unit_block = record[0] == *"$Unit";
            continue;
        }
        if in_unit_block {
            if record[0] == *"Unit ID" {
                continue;
            }
            if record.len() < 5 {
                return Err("Truncated Radio Mobile unit record".into());
            }
            let unit_id = record[0].to_string();
            if unit_id.trim().is_empty() || unit_id.len() > 64 || !unit_ids.insert(unit_id.clone())
            {
                return Err("Invalid or duplicate Radio Mobile unit ID".into());
            }
            let unit_name = record[1].to_string();
            let enabled_str = record.get(2).map(|s| s.trim()).unwrap_or("1");
            let unit_enabled = !(enabled_str == "0" || enabled_str.eq_ignore_ascii_case("false"));
            let lat = record[3]
                .parse::<f64>()
                .ok()
                .filter(|lat| (-90.0..=90.0).contains(lat))
                .ok_or_else(|| format!("Invalid latitude for RM unit '{unit_name}'"))?;
            let lon = record[4]
                .parse::<f64>()
                .ok()
                .filter(|lon| (-180.0..=180.0).contains(lon))
                .ok_or_else(|| format!("Invalid longitude for RM unit '{unit_name}'"))?;

            let mut assigned_sys_name = None;
            let mut ant_height_agl = None;
            let mut node_enabled = unit_enabled;
            let mut node_hidden = false;

            if let Some(resolved) = unit_net_resolved.get(&unit_id) {
                if let Some(sys_id) = &resolved.system_id
                    && let Some(sys) = systems.get(sys_id)
                {
                    assigned_sys_name = Some(sys.id.clone());
                }
                ant_height_agl = resolved.ant_height_agl;
                if resolved.has_multiple_systems {
                    warnings.push(unit_name.clone());
                }
                if !visible_nets.is_empty() && !resolved.is_in_visible_net {
                    node_hidden = true;
                }
            } else if !visible_nets.is_empty() {
                node_hidden = true;
            }

            if !unit_enabled {
                node_enabled = false;
                node_hidden = true;
            }

            // A name and location together identify an RM unit. Exact
            // matches are idempotent; differing profiles are returned to
            // the UI for an explicit ours/theirs decision.
            let key = (unit_name.clone(), bits(lat), bits(lon));
            let existing = locations
                .get(&key)
                .and_then(|id| mesh.get_node(*id))
                .cloned();
            let node_id = match &existing {
                Some(node) => node.id,
                None => mesh.try_generate_node_id()?,
            };
            let imported_node = NodeProfile {
                id: node_id,
                name: unit_name,
                lat,
                lon,
                enabled: node_enabled,
                hidden: node_hidden,
                system_id: assigned_sys_name,
                attributes: existing
                    .as_ref()
                    .map(|node| node.attributes.clone())
                    .unwrap_or_default(),
                groups: existing
                    .as_ref()
                    .map(|node| node.groups.clone())
                    .unwrap_or_default(),
                antenna_height_agl: ant_height_agl,
                coverage_resolution_m: 10.0,
                ..NodeProfile::default()
            };
            match existing {
                Some(existing) if existing == imported_node => unchanged_nodes += 1,
                Some(existing) => node_collisions.push(RmNodeCollision {
                    ours: existing,
                    theirs: imported_node,
                }),
                None => {
                    locations.insert(key, imported_node.id);
                    added_node_ids.push(imported_node.id);
                    mesh.add_node(imported_node);
                    added_nodes += 1;
                }
            }
        }
    }

    if unit_ids.is_empty() {
        return Err("No Radio Mobile unit records found".into());
    }
    Ok(RmImportResult {
        units_with_multiple_systems: warnings,
        added_nodes,
        added_node_ids,
        unchanged_nodes,
        changed_systems,
        node_collisions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    // Cargo runs engine tests from the member directory. Both tutorial formats
    // ship at the workspace root and must describe the same sample network.
    const SEATTLENET_UNITS: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../example-rm-imports/seattlenet_Unit.csv"
    );
    const SEATTLENET_NETWORK: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../example-seattlenet.yaml");

    fn csv_fixture(systems: &str, units: &str, netdata: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (suffix, contents) in [("System", systems), ("Unit", units), ("NetData", netdata)] {
            std::fs::write(dir.path().join(format!("test_{suffix}.csv")), contents).unwrap();
        }
        dir
    }

    fn linked_mesh() -> MeshNetwork {
        let mut mesh = MeshNetwork::new();
        mesh.add_system(SystemProfile {
            id: "Foo".to_string(),
            tx_power_dbm: 10.0,
            ..Default::default()
        });
        for id in [1, 2] {
            assert_eq!(mesh.generate_node_id(), id);
            mesh.add_node(NodeProfile {
                id,
                name: format!("Existing {id}"),
                lat: 47.0,
                lon: -122.0,
                system_id: Some("Foo".to_string()),
                ..Default::default()
            });
        }
        mesh.add_link(crate::graph::models::DirectedLink {
            source_id: 1,
            target_id: 2,
            snr_db: 20.0,
            rsl_dbm: -75.0,
            path_loss_db: 110.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        mesh.links_inputs = Some("original-solve-inputs".to_string());
        mesh.config.snr_color_good = 42.0;
        mesh.config.coverage_range_m = 1234.0;
        mesh
    }

    #[test]
    fn malformed_radio_mobile_edits_are_transactional() {
        let system = "$System\n1,Foo,1,0,0,a,2,4,-110\n";
        let unit = "$Unit\n1,New,1,47,-122\n";
        for (systems, units, net) in [
            (system, "", ""),
            (system, "$Unit\n1,Missing", ""),
            (system, "$Unit\n1,A,1,1,2\n1,B,1,2,3", ""),
            ("$System\n1,X,Inf,0,0,a,2,4,-110", unit, ""),
            ("$System\n1,X,2,0,0,a,NaN,4,-110", unit, ""),
            (system, unit, "$NetAntHeight\nNet/Unit,1\n1,inf"),
            (system, unit, "$NetSystem\nNet/Unit,1,1\n1,1,1"),
        ] {
            let dir = csv_fixture(systems, units, net);
            let mut mesh = linked_mesh();
            let before = serde_json::to_value(mesh.to_state()).unwrap();
            assert!(import_rm_network(&dir.path().join("test_Unit.csv"), &mut mesh).is_err());
            assert_eq!(serde_json::to_value(mesh.to_state()).unwrap(), before);
        }
    }

    #[test]
    fn failed_import_preserves_mesh_even_after_valid_units() {
        for valid_unit in ["", "1,Valid,1,47.1,-122.1\n"] {
            let dir = csv_fixture(
                "$System\nSystem ID\n1,Foo,100,0,0,a,9,4,-110\n",
                &format!("$Unit\nUnit ID\n{valid_unit}2,Invalid,1,999,-122.2\n"),
                "$NetSystem\nNet/Unit,1,2\n1,1,1\n",
            );
            let mut mesh = linked_mesh();
            let before = serde_json::to_value(mesh.to_state()).unwrap();
            let revision = mesh.topology_revision();

            let error =
                import_rm_network(&dir.path().join("test_Unit.csv"), &mut mesh).unwrap_err();

            assert!(error.contains("Invalid latitude"), "{error}");
            assert_eq!(serde_json::to_value(mesh.to_state()).unwrap(), before);
            assert_eq!(mesh.topology_revision(), revision);
        }
    }

    #[test]
    fn exhausted_ids_discard_the_entire_radio_mobile_import_candidate() {
        let dir = csv_fixture(
            "$System\nSystem ID\n1,Foo,100,0,0,a,9,4,-110\n",
            "$Unit\nUnit ID\n1,New,1,47.1,-122.1\n2,Other,1,47.2,-122.2\n",
            "$NetSystem\nNet/Unit,1,2\n1,1,1\n",
        );
        let mut mesh = linked_mesh();
        mesh.add_node(NodeProfile {
            id: 0,
            name: "Original".into(),
            ..Default::default()
        });
        mesh.next_node_id = u32::MAX - 1;
        let before = serde_json::to_value(mesh.to_state()).unwrap();
        let path = dir.path().join("test_Unit.csv");
        assert!(
            import_rm_network(&path, &mut mesh)
                .unwrap_err()
                .contains("compact IDs")
        );
        assert_eq!(serde_json::to_value(mesh.to_state()).unwrap(), before);

        mesh.compact_node_ids();
        assert_eq!(import_rm_network(&path, &mut mesh).unwrap().added_nodes, 2);
    }

    #[test]
    fn successful_import_invalidates_links_and_preserves_authored_config() {
        let dir = csv_fixture(
            "$System\nSystem ID\n1,Foo,100,0,0,a,9,4,-110\n",
            "$Unit\nUnit ID\n1,New,1,47.1,-122.1\n",
            "$NetSystem\nNet/Unit,1\n1,1\n",
        );
        let mut mesh = linked_mesh();
        let config = mesh.config.clone();

        let result = import_rm_network(&dir.path().join("test_Unit.csv"), &mut mesh).unwrap();

        assert_eq!(result.added_nodes, 1);
        assert_eq!(result.changed_systems, 1);
        assert_eq!(mesh.links().count(), 0);
        assert_eq!(mesh.links_inputs, None);
        assert_eq!(mesh.config, config);
        assert_eq!(mesh.get_system("Foo").unwrap().tx_power_dbm, 50.0);
    }

    #[test]
    fn radio_mobile_conflict_preserves_local_site_metadata() {
        let dir = csv_fixture(
            "$System\nSystem ID\n1,Foo,100,0,0,a,9,4,-110\n",
            "$Unit\nUnit ID\n1,Existing 1,0,47.0,-122.0\n",
            "$NetSystem\nNet/Unit,1\n1,1\n",
        );
        let mut mesh = linked_mesh();
        let group = mesh.ensure_group_by_name("Field sites").unwrap();
        let mut node = mesh.get_node(1).unwrap().clone();
        node.add_group(group);
        node.attributes
            .insert("Contact".into(), "Morgan Lee".into());
        mesh.update_node(node.id, node.clone());

        let result = import_rm_network(&dir.path().join("test_Unit.csv"), &mut mesh).unwrap();
        let replacement = &result.node_collisions[0].theirs;
        assert!(!replacement.enabled);
        assert_eq!(replacement.groups, node.groups);
        assert_eq!(replacement.attributes, node.attributes);
    }

    #[test]
    fn system_suffix_collisions_preserve_unit_radios_and_reimport_identity() {
        let dir = csv_fixture(
            "$System\nSystem ID\n\
             1,Foo (2),1,0,0,a,1,4,-101\n\
             3,Foo,10,0,0,a,3,4,-103\n\
             4,Foo (2) (2),100,0,0,a,4,4,-104\n\
             5,Foo (2) (2) (2),1000,0,0,a,5,4,-105\n\
             2,Foo,10000,0,0,a,2,4,-102\n",
            "$Unit\nUnit ID\n\
             1,A,1,47.1,-122.1\n2,B,1,47.2,-122.2\n\
             3,C,1,47.3,-122.3\n4,D,1,47.4,-122.4\n5,E,1,47.5,-122.5\n",
            "$NetSystem\nNet/Unit,1,2,3,4,5\n1,1,3,4,5,2\n",
        );
        let mut mesh = MeshNetwork::new();
        let original_system_count = mesh.systems.len();
        let path = dir.path().join("test_Unit.csv");

        let first = import_rm_network(&path, &mut mesh).unwrap();

        assert_eq!(first.changed_systems, 5);
        assert_eq!(mesh.systems.len() - original_system_count, 5);
        for (name, power, gain, sensitivity) in [
            ("A", 30.0, 1.0, -101.0),
            ("B", 40.0, 3.0, -103.0),
            ("C", 50.0, 4.0, -104.0),
            ("D", 60.0, 5.0, -105.0),
            ("E", 70.0, 2.0, -102.0),
        ] {
            let node = mesh.nodes().find(|node| node.name == name).unwrap();
            let radio = mesh.resolve_node(node.id).unwrap();
            assert_eq!(radio.tx_power_dbm, power, "{name}");
            assert_eq!(radio.antenna_gain_dbi, gain, "{name}");
            assert_eq!(radio.rx_sensitivity_dbm, sensitivity, "{name}");
        }
        let before = serde_json::to_value(mesh.to_state()).unwrap();
        let second = import_rm_network(&path, &mut mesh).unwrap();
        assert_eq!(second.changed_systems, 0);
        assert_eq!(second.added_nodes, 0);
        assert_eq!(second.unchanged_nodes, 5);
        assert!(second.node_collisions.is_empty());
        assert_eq!(serde_json::to_value(mesh.to_state()).unwrap(), before);
    }

    #[test]
    fn visible_networks_stop_at_the_next_block() {
        let path = std::env::temp_dir().join(format!(
            "ridgecast-rm-network-{}-{:?}.csv",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(
            &path,
            "$Net\nNet ID,Visible\n7,1\n$Comment\nNet ID,Visible\n99,1\n",
        )
        .unwrap();

        assert_eq!(
            parse_visible_networks(&path).unwrap(),
            HashSet::from(["7".to_string()])
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn systems_sharing_a_name_stay_distinct() {
        let dir = std::env::temp_dir().join(format!("ridgecast-rm-dupe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("dupe_System.csv"),
            "\"$System\"\n\"System ID\",\"System name\",\"Tx power(W)\",\"Line loss(dB)\",\"x\",\"Antenna type\",\"Antenna gain(dBi)\",\"Antenna height(m)\",\"Rx threshold(dBm)\"\n\
             \"1\",\"Same\",\"1\",\"0\",\"0\",\"a\",\"2\",\"4\",\"-100\"\n\
             \"2\",\"Same\",\"2\",\"0\",\"0\",\"a\",\"5\",\"4\",\"-100\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("dupe_Unit.csv"),
            "\"$Unit\"\n\"Unit ID\",\"Unit name\",\"Enabled\",\"Latitude\",\"Longitude\"\n\
             \"1\",\"A\",\"1\",\"47.1\",\"-122.1\"\n\"2\",\"B\",\"1\",\"47.2\",\"-122.2\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("dupe_NetData.csv"),
            "\"$NetSystem\"\n\"Net/Unit\",\"1\",\"2\"\n\"1\",\"1\",\"2\"\n",
        )
        .unwrap();

        let mut mesh = MeshNetwork::new();
        import_rm_network(&dir.join("dupe_Unit.csv"), &mut mesh).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let system_of = |name: &str| {
            let node = mesh.nodes().find(|node| node.name == name).unwrap();
            mesh.get_system(node.system_id.as_deref().unwrap())
                .unwrap()
                .clone()
        };
        let (a, b) = (system_of("A"), system_of("B"));
        assert_ne!(a.id, b.id);
        assert_eq!(a.antenna_gain_dbi, 2.0);
        assert_eq!(b.antenna_gain_dbi, 5.0);
    }

    #[test]
    fn test_import_seattlenet() {
        let mut mesh = MeshNetwork::new();
        let prefix_path = Path::new(SEATTLENET_UNITS);

        let result =
            import_rm_network(prefix_path, &mut mesh).expect("Failed to import SeattleNet");

        assert!(mesh.get_system("Tutorial Relay").is_some());
        assert!(mesh.get_system("Tutorial Portable").is_some());
        assert_eq!(result.added_nodes, 6);
        assert_eq!(result.units_with_multiple_systems, ["Phinney Hub"]);

        let nodes: Vec<_> = mesh.nodes().collect();
        assert_eq!(nodes.iter().filter(|n| n.enabled && !n.hidden).count(), 5);

        let hub = nodes.iter().find(|n| n.name == "Phinney Hub").unwrap();
        let hub_id = hub.id;
        assert_eq!(hub.lat, 47.676);
        assert_eq!(hub.lon, -122.355);
        assert!(hub.enabled && !hub.hidden);
        // Net 2 is visible. Its radio and height win over the ones from net 1.
        assert_eq!(hub.system_id.as_deref(), Some("Tutorial Relay"));
        assert_eq!(hub.antenna_height_agl, Some(18.0));

        let ridge = nodes.iter().find(|n| n.name == "Crown Hill Relay").unwrap();
        assert_eq!(ridge.system_id.as_deref(), Some("Tutorial Portable"));
        assert_eq!(ridge.antenna_height_agl, Some(8.0));
        assert!(ridge.enabled && !ridge.hidden);

        let spare = nodes.iter().find(|n| n.name == "Spare Site").unwrap();
        assert!(!spare.enabled && spare.hidden);

        // An unchanged import preserves all existing nodes and IDs.
        let imported_node_count = mesh.nodes().count();
        let next_node_id = mesh.next_node_id;
        let second_import =
            import_rm_network(prefix_path, &mut mesh).expect("Re-import should succeed");
        assert_eq!(mesh.nodes().count(), imported_node_count);
        assert_eq!(mesh.next_node_id, next_node_id);
        assert_eq!(second_import.added_nodes, 0);
        assert_eq!(second_import.unchanged_nodes, imported_node_count);
        assert_eq!(second_import.changed_systems, 0);
        assert!(second_import.node_collisions.is_empty());

        let mut modified = mesh.get_node(hub_id).unwrap().clone();
        modified.shortname = Some("My Hub".to_string());
        mesh.update_node(modified.id, modified);
        let conflicting_import =
            import_rm_network(prefix_path, &mut mesh).expect("Conflicting import should succeed");
        assert_eq!(conflicting_import.node_collisions.len(), 1);
        assert_eq!(
            conflicting_import.node_collisions[0].ours.name,
            "Phinney Hub"
        );
        assert_eq!(
            conflicting_import.node_collisions[0]
                .ours
                .shortname
                .as_deref(),
            Some("My Hub")
        );
        assert!(mesh.get_node(hub_id).unwrap().shortname.is_some());
    }

    /// The first-network tutorial opens `example-seattlenet.yaml` instead of
    /// importing the CSVs. Both must describe the same network.
    #[test]
    fn native_seattlenet_sample_matches_radio_mobile_import() {
        let (native, _) = crate::network_file::read_network_file(Path::new(SEATTLENET_NETWORK))
            .expect("The tutorial sample network must open");
        let mut imported = MeshNetwork::new();
        import_rm_network(Path::new(SEATTLENET_UNITS), &mut imported)
            .expect("Failed to import SeattleNet");

        let summary = |mesh: &MeshNetwork| {
            let mut nodes: Vec<_> = mesh
                .nodes()
                .map(|node| {
                    (
                        node.name.clone(),
                        node.lat,
                        node.lon,
                        node.system_id.clone(),
                        node.antenna_height_agl,
                        node.enabled,
                        node.hidden,
                    )
                })
                .collect();
            nodes.sort_by(|a, b| a.0.cmp(&b.0));
            nodes
        };
        assert_eq!(summary(&native), summary(&imported));
        assert_eq!(native.nodes().filter(|n| n.enabled && !n.hidden).count(), 5);
        for system in ["Tutorial Relay", "Tutorial Portable"] {
            let native_system = native.get_system(system).expect("sample system");
            let imported_system = imported.get_system(system).expect("imported system");
            assert_eq!(
                serde_json::to_value(native_system).unwrap(),
                serde_json::to_value(imported_system).unwrap(),
                "{system}"
            );
        }
        assert_eq!(native.frequency_mhz, imported.frequency_mhz);
    }
}
